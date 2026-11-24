//! HTTP interactions (F4–F6): request header checks, the lenient interaction model, the Transcrire
//! target rules, `can_post_public` and the exact response bodies.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::claims::{ClaimResponse, ClaimResult};
use crate::detect::is_voice;
use crate::gateway::model::{
    cow_or_empty, lenient_obj, lenient_vec, opt_cow, opt_obj, opt_u8, Attachment, Author,
};
use crate::jobs::{InteractionRef, Job, JobKind, Mode, Origin, Usage, MAX_JOB_ATTACHMENTS};
use crate::strings::{
    n2_already_done, s5_transcription_error, s9_too_large, HEALTHCHECK_NAME, N1_NO_AUDIO,
    N3_IN_PROGRESS, N5_UNKNOWN_COMMAND, N7_GATEWAY_PAUSED, N8_DAILY_CAP, S2_HEALTHCHECK_OK,
    TRANSCRIRE_NAME,
};
use crate::text::truncate_utf16;

/// Interaction types.
pub const INTERACTION_PING: u8 = 1;
pub const INTERACTION_APPLICATION_COMMAND: u8 = 2;
/// Command types.
pub const COMMAND_CHAT_INPUT: u8 = 1;
pub const COMMAND_MESSAGE: u8 = 3;
/// Interaction context types.
pub const CONTEXT_GUILD: u8 = 0;
pub const CONTEXT_BOT_DM: u8 = 1;
pub const CONTEXT_PRIVATE_CHANNEL: u8 = 2;

/// Permission bits.
pub const PERM_ADMINISTRATOR: u128 = 1 << 3;
pub const PERM_VIEW_CHANNEL: u128 = 1 << 10;
pub const PERM_SEND_MESSAGES: u128 = 1 << 11;
pub const PERM_READ_MESSAGE_HISTORY: u128 = 1 << 16;
pub const PERM_SEND_MESSAGES_IN_THREADS: u128 = 1 << 38;
/// Thread channel types (announcement, public and private threads).
pub const THREAD_CHANNEL_TYPES: [u8; 3] = [10, 11, 12];

/// Request bodies above 1 MiB are refused (413).
pub const MAX_BODY_BYTES: u64 = 1 << 20;

/// `{"type":1}` (PONG).
pub const PONG: &str = "{\"type\":1}";
/// `{"type":5,"data":{"flags":64}}` (deferred, ephemeral).
pub const DEFERRED_EPHEMERAL: &str = "{\"type\":5,\"data\":{\"flags\":64}}";

// ---------------------------------------------------------------------------------------------
// Request hardening (F6)
// ---------------------------------------------------------------------------------------------

/// Checks the signature headers **before** the body is read: `X-Signature-Ed25519` must be 128 hex
/// characters and `X-Signature-Timestamp` 1–20 ASCII digits. Returns the decoded signature.
pub fn check_signature_headers(
    signature: Option<&str>,
    timestamp: Option<&str>,
) -> Option<[u8; 64]> {
    let sig = signature?;
    let ts = timestamp?;
    if sig.len() != 128 || ts.is_empty() || ts.len() > 20 || !ts.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    crate::hex::hex_decode_array::<64>(sig)
}

/// `Content-Length` above 1 MiB → 413 before reading. A missing or invalid header is not refused
/// here: the streamed read counts bytes.
pub fn content_length_too_large(content_length: Option<&str>) -> bool {
    content_length
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|n| n > MAX_BODY_BYTES)
}

// ---------------------------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------------------------

/// Channel of the interaction (only its type matters).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ChannelInfo<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(rename = "type", default, deserialize_with = "opt_u8")]
    pub kind: Option<u8>,
}

/// Message inside a forward snapshot.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SnapshotMessage<'a> {
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub content: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    pub attachments: Vec<Attachment<'a>>,
}

/// One `message_snapshots` entry.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Snapshot<'a> {
    #[serde(borrow, default, deserialize_with = "lenient_obj")]
    pub message: SnapshotMessage<'a>,
}

/// The target message of a message command (`data.resolved.messages[target_id]`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ResolvedMessage<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub channel_id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "lenient_obj")]
    pub author: Author<'a>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub content: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    pub attachments: Vec<Attachment<'a>>,
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    pub message_snapshots: Vec<Snapshot<'a>>,
}

/// `data.resolved`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Resolved<'a> {
    #[serde(borrow, default)]
    pub messages: HashMap<String, ResolvedMessage<'a>>,
}

/// `data` of an application command.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CommandData<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub name: Cow<'a, str>,
    #[serde(rename = "type", default, deserialize_with = "opt_u8")]
    pub kind: Option<u8>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub target_id: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "opt_obj")]
    pub resolved: Option<Resolved<'a>>,
}

