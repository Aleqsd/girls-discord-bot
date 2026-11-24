//! Typed gateway payloads and the message decision (§9.6 row `gateway::model`).

use girls_core::gateway::envelope::{decode_frame, Frame};
use girls_core::gateway::model::{
    author_display, auto_voice_job, decide_message, health_job, parse_message_create, parse_ready,
    received_log, MessageDecision, ModelError,
};
use girls_core::jobs::{JobKind, Mode, Origin};

const BOT: &str = "1200000000000000001";

fn d_of(frame: &str) -> &str {
    match decode_frame(frame) {
        Ok(Frame::Dispatch { d, .. }) => d,
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_message_fixture_parses() {
    let fixtures = [
        include_str!("fixtures/gw_message_voice.json"),
        include_str!("fixtures/gw_message_text.json"),
        include_str!("fixtures/gw_message_reply_to_voice.json"),
        include_str!("fixtures/gw_message_voice_reply_to_text.json"),
        include_str!("fixtures/gw_message_forward.json"),
        include_str!("fixtures/gw_message_health.json"),
        include_str!("fixtures/gw_message_health_with_audio.json"),
        include_str!("fixtures/gw_message_bot_voice.json"),
        include_str!("fixtures/gw_message_webhook_voice.json"),
        include_str!("fixtures/gw_message_self.json"),
        include_str!("fixtures/gw_message_multi.json"),
        include_str!("fixtures/gw_message_dm_voice.json"),
        include_str!("fixtures/gw_message_odd_fields.json"),
    ];
    for f in fixtures {
        let msg = parse_message_create(d_of(f)).unwrap_or_else(|e| panic!("{e}: {f}"));
        assert!(!msg.id.is_empty());
    }
}

#[test]
fn voice_message_fields() {
    let msg = parse_message_create(d_of(include_str!("fixtures/gw_message_voice.json"))).unwrap();
    assert_eq!(msg.id, "1310000000000000010");
    assert_eq!(msg.channel_id, "1300000000000000002");
    assert_eq!(msg.guild_id.as_deref(), Some("1100000000000000001"));
    assert_eq!(msg.flags, 8192);
    let att = &msg.attachments[0];
    assert_eq!(att.filename, "voice-message.ogg");
    assert_eq!(att.size, 48_213);
    assert_eq!(att.duration_secs, Some(11.9));
    assert!(att.waveform.is_some());
    assert!(att
        .url
        .starts_with("https://cdn.discordapp.com/attachments/"));
    assert_eq!(
        decide_message(&msg, Some(BOT)),
        MessageDecision::Voice { indices: vec![0] }
    );

    let job = auto_voice_job(&msg, &[0], Mode::Live, 1_764_000_000_000);
    assert_eq!(
        (job.kind, job.origin, job.mode),
        (JobKind::Voice, Origin::Auto, Mode::Live)
    );
    assert_eq!(job.lease, "auto");
    assert_eq!(job.author_id, "1000000000000000042");
    assert_eq!(job.attachments.len(), 1);
    assert!(job.attachments[0].is_voice);
    assert!(!job.attachments[0].octet_only);
    assert_eq!((job.index, job.try_n), (0, 1));
}

#[test]
fn dm_message_has_no_guild() {
    let msg =
        parse_message_create(d_of(include_str!("fixtures/gw_message_dm_voice.json"))).unwrap();
    assert_eq!(msg.guild_id, None);
    let job = auto_voice_job(&msg, &[0], Mode::Shadow, 1);
    assert_eq!(job.guild_id, None);
    assert!(job.to_json().contains("\"guild_id\":null"));
}

#[test]
fn lenient_on_odd_fields() {
    let msg =
        parse_message_create(d_of(include_str!("fixtures/gw_message_odd_fields.json"))).unwrap();
    assert_eq!(msg.flags, 0);
    // A number in `content` reads as text; a non-string username reads as empty; "yes" is not true.
    assert_eq!(msg.content.as_deref(), Some("12345"));
    assert_eq!(msg.author.username, "");
    assert!(!msg.author.bot);
    assert_eq!(msg.guild_id, None);
    // Non-object elements are skipped; the remaining two keep their order.
    assert_eq!(msg.attachments.len(), 2);
    let odd = &msg.attachments[0];
    assert_eq!(odd.id, "1310000000000000121"); // numeric snowflake read as text
    assert_eq!(odd.size, 4096); // numeric string
    assert_eq!(odd.duration_secs, Some(3.5));
    assert!(odd.waveform.is_none());
    assert_eq!(odd.content_type, None);
    assert_eq!(odd.flags, 0);
    assert_eq!(msg.attachments[1].filename, "note.flac");
    assert_eq!(msg.attachments[1].url, "");
    // odd.ogg matches by extension; note.flac does not.
    assert_eq!(
        decide_message(&msg, Some(BOT)),
        MessageDecision::Voice { indices: vec![0] }
    );
}

#[test]
fn missing_id_or_invalid_json_fail() {
    assert_eq!(
        parse_message_create(d_of(include_str!("fixtures/gw_message_no_id.json"))).unwrap_err(),
        ModelError::MissingId
    );
    assert!(matches!(
        parse_message_create("{\"id\":"),
        Err(ModelError::Json(_))
    ));
    assert!(matches!(
        parse_message_create("[1,2]"),
        Err(ModelError::Json(_))
    ));
}

#[test]
fn self_filter_comes_first() {
    let msg = parse_message_create(d_of(include_str!("fixtures/gw_message_self.json"))).unwrap();
    assert_eq!(decide_message(&msg, Some(BOT)), MessageDecision::IgnoreSelf);
    // Before READY nothing is known about the bot user: the message is processed.
    assert_eq!(decide_message(&msg, None), MessageDecision::Health);
}

#[test]
fn health_before_attachments() {
    let msg = parse_message_create(d_of(include_str!(
        "fixtures/gw_message_health_with_audio.json"
    )))
    .unwrap();
    assert_eq!(decide_message(&msg, Some(BOT)), MessageDecision::Health);
    let msg = parse_message_create(d_of(include_str!("fixtures/gw_message_health.json"))).unwrap();
    assert_eq!(decide_message(&msg, Some(BOT)), MessageDecision::Health);
    let job = health_job(&msg, Mode::Live, 5);
    assert_eq!(job.kind, JobKind::Health);
    assert!(job.attachments.is_empty());
}

#[test]
fn bots_and_webhooks_are_processed() {
    let msg =
        parse_message_create(d_of(include_str!("fixtures/gw_message_bot_voice.json"))).unwrap();
    assert!(msg.author.bot);
    assert_eq!(
        decide_message(&msg, Some(BOT)),
        MessageDecision::Voice { indices: vec![0] }
    );
    let msg =
        parse_message_create(d_of(include_str!("fixtures/gw_message_webhook_voice.json"))).unwrap();
    assert_eq!(msg.webhook_id.as_deref(), Some("1290000000000000005"));
    assert_eq!(
        decide_message(&msg, Some(BOT)),
        MessageDecision::Voice { indices: vec![0] }
    );
}

#[test]
fn attachment_order_is_kept() {
    let msg = parse_message_create(d_of(include_str!("fixtures/gw_message_multi.json"))).unwrap();
    let MessageDecision::Voice { indices } = decide_message(&msg, Some(BOT)) else {
        panic!("expected voice");
    };
    assert_eq!(indices, vec![1, 3, 4]);
    let job = auto_voice_job(&msg, &indices, Mode::Live, 1);
    let names: Vec<&str> = job
        .attachments
        .iter()
        .map(|a| a.filename.as_str())
        .collect();
    assert_eq!(names, ["first.mp3", "SPOILER_second.ogg", "dump.bin"]);
    assert!(job.attachments[1].spoiler());
    assert!(job.attachments[2].spoiler()); // IS_SPOILER flag
    assert!(job.attachments[2].octet_only);
    assert!(!job.attachments[0].octet_only);
}

#[test]
fn at_most_ten_voice_attachments() {
    let atts: Vec<String> = (0..12)
        .map(|i| format!(r#"{{"id":"{i}","filename":"a{i}.ogg","size":10,"url":"https://cdn.discordapp.com/{i}","content_type":"audio/ogg"}}"#))
        .collect();
    let d = format!(
        r#"{{"id":"5","channel_id":"6","author":{{"id":"7","username":"u"}},"attachments":[{}]}}"#,
        atts.join(",")
    );
    let msg = parse_message_create(&d).unwrap();
    let MessageDecision::Voice { indices } = decide_message(&msg, Some(BOT)) else {
        panic!("expected voice");
    };
    assert_eq!(indices.len(), 10);
}

#[test]
fn author_display_like_discord_py() {
    assert_eq!(author_display("lea.martin", Some("0")), "lea.martin");
    assert_eq!(author_display("oldtimer", Some("1234")), "oldtimer#1234");
    assert_eq!(author_display("Recorder", Some("0000")), "Recorder#0000");
    assert_eq!(author_display("x", None), "x");
    let msg =
        parse_message_create(d_of(include_str!("fixtures/gw_message_dm_voice.json"))).unwrap();
    assert_eq!(
        received_log(&msg),
        "\u{1F6EC} Received message 1310000000000000110 from oldtimer#1234 with 1 attachments"
    );
}

#[test]
fn ready_parses() {
    let ready = parse_ready(d_of(include_str!("fixtures/gw_ready.json"))).unwrap();
    assert_eq!(ready.session_id, "7d3f0c1e9a8b4f2a6c5d4e3f2a1b0c9d");
    assert_eq!(
        ready.resume_gateway_url,
        "wss://gateway-us-east1-c.discord.gg"
    );
    assert_eq!(ready.user.id, "1200000000000000001");
    assert_eq!(ready.user.username, "GirlsBot");
    let legacy = parse_ready(d_of(include_str!("fixtures/gw_ready_legacy_name.json"))).unwrap();
    assert_eq!(
        author_display(&legacy.user.username, legacy.user.discriminator.as_deref()),
        "GirlsBot#1234"
    );
}
