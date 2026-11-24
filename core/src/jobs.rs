//! Queue messages (design §4.3): the job, the `work` / `post` / `complete` envelopes, continuations and
//! the outbox flush policy (F2 D4).

use serde::{Deserialize, Serialize};

use crate::caps::day_index;
use crate::claims::{message_link, CompleteRequest};
use crate::container::{Measured, Trust};
use crate::detect::is_spoiler;
use crate::payloads::ReplyTarget;

/// Envelope version.
pub const ENVELOPE_VERSION: u32 = 2;
/// Discord allows 10 attachments per message; jobs never carry more.
pub const MAX_JOB_ATTACHMENTS: usize = 10;
/// Classified failures retry through new messages; `try == MAX_TRIES` is final.
pub const MAX_TRIES: u32 = 3;
/// A post-only continuation gives up after this many post tries.
pub const MAX_POST_TRIES: u32 = 5;

/// What a job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Voice,
    Health,
}

/// Who started the job: the gateway (`auto`) or the Transcrire menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Auto,
    Menu,
}

/// `shadow` jobs never write to Discord and never call OpenAI (canary).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Live,
    Shadow,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Live => "live",
            Mode::Shadow => "shadow",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "live" => Some(Mode::Live),
            "shadow" => Some(Mode::Shadow),
            _ => None,
        }
    }
}

/// One voice attachment of a job (only voice candidates are kept, in Discord's order).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttachmentJob {
    pub id: String,
    pub filename: String,
    pub content_type: Option<String>,
    #[serde(default)]
    pub size: u64,
    pub url: String,
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default)]
    pub flags: u64,
    /// A Discord voice message (discord.py `is_voice_message()`: duration and waveform present).
    #[serde(default)]
    pub is_voice: bool,
    /// Matched the voice rule only through `application/octet-stream` (signature sniff first).
    #[serde(default)]
    pub octet_only: bool,
}

/// Bytes per audio minute at Discord's voice-message format ("a 1 channel, 48000 Hz, 32kbps Opus
/// stream in an OGG container").
pub const BYTES_PER_MINUTE_ESTIMATE: f64 = 240_000.0;
/// The same rate per second (32 kbps): voice messages, and any file whose container states no
/// duration (the design's `size / 240,000` minutes).
pub const VOICE_BYTES_PER_SECOND: f64 = BYTES_PER_MINUTE_ESTIMATE / 60.0;
/// Floor under a duration that only the file's own headers state (128 kbps, an ordinary MP3/M4A
/// export): forged headers cannot make a file count less than that. Honest low-bitrate files count
/// their real, longer duration.
pub const UPLOAD_BYTES_PER_SECOND: f64 = 16_000.0;
/// Smallest OpenAI cost counted for an audio file that is not a voice message.
pub const MIN_UPLOAD_COST_SECONDS: f64 = 60.0;

impl AttachmentJob {
    /// Spoiler wrapping applies (`SPOILER_` prefix or the `IS_SPOILER` flag).
    pub fn spoiler(&self) -> bool {
        is_spoiler(&self.filename, self.flags)
    }

    /// The uploader-declared `duration_secs`, when it is a positive finite number. Bots, webhooks and
    /// API clients set it freely, so it is only a hint and never lowers an estimate.
    pub fn declared_seconds(&self) -> Option<f64> {
        self.duration_secs.filter(|d| d.is_finite() && *d > 0.0)
    }

    /// Longest plausible duration, for timeouts: the declared duration, never less than the byte size
    /// at the voice bitrate (`size / 240,000` minutes, the design's estimate without a duration).
    pub fn est_seconds(&self) -> f64 {
        let by_size = self.size as f64 / VOICE_BYTES_PER_SECOND;
        self.declared_seconds().map_or(by_size, |d| d.max(by_size))
    }

    /// [`Self::est_seconds`] in minutes.
    pub fn est_minutes(&self) -> f64 {
        self.est_seconds() / 60.0
    }

    /// The smallest OpenAI cost [`Self::cost_seconds`] can give, whatever the container states: the
    /// cap is checked with it before the container is read, so a run that cannot fit reads nothing.
    pub fn min_cost_seconds(&self) -> f64 {
        if self.is_voice {
            return self.est_seconds();
        }
        self.declared_seconds()
            .map_or(MIN_UPLOAD_COST_SECONDS, |d| d.max(MIN_UPLOAD_COST_SECONDS))
    }

