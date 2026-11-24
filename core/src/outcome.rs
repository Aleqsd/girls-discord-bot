//! Failure classes and their user-visible results (F2 table), classified retries, the crash policy
//! (F11), typing results (W6), posting results (P3), the post-phase runner and the menu delivery rules.

use crate::jobs::MAX_TRIES;
use crate::nonce::{error_nonce, health_nonce, transcript_nonce};
use crate::strings::{
    s5_transcription_error, s9_too_large, S10_REQUEST_FAILED, S11_NO_TEXT, S6_GENERIC_ERROR,
};

/// Retry through a new message, or terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    Transient,
    Terminal,
}

/// Reason embedded in S5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S5Reason {
    /// S9.
    TooLarge,
    /// S10.
    RequestFailed,
    /// S11.
    NoText,
}

/// What the user sees when an attachment fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserText {
    S5(S5Reason),
    S6,
}

impl UserText {
    /// The message text for `filename` (S9 needs `MAX_AUDIO_BYTES`).
    pub fn render(self, filename: &str, max_audio_bytes: u64) -> String {
        match self {
            UserText::S6 => S6_GENERIC_ERROR.to_owned(),
            UserText::S5(S5Reason::TooLarge) => {
                s5_transcription_error(filename, &s9_too_large(filename, max_audio_bytes))
            }
            UserText::S5(S5Reason::RequestFailed) => {
                s5_transcription_error(filename, S10_REQUEST_FAILED)
            }
            UserText::S5(S5Reason::NoText) => s5_transcription_error(filename, S11_NO_TEXT),
        }
    }
}

/// How the Workers AI attempt ended before OpenAI turned out to be unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaiMiss {
    /// 3040, 3007, 3008 or a network error.
    Transient,
    /// Whisper returned no text.
    Empty,
    /// 3036, a permanent error, a paid-only model, or no Workers AI route at all.
    Other,
}

/// Classified work-phase failures (F2 "Classified failures and retries").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkFailure {
    /// `att.size`, `Content-Length` or the body is larger than `MAX_AUDIO_BYTES`.
    TooLarge,
    /// The CDN answered with this HTTP status.
    CdnStatus(u16),
    /// The attachment URL is not on an allowed Discord host.
    CdnHostNotAllowed,
    /// CDN timeout or network error.
    CdnNetwork,
    /// The signature sniff found no audio container.
    NotAudio,
    /// OpenAI shadow-blocked or capped after the Workers AI attempt ended this way.
    OpenAiUnavailable(WaiMiss),
    /// OpenAI answered with this status after its in-invocation retry.
    OpenAiStatus(u16),
    /// OpenAI timeout or network error after its in-invocation retry.
    OpenAiNetwork,
    /// OpenAI returned no text.
    OpenAiEmpty,
    /// The 12-minute work-phase deadline passed.
    Deadline,
    /// Any other error.
    Unclassified,
}

/// The F2 table: class and user-visible result on the last try.
pub fn classify_failure(f: WorkFailure) -> (FailureClass, UserText) {
    use FailureClass::{Terminal, Transient};
    match f {
        WorkFailure::TooLarge => (Terminal, UserText::S5(S5Reason::TooLarge)),
        WorkFailure::CdnStatus(s) if (400..500).contains(&s) => (Terminal, UserText::S6),
        WorkFailure::CdnStatus(_) => (Transient, UserText::S6),
        WorkFailure::CdnHostNotAllowed => (Terminal, UserText::S6),
        WorkFailure::CdnNetwork => (Transient, UserText::S6),
        WorkFailure::NotAudio => (Terminal, UserText::S5(S5Reason::RequestFailed)),
        WorkFailure::OpenAiUnavailable(WaiMiss::Transient) => {
            (Transient, UserText::S5(S5Reason::RequestFailed))
        }
        WorkFailure::OpenAiUnavailable(WaiMiss::Empty) => {
            (Terminal, UserText::S5(S5Reason::NoText))
        }
        WorkFailure::OpenAiUnavailable(WaiMiss::Other) => {
            (Terminal, UserText::S5(S5Reason::RequestFailed))
        }
        WorkFailure::OpenAiStatus(s) if openai_retryable(s) => {
            (Transient, UserText::S5(S5Reason::RequestFailed))
        }
        WorkFailure::OpenAiStatus(s) if (400..500).contains(&s) => {
            (Terminal, UserText::S5(S5Reason::RequestFailed))
        }
        WorkFailure::OpenAiStatus(_) | WorkFailure::OpenAiNetwork => {
            (Transient, UserText::S5(S5Reason::RequestFailed))
        }
        WorkFailure::OpenAiEmpty => (Terminal, UserText::S5(S5Reason::NoText)),
        WorkFailure::Deadline | WorkFailure::Unclassified => (Transient, UserText::S6),
    }
}