/// An interaction (the fields the bot uses).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Interaction<'a> {
    #[serde(rename = "type", default, deserialize_with = "opt_u8")]
    pub kind: Option<u8>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub application_id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub token: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub guild_id: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub channel_id: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "opt_obj")]
    pub channel: Option<ChannelInfo<'a>>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub app_permissions: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "opt_u8")]
    pub context: Option<u8>,
    #[serde(borrow, default, deserialize_with = "opt_obj")]
    pub data: Option<CommandData<'a>>,
}

/// Parses a verified interaction body.
pub fn parse_interaction(body: &str) -> Result<Interaction<'_>, String> {
    serde_json::from_str(body).map_err(|e| e.to_string())
}

/// What an interaction asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractionKind {
    Ping,
    Healthcheck,
    Transcrire,
    /// Unknown command or interaction type: N5.
    Unknown,
}

impl Interaction<'_> {
    pub fn route(&self) -> InteractionKind {
        match self.kind {
            Some(INTERACTION_PING) => InteractionKind::Ping,
            Some(INTERACTION_APPLICATION_COMMAND) => match &self.data {
                Some(d) if d.kind == Some(COMMAND_CHAT_INPUT) && d.name == HEALTHCHECK_NAME => {
                    InteractionKind::Healthcheck
                }
                Some(d) if d.kind == Some(COMMAND_MESSAGE) && d.name == TRANSCRIRE_NAME => {
                    InteractionKind::Transcrire
                }
                _ => InteractionKind::Unknown,
            },
            _ => InteractionKind::Unknown,
        }
    }

    /// The target message of a message command.
    pub fn target(&self) -> Option<&ResolvedMessage<'_>> {
        let data = self.data.as_ref()?;
        let target_id = data.target_id.as_deref()?;
        data.resolved.as_ref()?.messages.get(target_id)
    }

    /// Channel type, when Discord sent the channel object.
    pub fn channel_type(&self) -> Option<u8> {
        self.channel.as_ref().and_then(|c| c.kind)
    }
}

