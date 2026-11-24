//! Byte-exact user-facing strings (§9.6 row `strings`). The hex vectors are the UTF-8 bytes of the
//! Python literals of commit 4c393d6 (`bot.py`, `services/summary.py`), dumped with CPython 3.13.

use girls_core::hex::hex_encode;
use girls_core::strings::*;

fn hex(s: &str) -> String {
    hex_encode(s.as_bytes())
}

#[test]
fn python_strings_byte_for_byte() {
    assert_eq!(
        hex(HEALTHCHECK_DESCRIPTION),
        "56c3a97269666965207369206c6520626f74207265737069726520656e636f72652e"
    );
    assert_eq!(
        hex(S2_HEALTHCHECK_OK),
        "546f757420726f756c652e204a65207375697320656e206c69676e652c2063796e697175652c206574207072c3aa746520c3a0206a756765722074657320766f636175782e20f09faba1"
    );
    assert_eq!(
        hex(S4_HEALTH_REPLY),
        "546f756a6f757273206465626f75742c20746f756a6f7572732073617263617374697175652e20e29c852045737361696520656e636f7265206465206d652066617469677565722e"
    );
    assert_eq!(
        hex(&s5_transcription_error("{}", "{}")),
        "e29aa0efb88f204920636f756c646e2774207472616e73637269626520607b7d603a207b7d"
    );
    assert_eq!(
        hex(S6_GENERIC_ERROR),
        "e29aa0efb88f20536f6d657468696e672077656e742077726f6e67207768696c652070726f63657373696e67207468617420766f696365206d6573736167652e"
    );
    assert_eq!(hex(&s7_summary_line("{}")), "52c3a973756dc3a9203a207b7d");
    assert_eq!(
        hex(S8_SUMMARY_UNAVAILABLE),
        "52c3a973756dc3a920696e646973706f6e69626c6520706f7572206c65206d6f6d656e742e"
    );
    assert_eq!(
        hex(SUMMARY_PROMPT),
        "547520657320756e6520617373697374616e7465207574696c6520617070656cc3a965204769726c73426f742e2052c3a973756d6520656e20554e452070687261736520636c61697265206574206661637475656c6c65206c65206d65737361676520766f63616c20666f75726e692e205574696c697365206c61206c616e677565206475207465787465206c6f727371756520632765737420706f737369626c652e20506173206465207361726361736d652c20706173206427656d6f6a692c20706173206465206a7567656d656e742e204c696d697465206c612072c3a9706f6e736520c3a02031343020636172616374c3a87265732e"
    );
}

#[test]
fn verbatim_texts() {
    assert_eq!(HEALTHCHECK_NAME, "healthcheck");
    assert_eq!(S3_HEALTH_TRIGGERS, ["!health", "!ping"]);
    assert_eq!(S10_REQUEST_FAILED, "Transcription request failed.");
    assert_eq!(
        S11_NO_TEXT,
        "Transcription response did not contain any text."
    );
    assert_eq!(S7_SUMMARY_LABEL, "Résumé : ");
    assert_eq!(
        N1_NO_AUDIO,
        "Aucun message vocal ni fichier audio dans ce message."
    );
    assert_eq!(n2_already_done("L"), "Déjà transcrit : L");
    assert_eq!(
        N3_IN_PROGRESS,
        "Transcription déjà en cours pour ce message."
    );
    assert_eq!(n4_published("L"), "Transcription publiée : L");
    assert_eq!(N5_UNKNOWN_COMMAND, "Commande inconnue.");
    assert_eq!(N6_TRUNCATED, "> [\u{2026}] (transcription tronquée)");
    assert_eq!(
        N7_GATEWAY_PAUSED,
        "Je réponds, mais la transcription automatique est en pause. Utilise la commande Transcrire sur le message."
    );
    assert_eq!(
        N8_DAILY_CAP,
        "Limite quotidienne de transcriptions atteinte. Réessaie demain."
    );
    assert_eq!(TRANSCRIRE_NAME, "Transcrire");
    assert_eq!(
        s5_transcription_error("voice-message.ogg", S10_REQUEST_FAILED),
        "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Transcription request failed."
    );
    assert_eq!(
        s5_transcription_error("voice-message.ogg", S11_NO_TEXT),
        "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Transcription response did not contain any text."
    );
}

#[test]
fn code_points() {
    let all = [
        HEALTHCHECK_DESCRIPTION,
        S2_HEALTHCHECK_OK,
        S4_HEALTH_REPLY,
        S6_GENERIC_ERROR,
        S8_SUMMARY_UNAVAILABLE,
        SUMMARY_PROMPT,
        N1_NO_AUDIO,
        N3_IN_PROGRESS,
        N5_UNKNOWN_COMMAND,
        N6_TRUNCATED,
        N7_GATEWAY_PAUSED,
        N8_DAILY_CAP,
    ];
    for s in all {
        // Precomposed accents only, ASCII apostrophes.
        assert!(
            !s.chars().any(|c| ('\u{300}'..='\u{36f}').contains(&c)),
            "{s}"
        );
        assert!(!s.contains('\u{2019}'), "{s}");
        assert!(!s.contains('\u{a0}'), "{s}");
    }
    assert_eq!(SUMMARY_PROMPT.chars().count(), 244);
    assert!(S2_HEALTHCHECK_OK.ends_with('\u{1FAE1}'));
    assert!(S4_HEALTH_REPLY.contains("\u{2705} "));
    assert!(!S4_HEALTH_REPLY.contains('\u{FE0F}'));
    assert!(S6_GENERIC_ERROR.starts_with("\u{26A0}\u{FE0F} "));
    assert!(S7_SUMMARY_LABEL.contains(" : "));
}

#[test]
fn size_message_rounding() {
    let cases = [
        (26_214_400u64, "25.0"),
        (10_000_000, "9.5"),
        (1_048_576, "1.0"),
        (25_000_000, "23.8"),
        (262_144, "0.2"),
        (100_000, "0.1"),
        (8_388_608, "8.0"),
    ];
    for (bytes, shown) in cases {
        assert_eq!(
            s9_too_large("f.ogg", bytes),
            format!("Attachment f.ogg is larger than the configured limit of {shown} MB.")
        );
    }
}

#[test]
fn command_payload_matches_design() {
    let expected = r#"[
      {"name":"healthcheck","description":"Vérifie si le bot respire encore.","type":1,"options":[],"nsfw":false,
       "dm_permission":true,"default_member_permissions":null,"contexts":null,"integration_types":null},
      {"name":"Transcrire","type":3,"contexts":[0,1],"integration_types":[0]}
    ]"#;
    let a: serde_json::Value = serde_json::from_str(COMMANDS_JSON).unwrap();
    let b: serde_json::Value = serde_json::from_str(expected).unwrap();
    assert_eq!(a, b);
    // The healthcheck entry is byte-for-byte what discord.py 2.6.3 synced (spec §3.2).
    assert!(COMMANDS_JSON.starts_with(r#"[{"name":"healthcheck","description":"Vérifie si le bot respire encore.","type":1,"options":[],"nsfw":false,"dm_permission":true,"default_member_permissions":null,"contexts":null,"integration_types":null},"#));
    assert_eq!(
        DISCORD_USER_AGENT,
        "DiscordBot (https://girls-discord-bot.aleqsd.workers.dev, 2.0.0)"
    );
}