/// OpenAI statuses retried (in-invocation once, then through the queue): 408, 409, 429, 5xx.
pub fn openai_retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || (500..600).contains(&status)
}

/// Classified retry plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryPlan {
    /// Send the job again with `try = next_try` after `delay_s`, then ack.
    Retry { next_try: u32, delay_s: u32 },
    /// Deliver the user-visible result now (terminal failure, or the last try).
    Final,
}

/// Delays of the classified retries: 5 s before try 2, 20 s before try 3.
pub fn retry_delay_s(next_try: u32) -> u32 {
    if next_try <= 2 {
        5
    } else {
        20
    }
}

/// Transient failures retry with `try + 1` until `try == 3`; terminal ones are final at once.
pub fn retry_plan(class: FailureClass, try_n: u32) -> RetryPlan {
    match class {
        FailureClass::Transient if try_n < MAX_TRIES => {
            let next_try = try_n.max(1) + 1;
            RetryPlan::Retry {
                next_try,
                delay_s: retry_delay_s(next_try),
            }
        }
        _ => RetryPlan::Final,
    }
}

/// `♻️ Retrying job for message {id} (try {n}) in {s}s: {reason}`.
pub fn retry_log(message_id: &str, next_try: u32, delay_s: u32, reason: &str) -> String {
    format!("\u{267B}\u{FE0F} Retrying job for message {message_id} (try {next_try}) in {delay_s}s: {reason}")
}

/// `🪦 Job for message {id} gave up after {n} tries`.
pub fn gave_up_log(message_id: &str, tries: u32) -> String {
    format!("\u{1FAA6} Job for message {message_id} gave up after {tries} tries")
}

// ---------------------------------------------------------------------------------------------
// Crash policy (F11)
// ---------------------------------------------------------------------------------------------

/// Queue message type, for the crash policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    /// `work` message of a voice job.
    Work,
    /// `work` message of a health job.
    Health,
    /// Post-only continuation.
    Post,
    /// Deferred `/complete`.
    Complete,
}

/// What to do given `msg.attempts()` (starts at 1). Classified retries use new messages, so
/// `attempts() > 1` always means the previous delivery crashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashAction {
    Normal,
    /// Crashed twice: S6 (auto reply or menu delivery), `/complete failed`, ack; no download, no AI.
    TerminalCrash,
    /// Post-only continuation crashed twice: stop, `/complete` with the outcome delivered so far.
    StopPosting,
    /// Health job crashed twice: ack without a reply.
    AckWithoutReply,
}

/// Deliveries from this one on take the crash path.
pub const CRASH_ATTEMPTS: u32 = 3;

pub fn crash_action(kind: MessageType, attempts: u32) -> CrashAction {
    if attempts < CRASH_ATTEMPTS {
        return CrashAction::Normal;
    }
    match kind {
        MessageType::Work => CrashAction::TerminalCrash,
        MessageType::Post => CrashAction::StopPosting,
        MessageType::Health => CrashAction::AckWithoutReply,
        MessageType::Complete => CrashAction::Normal,
    }
}

/// `🪦 Job for message {id} crashed {n} times; answered S6`.
pub fn crashed_log(message_id: &str, attempts: u32) -> String {
    format!("\u{1FAA6} Job for message {message_id} crashed {attempts} times; answered S6")
}

// ---------------------------------------------------------------------------------------------
// Typing (W6)
// ---------------------------------------------------------------------------------------------

/// Result of the first `POST /channels/{id}/typing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingResult {
    Status {
        status: u16,
        code: Option<u64>,
    },
    /// Network error or 5 s timeout.
    Failed,
}

