//! User-facing strings, verbatim (spec §10 and design §7.1), the summary prompt and the command payload.
//!
//! Accents are precomposed (é U+00E9, ê U+00EA, à U+00E0, è U+00E8), apostrophes are ASCII and the emoji
//! code points are exact: 🫡 U+1FAE1, ✅ U+2705 without a variation selector, ⚠️ U+26A0 U+FE0F.

/// S1: slash command name.
pub const HEALTHCHECK_NAME: &str = "healthcheck";
/// S1: slash command description.
pub const HEALTHCHECK_DESCRIPTION: &str = "Vérifie si le bot respire encore.";
/// S2: `/healthcheck` answer when the gateway is healthy.
pub const S2_HEALTHCHECK_OK: &str =
    "Tout roule. Je suis en ligne, cynique, et prête à juger tes vocaux. \u{1FAE1}";
/// S3: text health command triggers (matched after strip and ASCII lower-casing).
pub const S3_HEALTH_TRIGGERS: [&str; 2] = ["!health", "!ping"];
/// S4: reply to `!health` / `!ping`.
pub const S4_HEALTH_REPLY: &str =
    "Toujours debout, toujours sarcastique. \u{2705} Essaie encore de me fatiguer.";
/// S6: unexpected error while processing an attachment.
pub const S6_GENERIC_ERROR: &str =
    "\u{26A0}\u{FE0F} Something went wrong while processing that voice message.";
/// S7 label: the summary line is `"Résumé : " + summary` (ASCII spaces around the colon).
pub const S7_SUMMARY_LABEL: &str = "Résumé : ";
/// S8: summary requested but unavailable.
pub const S8_SUMMARY_UNAVAILABLE: &str = "Résumé indisponible pour le moment.";
/// S10: transcription request failed (embedded in S5).
pub const S10_REQUEST_FAILED: &str = "Transcription request failed.";
/// S11: empty transcription (embedded in S5).
pub const S11_NO_TEXT: &str = "Transcription response did not contain any text.";

/// System prompt of the summary (244 code points).
pub const SUMMARY_PROMPT: &str = "Tu es une assistante utile appelée GirlsBot. Résume en UNE phrase claire et factuelle le message vocal fourni. Utilise la langue du texte lorsque c'est possible. Pas de sarcasme, pas d'emoji, pas de jugement. Limite la réponse à 140 caractères.";

/// N1: Transcrire on a message without audio.
pub const N1_NO_AUDIO: &str = "Aucun message vocal ni fichier audio dans ce message.";
/// N3: Transcrire while a job for that message is running.
pub const N3_IN_PROGRESS: &str = "Transcription déjà en cours pour ce message.";
/// N5: unknown command or interaction type.
pub const N5_UNKNOWN_COMMAND: &str = "Commande inconnue.";
/// N6: last line of transcript chunk 8 when the transcript was truncated (… is U+2026).
pub const N6_TRUNCATED: &str = "> […] (transcription tronquée)";
/// N7: `/healthcheck` answer when the gateway is not healthy (or did not answer in time).
pub const N7_GATEWAY_PAUSED: &str = "Je réponds, mais la transcription automatique est en pause. Utilise la commande Transcrire sur le message.";
/// N8: Transcrire daily cap reached.
pub const N8_DAILY_CAP: &str = "Limite quotidienne de transcriptions atteinte. Réessaie demain.";

/// Name of the message context-menu command.
pub const TRANSCRIRE_NAME: &str = "Transcrire";

/// Global bulk-overwrite payload (design §7.5): `healthcheck` byte-for-byte as discord.py 2.6.3 synced
/// it, plus the `Transcrire` message command.
pub const COMMANDS_JSON: &str = r#"[{"name":"healthcheck","description":"Vérifie si le bot respire encore.","type":1,"options":[],"nsfw":false,"dm_permission":true,"default_member_permissions":null,"contexts":null,"integration_types":null},{"name":"Transcrire","type":3,"contexts":[0,1],"integration_types":[0]}]"#;

/// `User-Agent` for Discord REST calls.
pub const DISCORD_USER_AGENT: &str =
    "DiscordBot (https://girls-discord-bot.aleqsd.workers.dev, 2.0.0)";

/// S5: `⚠️ I couldn't transcribe `{filename}`: {reason}`.
pub fn s5_transcription_error(filename: &str, reason: &str) -> String {
    format!("\u{26A0}\u{FE0F} I couldn't transcribe `{filename}`: {reason}")
}

/// S7: the summary line.
pub fn s7_summary_line(summary: &str) -> String {
    format!("{S7_SUMMARY_LABEL}{summary}")
}

/// S9: `Attachment {filename} is larger than the configured limit of {max/1048576:.1f} MB.`
///
/// Rust's `{:.1}` rounds the exact binary value half-to-even, like Python's `:.1f`.
pub fn s9_too_large(filename: &str, max_audio_bytes: u64) -> String {
    format!(
        "Attachment {filename} is larger than the configured limit of {:.1} MB.",
        max_audio_bytes as f64 / 1_048_576.0
    )
}

/// N2: `Déjà transcrit : {link}`.
pub fn n2_already_done(link: &str) -> String {
    format!("Déjà transcrit : {link}")
}

/// N4: `Transcription publiée : {link}`.
pub fn n4_published(link: &str) -> String {
    format!("Transcription publiée : {link}")
}