/// Voice attachments of the target (spec §5.1 rule); when it has none, those of
/// `message_snapshots[0].message` (forwards, B9). At most 10, Discord's order.
pub fn target_audio<'b>(target: &'b ResolvedMessage<'_>) -> Vec<&'b Attachment<'b>> {
    let own: Vec<&Attachment<'_>> = target
        .attachments
        .iter()
        .filter(|a| is_voice(&a.meta()))
        .take(MAX_JOB_ATTACHMENTS)
        .collect();
    if !own.is_empty() {
        return own;
    }
    target
        .message_snapshots
        .first()
        .map(|s| {
            s.message
                .attachments
                .iter()
                .filter(|a| is_voice(&a.meta()))
                .take(MAX_JOB_ATTACHMENTS)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_permissions(s: Option<&str>) -> u128 {
    s.and_then(|v| v.trim().parse::<u128>().ok()).unwrap_or(0)
}

/// May the bot post the transcript publicly as a reply? The bot DM always; ADMINISTRATOR; else
/// VIEW_CHANNEL and READ_MESSAGE_HISTORY, plus SEND_MESSAGES_IN_THREADS in threads (types 10, 11, 12)
/// or SEND_MESSAGES elsewhere.
pub fn can_post_public(
    app_permissions: Option<&str>,
    channel_type: Option<u8>,
    context: Option<u8>,
) -> bool {
    if context == Some(CONTEXT_BOT_DM) {
        return true;
    }
    let perms = parse_permissions(app_permissions);
    if perms & PERM_ADMINISTRATOR != 0 {
        return true;
    }
    let send = if channel_type.is_some_and(|t| THREAD_CHANNEL_TYPES.contains(&t)) {
        PERM_SEND_MESSAGES_IN_THREADS
    } else {
        PERM_SEND_MESSAGES
    };
    let needed = PERM_VIEW_CHANNEL | PERM_READ_MESSAGE_HISTORY | send;
    perms & needed == needed
}

/// What the Worker does with a Transcrire click.
#[derive(Clone, Debug, PartialEq)]
pub enum TranscrirePlan {
    /// No voice attachment on the target or its first snapshot: N1.
    NoAudio,
    /// Every candidate is larger than `MAX_AUDIO_BYTES`: one S5 + S9 line per attachment, inline.
    AllOversized { content: String },
    /// Claim this menu job (DO `/claim`, raced against 1.5 s).
    Claim { job: Box<Job> },
}

/// F5 steps 1–5 (pure part).
pub fn transcrire_plan(
    interaction: &Interaction<'_>,
    max_audio_bytes: u64,
    now_ms: i64,
) -> TranscrirePlan {
    let Some(target) = interaction.target() else {
        return TranscrirePlan::NoAudio;
    };
    let candidates = target_audio(target);
    if candidates.is_empty() {
        return TranscrirePlan::NoAudio;
    }
    if candidates.iter().all(|a| a.size > max_audio_bytes) {
        let lines: Vec<String> = candidates
            .iter()
            .map(|a| {
                s5_transcription_error(&a.filename, &s9_too_large(&a.filename, max_audio_bytes))
            })
            .collect();
        let content = truncate_utf16(&lines.join("\n"), crate::format::MESSAGE_LIMIT).to_owned();
        return TranscrirePlan::AllOversized { content };
    }
    let public = can_post_public(
        interaction.app_permissions.as_deref(),
        interaction.channel_type(),
        interaction.context,
    );
    let target_id = interaction
        .data
        .as_ref()
        .and_then(|d| d.target_id.as_deref())
        .unwrap_or(&target.id)
        .to_owned();
    let channel_id = interaction
        .channel_id
        .as_deref()
        .filter(|c| !c.is_empty())
        .unwrap_or(&target.channel_id)
        .to_owned();
    let job = Job {
        kind: JobKind::Voice,
        origin: Origin::Menu,
        mode: Mode::Live,
        lease: interaction.id.to_string(),
        unclaimed: false,
        message_id: target_id,
        channel_id,
        guild_id: interaction.guild_id.as_deref().map(str::to_owned),
        author_id: target.author.id.to_string(),
        attachments: candidates.iter().map(|a| a.to_job()).collect(),
        index: 0,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: Some(InteractionRef {
            id: interaction.id.to_string(),
            application_id: interaction.application_id.to_string(),
            token: interaction.token.to_string(),
            received_at: now_ms,
            public,
        }),
        created_at: now_ms,
        usage: Usage::default(),
    };
    TranscrirePlan::Claim { job: Box::new(job) }
}

/// `📬 Transcrire requested (interaction {iid}) for message {id}`.
pub fn transcrire_log(interaction_id: &str, message_id: &str) -> String {
    format!(
        "\u{1F4EC} Transcrire requested (interaction {interaction_id}) for message {message_id}"
    )
}

// ---------------------------------------------------------------------------------------------
// Response bodies
// ---------------------------------------------------------------------------------------------

#[derive(Serialize)]
struct NoPings {
    parse: [&'static str; 0],
}

#[derive(Serialize)]
struct MessageData<'a> {
    content: &'a str,
    flags: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_mentions: Option<NoPings>,
}

#[derive(Serialize)]
struct MessageResponse<'a> {
    #[serde(rename = "type")]
    kind: u8,
    data: MessageData<'a>,
}

fn message_response(content: &str, allowed_mentions: bool) -> String {
    serde_json::to_string(&MessageResponse {
        kind: 4,
        data: MessageData {
            content,
            flags: crate::payloads::FLAG_EPHEMERAL,
            allowed_mentions: allowed_mentions.then_some(NoPings { parse: [] }),
        },
    })
    .unwrap_or_default()
}

/// Ephemeral type 4 answer with `allowed_mentions: {parse: []}` (N1, N2, N3, N5, N7, N8, S5 lines).
pub fn ephemeral_response(content: &str) -> String {
    message_response(content, true)
}

/// `/healthcheck`: S2 exactly as Python sent it when the gateway is healthy; N7 when unhealthy, on
/// an error or after the 1 s timeout (`None`).
pub fn healthcheck_response(healthy: Option<bool>) -> String {
    if healthy == Some(true) {
        message_response(S2_HEALTHCHECK_OK, false)
    } else {
        message_response(N7_GATEWAY_PAUSED, true)
    }
}

/// N5.
pub fn unknown_command_response() -> String {
    ephemeral_response(N5_UNKNOWN_COMMAND)
}

/// N1.
pub fn no_audio_response() -> String {
    ephemeral_response(N1_NO_AUDIO)
}

/// Answer to Discord for a DO `/claim` result: `claimed` → deferred; `done` → N2 with the link;
/// `in_progress` → N3; `capped` → N8.
pub fn claim_response(resp: &ClaimResponse) -> String {
    match (resp.result, resp.link.as_deref()) {
        (ClaimResult::Claimed, _) => DEFERRED_EPHEMERAL.to_owned(),
        (ClaimResult::Done, Some(link)) => ephemeral_response(&n2_already_done(link)),
        // A posted claim without a link cannot happen (the DO only answers `done` with one).
        (ClaimResult::Done, None) | (ClaimResult::InProgress, _) => {
            ephemeral_response(N3_IN_PROGRESS)
        }
        (ClaimResult::Capped, _) => ephemeral_response(N8_DAILY_CAP),
    }
}