/// What the work phase does with the typing result (always read before any AI call).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingAction {
    /// Continue; `refresh` starts the 8-second refresher.
    Proceed { refresh: bool },
    /// 401: ERROR `🛑 Discord token rejected`; terminal without AI, `/complete failed`.
    TokenRejected,
    /// 403 / 404 (50001, 50013, 10003): terminal without AI; the DO skips the channel for 1 h.
    Forbidden { status: u16, code: Option<u64> },
}

pub fn classify_typing(result: TypingResult) -> TypingAction {
    match result {
        TypingResult::Status { status, .. } if (200..300).contains(&status) => {
            TypingAction::Proceed { refresh: true }
        }
        TypingResult::Status { status: 401, .. } => TypingAction::TokenRejected,
        TypingResult::Status { status, code } if status == 403 || status == 404 => {
            TypingAction::Forbidden { status, code }
        }
        // 429, 5xx, other statuses, network errors and timeouts are ignored (B15).
        TypingResult::Status { .. } | TypingResult::Failed => {
            TypingAction::Proceed { refresh: true }
        }
    }
}

/// Typing refresh period and count.
pub const TYPING_REFRESH_MS: i64 = 8_000;
pub const TYPING_MAX_REFRESHES: u32 = 15;
/// External subrequests allowed per consumer invocation; typing refreshes stop first.
pub const EXTERNAL_SUBREQUEST_BUDGET: u32 = 48;
/// Typing refreshes stop when fewer external subrequests than this remain.
pub const TYPING_RESERVE_SUBREQUESTS: u32 = 20;

/// May the typing refresher send another POST?
pub fn typing_refresh_allowed(refreshes_sent: u32, external_used: u32) -> bool {
    refreshes_sent < TYPING_MAX_REFRESHES
        && EXTERNAL_SUBREQUEST_BUDGET.saturating_sub(external_used) >= TYPING_RESERVE_SUBREQUESTS
}

// ---------------------------------------------------------------------------------------------
// Posting (P3)
// ---------------------------------------------------------------------------------------------

/// One Discord write response, as the glue saw it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PostResponse {
    /// `None` for a network error or a timeout.
    pub status: Option<u16>,
    /// Discord JSON error code.
    pub code: Option<u64>,
    /// `retry_after` from a JSON 429 body (seconds).
    pub retry_after_s: Option<f64>,
    /// The body was JSON.
    pub json: bool,
}

impl PostResponse {
    pub fn ok(status: u16) -> Self {
        Self {
            status: Some(status),
            code: None,
            retry_after_s: None,
            json: true,
        }
    }

    pub fn network() -> Self {
        Self {
            status: None,
            code: None,
            retry_after_s: None,
            json: false,
        }
    }
}

/// In-invocation waits for JSON 429s of at most this long.
pub const MAX_INLINE_RETRY_AFTER_S: f64 = 30.0;
/// At most this many in-invocation 429 waits per post phase.
pub const MAX_INLINE_WAITS: u32 = 3;
/// Post-only continuation delay cap.
pub const MAX_CONTINUATION_DELAY_S: u32 = 300;
/// Delay of a post-only continuation after a non-JSON 429 (shared-IP 1015).
pub const NON_JSON_429_DELAY_S: u32 = 60;
/// Delay of a post-only continuation after a repeated 5xx / network error.
pub const TRANSIENT_POST_DELAY_S: u32 = 10;
/// Wait before the single in-invocation retry of a 5xx / network error.
pub const TRANSIENT_RETRY_WAIT_MS: u64 = 1_000;
/// Post phase deadline.
pub const POST_PHASE_MS: i64 = 120_000;
/// Work phase deadline.
pub const WORK_PHASE_MS: i64 = 12 * 60_000;

/// What to do after one write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostStep {
    /// 2xx: next chunk.
    Sent,
    /// JSON 429 with a short `retry_after`: wait, resend the same chunk.
    WaitAndResend { wait_ms: u64 },
    /// 5xx / network: one retry of the same chunk after 1 s.
    RetryAfter { wait_ms: u64 },
    /// Hand the remaining chunks to a post-only continuation delayed by `delay_s`.
    Defer { delay_s: u32 },
    /// 401.
    TokenRejected,
    /// Terminal for the message (403 50001/50013, 400 160002, 404 10003, 400 50035, 10008, other 4xx).
    Terminal { status: u16, code: Option<u64> },
}