    /// OpenAI cost estimate in audio seconds (design §5.8): the cap check, and the spend recorded when
    /// OpenAI reports no billed duration. `measured` is the duration the file's container states
    /// (`container::probe`); declared and measured durations only ever raise the estimate.
    ///
    /// - A voice message: never less than its size at the 32 kbps voice bitrate, so a forged
    ///   `duration_secs` cannot hide a long file.
    /// - Any other file whose container states a duration: that duration, at least 60 s; when the
    ///   uploader could have forged it ([`Trust::Claimed`]), never less than the size at 128 kbps.
    ///   A 10 MB Opus file at 6 kbps counts its 3.7 h; a 15 MB MP3 at 128 kbps its 15.6 min.
    /// - Any other file without one: the size at 32 kbps, at least 60 s.
    pub fn cost_seconds(&self, measured: Option<&Measured>) -> f64 {
        let size = self.size as f64;
        let declared = self.declared_seconds().unwrap_or(0.0);
        let stated = measured.map_or(0.0, |m| m.seconds);
        if self.is_voice {
            return declared.max(size / VOICE_BYTES_PER_SECOND).max(stated);
        }
        let floor = match measured {
            Some(m) if m.trust == Trust::Exact => 0.0,
            Some(_) => size / UPLOAD_BYTES_PER_SECOND,
            None => size / VOICE_BYTES_PER_SECOND,
        };
        declared.max(stated).max(floor).max(MIN_UPLOAD_COST_SECONDS)
    }

    /// Duration the OpenAI timeout is scaled with once the container was read: the longer of
    /// [`Self::est_seconds`] and the duration it states.
    pub fn timeout_seconds(&self, measured: Option<&Measured>) -> f64 {
        let est = self.est_seconds();
        measured.map_or(est, |m| est.max(m.seconds))
    }
}

/// Key of one attachment run in an isolate's spend ledger: `{message_id}/{index}/{lease}`.
pub fn spend_key(message_id: &str, index: u32, lease: &str) -> String {
    format!("{message_id}/{index}/{lease}")
}

/// The first public reply of a job (for the N2 / N4 link).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRef {
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub message_id: String,
}

impl ReplyRef {
    /// `https://discord.com/channels/{guild_id or @me}/{channel_id}/{message_id}`.
    pub fn link(&self) -> String {
        message_link(self.guild_id.as_deref(), &self.channel_id, &self.message_id)
    }
}

/// Interaction data of a menu job (the token is stored only transiently: outbox and queue).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionRef {
    pub id: String,
    pub application_id: String,
    pub token: String,
    pub received_at: i64,
    pub public: bool,
}

fn one() -> u32 {
    1
}

/// A job: one message, a list of voice attachments and the index of the one to process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub kind: JobKind,
    pub origin: Origin,
    pub mode: Mode,
    /// `"auto"` for automatic jobs, the interaction ID for menu jobs.
    pub lease: String,
    /// Menu job enqueued directly because the claim store was unavailable (claims late at `/progress`).
    #[serde(default)]
    pub unclaimed: bool,
    pub message_id: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
    #[serde(default)]
    pub author_id: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentJob>,
    #[serde(default)]
    pub index: u32,
    #[serde(rename = "try", default = "one")]
    pub try_n: u32,
    #[serde(default)]
    pub first_reply: Option<ReplyRef>,
    #[serde(default)]
    pub original_used: bool,
    #[serde(default)]
    pub interaction: Option<InteractionRef>,
    pub created_at: i64,
    /// Spend of the earlier classified tries of this attachment, reported with its `/complete`.
    #[serde(default, skip_serializing_if = "Usage::is_zero")]
    pub usage: Usage,
}

impl Job {
    /// The attachment this job processes.
    pub fn current(&self) -> Option<&AttachmentJob> {
        self.attachments.get(self.index as usize)
    }

    /// True when attachments remain after the current one.
    pub fn has_next(&self) -> bool {
        (self.index as usize) + 1 < self.attachments.len()
    }

    /// The job for the next attachment (`index + 1`, `try` 1, no carried spend), carrying
    /// `first_reply` and `original_used`; `None` after the last attachment.
    pub fn continuation(&self, first_reply: Option<ReplyRef>, original_used: bool) -> Option<Job> {
        if !self.has_next() {
            return None;
        }
        let mut next = self.clone();
        next.index += 1;
        next.try_n = 1;
        next.first_reply = first_reply;
        next.original_used = original_used;
        next.usage = Usage::default();
        Some(next)
    }

    /// The same job for the next classified try; `spent` (this try's spend) joins the carried usage,
    /// so the attachment's `/complete` reports every try.
    pub fn next_try(&self, spent: &Usage) -> Job {
        let mut job = self.clone();
        job.try_n = job.try_n.saturating_add(1);
        job.usage.add(spent);
        job
    }

    /// Ledger key of this attachment run (see [`spend_key`]).
    pub fn spend_key(&self) -> String {
        spend_key(&self.message_id, self.index, &self.lease)
    }

