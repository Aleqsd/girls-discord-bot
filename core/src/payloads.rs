//! Discord REST bodies (design §7.4): channel replies, interaction-webhook edits and follow-ups, and
//! the optional alert webhook body.

use serde::Serialize;

use crate::nonce::{error_nonce, health_nonce, transcript_nonce};
use crate::strings::S4_HEALTH_REPLY;

/// Message flag SUPPRESS_EMBEDS (no link previews under the bot's identity).
pub const FLAG_SUPPRESS_EMBEDS: u32 = 1 << 2;
/// Message flag EPHEMERAL.
pub const FLAG_EPHEMERAL: u32 = 1 << 6;
/// Message flag SUPPRESS_NOTIFICATIONS (used on transcript chunks after the first).
pub const FLAG_SUPPRESS_NOTIFICATIONS: u32 = 1 << 12;

/// Where a reply goes: the target message and its channel (`guild_id` is `None` in DMs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyTarget<'a> {
    pub message_id: &'a str,
    pub channel_id: &'a str,
    pub guild_id: Option<&'a str>,
}

#[derive(Serialize)]
struct MessageReference<'a> {
    message_id: &'a str,
    channel_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    guild_id: Option<&'a str>,
}

#[derive(Serialize)]
struct NoPingsReply {
    parse: [&'static str; 0],
    replied_user: bool,
}

#[derive(Serialize)]
struct NoPings {
    parse: [&'static str; 0],
}

#[derive(Serialize)]
struct ChannelReply<'a> {
    content: &'a str,
    message_reference: MessageReference<'a>,
    allowed_mentions: NoPingsReply,
    nonce: &'a str,
    enforce_nonce: bool,
    flags: u32,
}

/// Generic reply body: a real reply (`message_reference`), no pings, deterministic nonce with
/// `enforce_nonce`, `flags`. `fail_if_not_exists` and `tts` are not sent (Discord defaults, B7 parity).
pub fn channel_reply(content: &str, target: &ReplyTarget<'_>, nonce: &str, flags: u32) -> String {
    let body = ChannelReply {
        content,
        message_reference: MessageReference {
            message_id: target.message_id,
            channel_id: target.channel_id,
            guild_id: target.guild_id,
        },
        allowed_mentions: NoPingsReply {
            parse: [],
            replied_user: false,
        },
        nonce,
        enforce_nonce: true,
        flags,
    };
    serde_json::to_string(&body).unwrap_or_default()
}

/// Flags of transcript chunk `k`: SUPPRESS_EMBEDS, plus SUPPRESS_NOTIFICATIONS for `k ≥ 1`.
pub fn transcript_chunk_flags(k: u32) -> u32 {
    if k == 0 {
        FLAG_SUPPRESS_EMBEDS
    } else {
        FLAG_SUPPRESS_EMBEDS | FLAG_SUPPRESS_NOTIFICATIONS
    }
}

/// Transcript chunk `k` of attachment `index` (nonce `g…`, flags 4 / 4100).
pub fn transcript_chunk(content: &str, target: &ReplyTarget<'_>, index: u32, k: u32) -> String {
    let nonce = transcript_nonce(target.message_id, index, k);
    channel_reply(content, target, &nonce, transcript_chunk_flags(k))
}

/// Error reply (S5 / S6) for attachment `index` (nonce `e…`, flags 4).
pub fn error_reply(content: &str, target: &ReplyTarget<'_>, index: u32) -> String {
    let nonce = error_nonce(target.message_id, index);
    channel_reply(content, target, &nonce, FLAG_SUPPRESS_EMBEDS)
}

/// Health reply S4 (nonce `h…`, flags 4).
pub fn health_reply(target: &ReplyTarget<'_>) -> String {
    let nonce = health_nonce(target.message_id);
    channel_reply(S4_HEALTH_REPLY, target, &nonce, FLAG_SUPPRESS_EMBEDS)
}

#[derive(Serialize)]
struct WebhookEdit<'a> {
    content: &'a str,
    allowed_mentions: NoPings,
}

/// `PATCH /webhooks/{app}/{token}/messages/@original` body (no `flags`: the ephemeral state is fixed
/// at defer time).
pub fn webhook_edit(content: &str) -> String {
    serde_json::to_string(&WebhookEdit {
        content,
        allowed_mentions: NoPings { parse: [] },
    })
    .unwrap_or_default()
}

#[derive(Serialize)]
struct FollowUp<'a> {
    content: &'a str,
    flags: u32,
    allowed_mentions: NoPings,
}

/// Ephemeral follow-up `POST /webhooks/{app}/{token}` body (flags 68 = EPHEMERAL | SUPPRESS_EMBEDS).
pub fn ephemeral_followup(content: &str) -> String {
    serde_json::to_string(&FollowUp {
        content,
        flags: FLAG_EPHEMERAL | FLAG_SUPPRESS_EMBEDS,
        allowed_mentions: NoPings { parse: [] },
    })
    .unwrap_or_default()
}

#[derive(Serialize)]
struct Alert<'a> {
    content: &'a str,
    allowed_mentions: NoPings,
}

/// Alert webhook body (F8).
pub fn alert(reason: &str, since_iso: &str) -> String {
    let content =
        format!("\u{1F6D1} girls-discord-bot: gateway unhealthy ({reason}) since {since_iso}");
    serde_json::to_string(&Alert {
        content: &content,
        allowed_mentions: NoPings { parse: [] },
    })
    .unwrap_or_default()
}