/// Budget state of the current post phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostBudget {
    pub now_ms: i64,
    pub deadline_ms: i64,
    pub waits_used: u32,
    /// The single 5xx / network retry was already used for the current chunk.
    pub retry_used: bool,
}

fn ceil_secs(s: f64) -> u32 {
    if !s.is_finite() || s <= 0.0 {
        return 1;
    }
    let c = s.ceil();
    if c >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        (c as u32).max(1)
    }
}

/// The P3 table.
pub fn classify_post(resp: &PostResponse, budget: &PostBudget) -> PostStep {
    let Some(status) = resp.status else {
        return transient_post(budget);
    };
    if (200..300).contains(&status) {
        return PostStep::Sent;
    }
    if status == 429 {
        return match (resp.json, resp.retry_after_s) {
            (true, Some(ra)) => {
                let wait_ms = (ra.max(0.0) * 1000.0).ceil() as i64;
                let fits = budget.now_ms.saturating_add(wait_ms).saturating_add(1_000)
                    < budget.deadline_ms;
                if ra <= MAX_INLINE_RETRY_AFTER_S && budget.waits_used < MAX_INLINE_WAITS && fits {
                    PostStep::WaitAndResend {
                        wait_ms: wait_ms.max(0) as u64,
                    }
                } else {
                    PostStep::Defer {
                        delay_s: ceil_secs(ra).min(MAX_CONTINUATION_DELAY_S),
                    }
                }
            }
            (true, None) => PostStep::Defer {
                delay_s: TRANSIENT_POST_DELAY_S,
            },
            (false, _) => PostStep::Defer {
                delay_s: NON_JSON_429_DELAY_S,
            },
        };
    }
    if status == 401 {
        return PostStep::TokenRejected;
    }
    if (500..600).contains(&status) {
        return transient_post(budget);
    }
    if (400..500).contains(&status) {
        return PostStep::Terminal {
            status,
            code: resp.code,
        };
    }
    // 1xx / 3xx: unexpected, treated as transient.
    transient_post(budget)
}

fn transient_post(budget: &PostBudget) -> PostStep {
    let fits = budget
        .now_ms
        .saturating_add(TRANSIENT_RETRY_WAIT_MS as i64 + 1_000)
        < budget.deadline_ms;
    if !budget.retry_used && fits {
        PostStep::RetryAfter {
            wait_ms: TRANSIENT_RETRY_WAIT_MS,
        }
    } else {
        PostStep::Defer {
            delay_s: TRANSIENT_POST_DELAY_S,
        }
    }
}

/// Which nonce family a post run uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonceKind {
    /// `g{message_id}{index}{k}`.
    Transcript,
    /// `e{message_id}{index}` (single message).
    Error,
    /// `h{message_id}` (the S4 health reply).
    Health,
}

/// Pure driver of the post phase: sends chunks in order and decides waits, retries and
/// continuations. Chunk `k` (absolute) always gets the same nonce, so a continuation re-posts
/// **identical** messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostRun {
    pub message_id: String,
    pub index: u32,
    pub nonce_kind: NonceKind,
    /// Remaining chunks; `chunks[0]` has absolute index `first_k`.
    pub chunks: Vec<String>,
    pub first_k: u32,
    /// Chunks sent so far (relative).
    pub sent: usize,
    pub waits_used: u32,
    pub retry_used: bool,
}

impl PostRun {
    pub fn new(
        message_id: &str,
        index: u32,
        nonce_kind: NonceKind,
        chunks: Vec<String>,
        first_k: u32,
    ) -> Self {
        Self {
            message_id: message_id.to_owned(),
            index,
            nonce_kind,
            chunks,
            first_k,
            sent: 0,
            waits_used: 0,
            retry_used: false,
        }
    }

    /// The next chunk: `(k, content, nonce)`.
    pub fn current(&self) -> Option<(u32, &str, String)> {
        let content = self.chunks.get(self.sent)?;
        let k = self.first_k.saturating_add(self.sent as u32);
        let nonce = match self.nonce_kind {
            NonceKind::Transcript => transcript_nonce(&self.message_id, self.index, k),
            NonceKind::Error => error_nonce(&self.message_id, self.index),
            NonceKind::Health => health_nonce(&self.message_id),
        };
        Some((k, content, nonce))
    }

