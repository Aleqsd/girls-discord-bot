//! Golden vectors of spec Appendix A and `girls-probe/golden.txt`, produced by running the Python
//! bot's own functions (`bot.py`, `services/*.py` at commit 4c393d6).

use girls_core::detect::{is_health_command, is_voice, AttachmentMeta};
use girls_core::format::{
    block_quote, build_message, sanitize_summary, summary_requested, SummaryState,
};
use girls_core::strings::{s5_transcription_error, s9_too_large, SUMMARY_PROMPT};
use girls_core::text::collapse_ws;

/// `_format_block_quote(text)`: 11 vectors.
#[test]
fn block_quote_vectors() {
    let cases = [
        ("hello", "> hello"),
        ("line1\nline2", "> line1\n> line2"),
        ("a\n\nb", "> a\n>\n> b"),
        ("a  \n   \nb", "> a\n>\n> b"),
        ("", ">"),
        ("a\r\nb", "> a\n> b"),
        ("a\rb", "> a\n> b"),
        ("a\u{2028}b", "> a\n> b"),
        ("a\u{0c}b", "> a\n> b"),
        ("  indented", ">   indented"),
        ("trailing   ", "> trailing"),
    ];
    for (input, expected) in cases {
        assert_eq!(block_quote(input), expected, "input {input:?}");
    }
}

/// `_build_transcript_message(...)`: 4 vectors. The 4th replaces the Python parity vector
/// `("Salut", "", requested) -> "> Salut\nRésumé : "` with the B10 fix (S8).
#[test]
fn build_message_vectors() {
    assert_eq!(
        build_message("Salut", &SummaryState::NotRequested),
        "> Salut"
    );
    assert_eq!(
        build_message("Salut\nça va", &SummaryState::Ok("Une phrase.".to_owned())),
        "> Salut\n> ça va\nRésumé : Une phrase."
    );
    assert_eq!(
        build_message("Salut", &SummaryState::Failed),
        "> Salut\nRésumé indisponible pour le moment."
    );
    // Python parity vector "> Salut\nRésumé : " (whitespace-only API output) → B10: S8.
    assert_eq!(
        build_message("Salut", &SummaryState::Ok(String::new())),
        "> Salut\nRésumé indisponible pour le moment."
    );
}

/// `_attachment_is_voice_message(att)`: 16 vectors (`is_voice_message()` = duration and waveform).
#[test]
fn is_voice_vectors() {
    let cases: [(Option<&str>, &str, bool, bool); 16] = [
        (Some("audio/ogg"), "voice-message.ogg", true, true),
        (Some("image/png"), "x.png", true, true),
        (Some("audio/ogg"), "a.ogg", false, true),
        (Some("audio/flac"), "a.flac", false, true),
        (Some("audio/mpeg; charset=x"), "a.bin", false, true),
        (Some("Audio/OGG"), "a.dat", false, false),
        (Some("application/ogg"), "a.oga", false, true),
        (Some("application/octet-stream"), "program.exe", false, true),
        (
            Some("application/octet-stream; x=y"),
            "program.exe",
            false,
            false,
        ),
        (Some("video/webm"), "clip.webm", false, true),
        (Some("video/mp4"), "clip.mp4", false, false),
        (Some("image/png"), "x.png", false, false),
        (None, "Recording.M4A", false, true),
        (Some("text/plain"), "song.mp3", false, true),
        (None, "note.flac", false, false),
        (Some(""), "x.WAV", false, true),
    ];
    for (content_type, filename, voice_message, expected) in cases {
        let att = AttachmentMeta {
            filename,
            content_type,
            has_duration: voice_message,
            has_waveform: voice_message,
            flags: 0,
        };
        assert_eq!(is_voice(&att), expected, "{content_type:?} {filename}");
    }
}

/// `content and content.strip().lower() in {"!health", "!ping"}`: 6 vectors.
#[test]
fn health_matcher_vectors() {
    let cases = [
        ("!health", true),
        ("  !HEALTH \n", true),
        ("!Ping", true),
        ("!health please", false),
        ("! health", false),
        ("", false),
    ];
    for (input, expected) in cases {
        assert_eq!(is_health_command(input), expected, "input {input:?}");
    }
}

/// Size message `{limit / 1048576:.1f}`.
#[test]
fn size_message_vectors() {
    let cases = [
        (26_214_400, "25.0"),
        (10_000_000, "9.5"),
        (1_048_576, "1.0"),
        (25_000_000, "23.8"),
    ];
    for (limit, shown) in cases {
        assert_eq!(
            s9_too_large("voice-message.ogg", limit),
            format!(
                "Attachment voice-message.ogg is larger than the configured limit of {shown} MB."
            )
        );
    }
    assert_eq!(
        s5_transcription_error("voice-message.ogg", &s9_too_large("voice-message.ogg", 26_214_400)),
        "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Attachment voice-message.ogg is larger than the configured limit of 25.0 MB."
    );
}

/// Summary whitespace collapse `" ".join(s.strip().split())`.
#[test]
fn summary_collapse_vectors() {
    let cases = [
        ("  Une phrase.\n", "Une phrase."),
        ("Ligne 1\n\nLigne 2", "Ligne 1 Ligne 2"),
        ("a\u{a0}\u{a0}b", "a b"),
        ("   ", ""),
    ];
    for (input, expected) in cases {
        assert_eq!(collapse_ws(input), expected, "input {input:?}");
    }
    // Through the summary pipeline, an empty result is unavailable (S8, B10).
    assert_eq!(sanitize_summary("   "), None);
    assert_eq!(
        sanitize_summary("  Une phrase.\n").as_deref(),
        Some("Une phrase.")
    );
}

/// `len("é" * 401)` is 401 code points (802 UTF-8 bytes): a summary is requested.
#[test]
fn threshold_vector() {
    let s = "é".repeat(401);
    assert_eq!(s.len(), 802);
    assert!(summary_requested(&s));
}

/// The system prompt has 244 code points.
#[test]
fn prompt_length() {
    assert_eq!(SUMMARY_PROMPT.chars().count(), 244);
}
