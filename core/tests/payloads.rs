//! Exact Discord REST bodies (§9.6 row `payloads`).

use girls_core::payloads::{
    alert, channel_reply, ephemeral_followup, error_reply, health_reply, transcript_chunk,
    transcript_chunk_flags, webhook_edit, ReplyTarget,
};

const GUILD: ReplyTarget<'static> = ReplyTarget {
    message_id: "1310000000000000010",
    channel_id: "1300000000000000002",
    guild_id: Some("1100000000000000001"),
};

const DM: ReplyTarget<'static> = ReplyTarget {
    message_id: "1310000000000000110",
    channel_id: "1300000000000000099",
    guild_id: None,
};

#[test]
fn transcript_chunk_in_a_guild() {
    assert_eq!(
        transcript_chunk("> Salut", &GUILD, 0, 0),
        r#"{"content":"> Salut","message_reference":{"message_id":"1310000000000000010","channel_id":"1300000000000000002","guild_id":"1100000000000000001"},"allowed_mentions":{"parse":[],"replied_user":false},"nonce":"g131000000000000001000","enforce_nonce":true,"flags":4}"#
    );
    // Later chunks are silent (SUPPRESS_NOTIFICATIONS).
    assert_eq!(
        transcript_chunk("> suite", &GUILD, 1, 2),
        r#"{"content":"> suite","message_reference":{"message_id":"1310000000000000010","channel_id":"1300000000000000002","guild_id":"1100000000000000001"},"allowed_mentions":{"parse":[],"replied_user":false},"nonce":"g131000000000000001012","enforce_nonce":true,"flags":4100}"#
    );
    assert_eq!(transcript_chunk_flags(0), 4);
    assert_eq!(transcript_chunk_flags(1), 4100);
    assert_eq!(transcript_chunk_flags(8), 4100);
}

#[test]
fn transcript_chunk_in_a_dm_has_no_guild_id() {
    assert_eq!(
        transcript_chunk("> Coucou", &DM, 0, 0),
        r#"{"content":"> Coucou","message_reference":{"message_id":"1310000000000000110","channel_id":"1300000000000000099"},"allowed_mentions":{"parse":[],"replied_user":false},"nonce":"g131000000000000011000","enforce_nonce":true,"flags":4}"#
    );
}

#[test]
fn error_and_health_replies() {
    assert_eq!(
        error_reply("\u{26A0}\u{FE0F} I couldn't transcribe `@everyone.ogg`: Transcription request failed.", &GUILD, 2),
        "{\"content\":\"\u{26A0}\u{FE0F} I couldn't transcribe `@everyone.ogg`: Transcription request failed.\",\"message_reference\":{\"message_id\":\"1310000000000000010\",\"channel_id\":\"1300000000000000002\",\"guild_id\":\"1100000000000000001\"},\"allowed_mentions\":{\"parse\":[],\"replied_user\":false},\"nonce\":\"e13100000000000000102\",\"enforce_nonce\":true,\"flags\":4}"
    );
    assert_eq!(
        health_reply(&DM),
        "{\"content\":\"Toujours debout, toujours sarcastique. \u{2705} Essaie encore de me fatiguer.\",\"message_reference\":{\"message_id\":\"1310000000000000110\",\"channel_id\":\"1300000000000000099\"},\"allowed_mentions\":{\"parse\":[],\"replied_user\":false},\"nonce\":\"h1310000000000000110\",\"enforce_nonce\":true,\"flags\":4}"
    );
}

#[test]
fn no_optional_fields_and_escaping() {
    let body = channel_reply("a \"quote\" \\ <@123>\n> b", &GUILD, "n", 4);
    for absent in ["fail_if_not_exists", "tts", "embeds", "components"] {
        assert!(!body.contains(absent), "{absent}");
    }
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["content"], "a \"quote\" \\ <@123>\n> b");
    assert_eq!(
        v["allowed_mentions"],
        serde_json::json!({"parse": [], "replied_user": false})
    );
}

#[test]
fn webhook_bodies() {
    assert_eq!(
        webhook_edit("Transcription publiée : https://discord.com/channels/1/2/3"),
        r#"{"content":"Transcription publiée : https://discord.com/channels/1/2/3","allowed_mentions":{"parse":[]}}"#
    );
    assert_eq!(
        ephemeral_followup("> Salut"),
        r#"{"content":"> Salut","flags":68,"allowed_mentions":{"parse":[]}}"#
    );
}

#[test]
fn alert_body() {
    assert_eq!(
        alert("phase disconnected", "2026-11-24T10:00:00Z"),
        "{\"content\":\"\u{1F6D1} girls-discord-bot: gateway unhealthy (phase disconnected) since 2026-11-24T10:00:00Z\",\"allowed_mentions\":{\"parse\":[]}}"
    );
}