    pub fn is_done(&self) -> bool {
        self.sent >= self.chunks.len()
    }

    /// Feeds the response to the current chunk.
    pub fn on_response(&mut self, resp: &PostResponse, now_ms: i64, deadline_ms: i64) -> PostStep {
        let step = classify_post(
            resp,
            &PostBudget {
                now_ms,
                deadline_ms,
                waits_used: self.waits_used,
                retry_used: self.retry_used,
            },
        );
        match step {
            PostStep::Sent => {
                self.sent += 1;
                self.retry_used = false;
            }
            PostStep::WaitAndResend { .. } => self.waits_used += 1,
            PostStep::RetryAfter { .. } => self.retry_used = true,
            PostStep::Defer { .. } | PostStep::TokenRejected | PostStep::Terminal { .. } => {}
        }
        step
    }

    /// The unsent chunks and the absolute index of the first one (for a post-only continuation).
    pub fn remaining(&self) -> (Vec<String>, u32) {
        let rest = self
            .chunks
            .get(self.sent..)
            .map(<[String]>::to_vec)
            .unwrap_or_default();
        (rest, self.first_k.saturating_add(self.sent as u32))
    }
}

/// `💥 Discord reply failed for message {id}: {status} {code}`.
pub fn reply_failed_log(message_id: &str, status: u16, code: Option<u64>) -> String {
    match code {
        Some(c) => format!("\u{1F4A5} Discord reply failed for message {message_id}: {status} {c}"),
        None => format!("\u{1F4A5} Discord reply failed for message {message_id}: {status}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Menu delivery (F5)
// ---------------------------------------------------------------------------------------------

/// Interaction webhooks are skipped this long after the interaction (tokens live 15 min).
pub const WEBHOOK_TOKEN_MS: i64 = 870_000;
/// The first webhook call retries 10062 while the interaction is younger than this.
pub const UNKNOWN_INTERACTION_WINDOW_MS: i64 = 10_000;
/// At most this many 10062 retries, 1 s apart.
pub const UNKNOWN_INTERACTION_RETRIES: u32 = 3;

/// May interaction webhooks still be called?
pub fn webhook_usable(received_at: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(received_at) < WEBHOOK_TOKEN_MS
}

/// Retry a 10062 (unknown interaction) on the first webhook call of a job?
pub fn retry_unknown_interaction(received_at: i64, now_ms: i64, retries_done: u32) -> bool {
    retries_done < UNKNOWN_INTERACTION_RETRIES
        && now_ms.saturating_sub(received_at) < UNKNOWN_INTERACTION_WINDOW_MS
}

/// Where the next menu output goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    /// `PATCH …/messages/@original` (first output of the job).
    EditOriginal,
    /// `POST /webhooks/{app}/{token}` with flags 68.
    FollowUp,
}

pub fn menu_target(original_used: bool) -> MenuTarget {
    if original_used {
        MenuTarget::FollowUp
    } else {
        MenuTarget::EditOriginal
    }
}

/// A public first chunk failing with these codes switches the attachment to private delivery.
pub fn switches_to_private(code: Option<u64>) -> bool {
    matches!(code, Some(50001 | 50013 | 160002))
}

/// What a Transcrire job writes to its still unused `@original` when the public transcript post
/// stopped early (a terminal reply error such as 10008 or 50035, a rejected bot token, or the post
/// tries ran out), so the deferred "is thinking…" answer never stays unresolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuNotice {
    /// Part of the transcript was published: N4 with the link of the first reply.
    Published(String),
    /// Nothing was published: S6 (the F5 error rule, `@original` while it is unused).
    Failed,
}

/// `None` unless a menu job's public transcript delivery stopped while `@original` is unused.
/// `link` is the first public reply of the job, when one exists.
pub fn menu_notice_after_public_stop(
    menu: bool,
    public_transcript: bool,
    original_used: bool,
    delivered: bool,
    link: Option<String>,
) -> Option<MenuNotice> {
    if !menu || !public_transcript || original_used {
        return None;
    }
    match link {
        Some(link) => Some(MenuNotice::Published(link)),
        None if !delivered => Some(MenuNotice::Failed),
        None => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Consumer log lines (design §9.5). Never pass transcripts, summaries, tokens or signed URLs.
// ---------------------------------------------------------------------------------------------

/// `🛑 Discord token rejected` (ERROR).
pub const TOKEN_REJECTED_LOG: &str = "\u{1F6D1} Discord token rejected";

/// `⚠️ Claim store unavailable; enqueued without claim` (WARN, `/interactions`).
pub const CLAIM_STORE_UNAVAILABLE_LOG: &str =
    "\u{26A0}\u{FE0F} Claim store unavailable; enqueued without claim";

/// `📤 Posting transcript for message {id} attachment {filename}` (INFO, `bot.py:164`).
pub fn posting_log(message_id: &str, filename: &str) -> String {
    format!("\u{1F4E4} Posting transcript for message {message_id} attachment {filename}")
}

/// `⚠️ Transcription error for {filename}: {reason}` (WARN, `bot.py:132`).
pub fn transcription_error_log(filename: &str, reason: &str) -> String {
    format!("\u{26A0}\u{FE0F} Transcription error for {filename}: {reason}")
}

/// `💥 Unexpected error while processing {filename}: {error}` (ERROR, `bot.py:140`).
pub fn unexpected_error_log(filename: &str, error: &str) -> String {
    format!("\u{1F4A5} Unexpected error while processing {filename}: {error}")
}

/// `📝 Summary error for message {id}: {reason}` (WARN, `bot.py:155`).
pub fn summary_error_log(message_id: &str, reason: &str) -> String {
    format!("\u{1F4DD} Summary error for message {message_id}: {reason}")
}

/// `🧱 Channel {id} forbids replies ({status}/{code}); skipping it for 1 h` (WARN).
pub fn forbidden_channel_log(channel_id: &str, status: u16, code: Option<u64>) -> String {
    let code = code.map_or_else(|| "-".to_owned(), |c| c.to_string());
    format!("\u{1F9F1} Channel {channel_id} forbids replies ({status}/{code}); skipping it for 1 h")
}

/// `🧪 {filename} is not audio (signature check); skipped AI` (INFO).
pub fn not_audio_log(filename: &str) -> String {
    format!("\u{1F9EA} {filename} is not audio (signature check); skipped AI")
}

/// `🛑 Attachment host {host} not allowed` (ERROR).
pub fn host_not_allowed_log(host: &str) -> String {
    format!("\u{1F6D1} Attachment host {host} not allowed")
}

/// `🚦 OPENAI_DAILY_AUDIO_MINUTES_CAP reached; OpenAI fallback unavailable` (WARN, hourly).
pub fn openai_cap_log() -> String {
    "\u{1F6A6} OPENAI_DAILY_AUDIO_MINUTES_CAP reached; OpenAI fallback unavailable".to_owned()
}

/// `🩺 Health reply for message {id}` (INFO).
pub fn health_reply_log(message_id: &str) -> String {
    format!("\u{1FA7A} Health reply for message {message_id}")
}

/// `🪦 Outbox row for message {id} dropped` (ERROR, DO flush).
pub fn outbox_dropped_log(message_id: &str) -> String {
    format!("\u{1FAA6} Outbox row for message {message_id} dropped")
}

/// Summary state for the shadow log line.
pub fn summary_state_name(summary: &crate::format::SummaryState) -> &'static str {
    match summary {
        crate::format::SummaryState::NotRequested => "not requested",
        crate::format::SummaryState::Ok(_) => "ok",
        crate::format::SummaryState::Failed => "failed",
    }
}

/// `👻 Shadow job {id}: {provider} {ms} ms, {secs}s audio, {chars} chars, summary {state}` (INFO).
pub fn shadow_job_log(
    message_id: &str,
    provider: &str,
    ms: i64,
    audio_secs: f64,
    chars: usize,
    summary: &crate::format::SummaryState,
) -> String {
    format!(
        "\u{1F47B} Shadow job {message_id}: {provider} {ms} ms, {audio_secs:.1}s audio, {chars} chars, summary {}",
        summary_state_name(summary)
    )
}

/// `👻 Shadow mode: skipped {what}` (DEBUG): a Discord write that shadow mode turned into a no-op.
pub fn shadow_noop_log(what: &str) -> String {
    format!("\u{1F47B} Shadow mode: skipped {what}")
}
