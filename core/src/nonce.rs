//! Deterministic message nonces (design §6.5), used with `enforce_nonce: true`.
//!
//! Discord de-duplicates nonces per author (the bot) "in the past few minutes", so every nonce embeds
//! the **target message ID**, which is unique per target. With a fixed one-letter prefix and one-digit
//! indexes, a given nonce length fixes the snowflake length, so equal nonces imply equal targets.
//! The longest nonce is 23 characters for a 20-digit snowflake (Discord allows 25).

/// Discord's maximum nonce length.
pub const MAX_NONCE_LEN: usize = 25;

/// One decimal digit; attachment indexes are ≤ 9 (Discord allows 10 attachments) and chunk indexes
/// ≤ 8 (8 transcript chunks plus the summary message), so the clamp never changes a real value.
fn digit(n: u32) -> char {
    char::from_digit(n.min(9), 10).unwrap_or('9')
}

/// Transcript chunk `chunk` of attachment `index`: `g{message_id}{index}{chunk}`.
pub fn transcript_nonce(message_id: &str, index: u32, chunk: u32) -> String {
    format!("g{message_id}{}{}", digit(index), digit(chunk))
}

/// Error reply (S5, S6) for attachment `index`: `e{message_id}{index}`.
pub fn error_nonce(message_id: &str, index: u32) -> String {
    format!("e{message_id}{}", digit(index))
}

/// Health reply (S4): `h{message_id}`.
pub fn health_nonce(message_id: &str) -> String {
    format!("h{message_id}")
}