    /// Reply target: the job's message in its channel.
    pub fn reply_target(&self) -> ReplyTarget<'_> {
        ReplyTarget {
            message_id: &self.message_id,
            channel_id: &self.channel_id,
            guild_id: self.guild_id.as_deref(),
        }
    }

    pub fn is_shadow(&self) -> bool {
        self.mode == Mode::Shadow
    }

    /// Job JSON as stored in the outbox.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Daily context the DO attaches at flush time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ctx {
    #[serde(default)]
    pub neurons_today_est: f64,
    #[serde(default)]
    pub openai_audio_seconds_today: f64,
    /// When the DO took these totals; `0` means no DO snapshot (a Transcrire job sent straight to
    /// the queue).
    #[serde(default)]
    pub flushed_at: i64,
}

impl Ctx {
    /// `(openai_audio_seconds, neurons)` the DO had counted for `now_ms`'s UTC day: zero when this
    /// ctx carries no snapshot or was taken on another day.
    pub fn today(&self, now_ms: i64) -> (f64, f64) {
        if self.flushed_at > 0 && day_index(self.flushed_at) == day_index(now_ms) {
            (self.openai_audio_seconds_today, self.neurons_today_est)
        } else {
            (0.0, 0.0)
        }
    }
}

/// How a transcript reaches the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    Public,
    Private,
}

/// What a post-only continuation carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostContent {
    /// Transcript chunks (nonces `g…`).
    #[default]
    Transcript,
    /// An S5 / S6 error reply (nonce `e…`).
    Error,
}

/// Usage spent by one attachment, added to `usage_daily` at `/complete` (always: spend is real).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub wai_neurons_est: f64,
    #[serde(default)]
    pub openai_audio_seconds: f64,
    #[serde(default)]
    pub openai_summaries: u32,
    #[serde(default)]
    pub failures: u32,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.wai_neurons_est += other.wai_neurons_est;
        self.openai_audio_seconds += other.openai_audio_seconds;
        self.openai_summaries = self.openai_summaries.saturating_add(other.openai_summaries);
        self.failures = self.failures.saturating_add(other.failures);
    }

    /// Nothing spent (the carried usage of a job is then left out of its JSON).
    pub fn is_zero(&self) -> bool {
        self.wai_neurons_est == 0.0
            && self.openai_audio_seconds == 0.0
            && self.openai_summaries == 0
            && self.failures == 0
    }
}

fn one_post_try() -> u32 {
    1
}

/// Post-only continuation (`type: "post"`): the remaining rendered chunks with **the same text and
/// nonces** (`next` is the absolute chunk index of `chunks[0]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostCont {
    pub index: u32,
    pub filename: String,
    pub chunks: Vec<String>,
    pub next: u32,
    #[serde(default = "one_post_try")]
    pub post_try: u32,
    pub delivery: Delivery,
    #[serde(default)]
    pub content: PostContent,
    /// Spend of the work phase, reported at `/complete` once posting ends.
    #[serde(default)]
    pub usage: Usage,
}

/// A queue message.
#[derive(Clone, Debug, PartialEq)]
pub enum Envelope {
    Work { ctx: Ctx, job: Job },
    Post { job: Job, post: PostCont },
    Complete { complete: CompleteRequest },
}

/// Why a queue message could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    Json(String),
    Version(u32),
    UnknownType(String),
    Missing(&'static str),
}

impl std::fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvelopeError::Json(e) => write!(f, "invalid JSON: {e}"),
            EnvelopeError::Version(v) => write!(f, "unsupported envelope version {v}"),
            EnvelopeError::UnknownType(t) => write!(f, "unknown message type {t:?}"),
            EnvelopeError::Missing(field) => write!(f, "missing field {field}"),
        }
    }
}

#[derive(Deserialize)]
struct RawEnvelope {
    v: u32,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    ctx: Option<Ctx>,
    #[serde(default)]
    job: Option<Job>,
    #[serde(default)]
    post: Option<PostCont>,
    #[serde(default)]
    complete: Option<CompleteRequest>,
}

impl Envelope {
    /// Parses a queue message body.
    pub fn parse(text: &str) -> Result<Envelope, EnvelopeError> {
        let raw: RawEnvelope =
            serde_json::from_str(text).map_err(|e| EnvelopeError::Json(e.to_string()))?;
        if raw.v != ENVELOPE_VERSION {
            return Err(EnvelopeError::Version(raw.v));
        }
        match raw.kind.as_str() {
            "work" => Ok(Envelope::Work {
                ctx: raw.ctx.unwrap_or_default(),
                job: raw.job.ok_or(EnvelopeError::Missing("job"))?,
            }),
            "post" => Ok(Envelope::Post {
                job: raw.job.ok_or(EnvelopeError::Missing("job"))?,
                post: raw.post.ok_or(EnvelopeError::Missing("post"))?,
            }),
            "complete" => Ok(Envelope::Complete {
                complete: raw.complete.ok_or(EnvelopeError::Missing("complete"))?,
            }),
            other => Err(EnvelopeError::UnknownType(other.to_owned())),
        }
    }

    /// Serialises the envelope (`{"v":2,"type":…}` first).
    pub fn to_json(&self) -> String {
        match self {
            Envelope::Work { ctx, job } => wrap_work(ctx, &job.to_json()),
            Envelope::Post { job, post } => format!(
                "{{\"v\":{ENVELOPE_VERSION},\"type\":\"post\",\"job\":{},\"post\":{}}}",
                job.to_json(),
                serde_json::to_string(post).unwrap_or_default()
            ),
            Envelope::Complete { complete } => format!(
                "{{\"v\":{ENVELOPE_VERSION},\"type\":\"complete\",\"complete\":{}}}",
                serde_json::to_string(complete).unwrap_or_default()
            ),
        }
    }
}

/// Wraps a stored job body into a `work` message by string concatenation (no re-parse in the DO).
pub fn wrap_work(ctx: &Ctx, job_body: &str) -> String {
    format!(
        "{{\"v\":{ENVELOPE_VERSION},\"type\":\"work\",\"ctx\":{},\"job\":{job_body}}}",
        serde_json::to_string(ctx).unwrap_or_default()
    )
}

// ---------------------------------------------------------------------------------------------
// Outbox flush policy (F2 D4)
// ---------------------------------------------------------------------------------------------

/// Rows read per flush and messages per `sendBatch`.
pub const OUTBOX_BATCH_MAX_MESSAGES: usize = 100;
/// Bytes per `sendBatch` (the Queues cap is 256 KB per batch).
pub const OUTBOX_BATCH_MAX_BYTES: usize = 240_000;
/// Largest queue message (Queues cap: 128 KB).
pub const QUEUE_MESSAGE_MAX_BYTES: usize = 128_000;
/// A row that failed this many times is dropped (claim `failed`, ERROR 🪦).
pub const OUTBOX_MAX_ATTEMPTS: u32 = 8;
/// A row older than this is dropped.
pub const OUTBOX_TTL_MS: i64 = 12 * 3_600_000;
/// Flush retry backoff: 5 s, 10 s, 20 s … capped at 5 min.
pub const FLUSH_BACKOFF_BASE_MS: i64 = 5_000;
pub const FLUSH_BACKOFF_MAX_MS: i64 = 300_000;
/// Timeout of one `send` / `sendBatch` of the flush (a timed-out send counts as failed; a message
/// that went through anyway is a duplicate the consumer's `/progress` drops).
pub const QUEUE_SEND_TIMEOUT_MS: u64 = 5_000;
/// The flush runs inside the heartbeat alarm: it stops starting new sends after this long, so a
/// slow Queues incident cannot delay the next heartbeat (41.25 s apart).
pub const FLUSH_BUDGET_MS: i64 = 15_000;
/// Consecutive failed sends after which the flush stops for this tick (a systemic failure, not a bad
/// row); the rows not tried keep their attempt counts and wait for the next flush.
pub const FLUSH_MAX_CONSECUTIVE_FAILURES: u32 = 2;

/// True when the flush must not start another send.
pub fn flush_should_stop(consecutive_failures: u32, started_at_ms: i64, now_ms: i64) -> bool {
    consecutive_failures >= FLUSH_MAX_CONSECUTIVE_FAILURES
        || now_ms.saturating_sub(started_at_ms) >= FLUSH_BUDGET_MS
}

/// True when an outbox row must be dropped instead of sent.
pub fn outbox_row_expired(attempts: u32, created_at: i64, now_ms: i64) -> bool {
    attempts >= OUTBOX_MAX_ATTEMPTS || now_ms.saturating_sub(created_at) > OUTBOX_TTL_MS
}

/// Splits wrapped message sizes (oldest first) into batches of at most 100 messages and
/// `OUTBOX_BATCH_MAX_BYTES`; returns index ranges into the input. A single oversized message still
/// gets its own batch (its send fails and the row-by-row retry isolates it).
pub fn plan_batches(sizes: &[usize]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut bytes = 0usize;
    for (i, &size) in sizes.iter().enumerate() {
        let count = i - start;
        if count > 0
            && (count >= OUTBOX_BATCH_MAX_MESSAGES || bytes + size > OUTBOX_BATCH_MAX_BYTES)
        {
            out.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes += size;
    }
    if start < sizes.len() {
        out.push(start..sizes.len());
    }
    out
}

/// Delay before the next flush attempt after `failures` consecutive failed flushes (≥ 1).
pub fn flush_backoff_ms(failures: u32) -> i64 {
    if failures == 0 {
        return 0;
    }
    let exp = (failures - 1).min(16);
    (FLUSH_BACKOFF_BASE_MS << exp).min(FLUSH_BACKOFF_MAX_MS)
}
