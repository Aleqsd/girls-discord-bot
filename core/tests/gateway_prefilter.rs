//! Stage B pre-filter (§9.6 row `gateway::prefilter`).

use girls_core::gateway::envelope::{decode_frame, Frame};
use girls_core::gateway::model::{decide_message, parse_message_create, MessageDecision};
use girls_core::gateway::prefilter::{
    has_health_trigger, has_nonempty_attachments, prefilter_message_create,
};

const BOT: &str = "1200000000000000001";

fn d_of(frame: &str) -> &str {
    match decode_frame(frame) {
        Ok(Frame::Dispatch { d, .. }) => d,
        other => panic!("{other:?}"),
    }
}

#[test]
fn voice_passes_text_does_not() {
    assert!(prefilter_message_create(d_of(include_str!(
        "fixtures/gw_message_voice.json"
    ))));
    assert!(prefilter_message_create(d_of(include_str!(
        "fixtures/gw_message_dm_voice.json"
    ))));
    // The text fixture has `"attachments": [{"x":1}]` inside its content (escaped quotes) and a `!`
    // not followed by a trigger: neither rule matches.
    assert!(!prefilter_message_create(d_of(include_str!(
        "fixtures/gw_message_text.json"
    ))));
}

#[test]
fn reply_to_voice_passes_then_is_ignored() {
    let d = d_of(include_str!("fixtures/gw_message_reply_to_voice.json"));
    assert!(prefilter_message_create(d));
    let msg = parse_message_create(d).unwrap();
    assert_eq!(decide_message(&msg, Some(BOT)), MessageDecision::NoVoice);
}

#[test]
fn voice_reply_to_text_message_passes() {
    // The referenced (text) message's empty array comes first; every occurrence is checked.
    let d = d_of(include_str!("fixtures/gw_message_voice_reply_to_text.json"));
    let first = d.find("\"attachments\"").unwrap();
    let last = d.rfind("\"attachments\"").unwrap();
    assert!(first < last);
    assert!(prefilter_message_create(d));
    let msg = parse_message_create(d).unwrap();
    assert_eq!(
        decide_message(&msg, Some(BOT)),
        MessageDecision::Voice { indices: vec![0] }
    );
}

#[test]
fn forward_passes_then_is_ignored() {
    let d = d_of(include_str!("fixtures/gw_message_forward.json"));
    assert!(prefilter_message_create(d));
    let msg = parse_message_create(d).unwrap();
    assert_eq!(decide_message(&msg, Some(BOT)), MessageDecision::NoVoice);
}

#[test]
fn health_triggers() {
    assert!(prefilter_message_create(d_of(include_str!(
        "fixtures/gw_message_health.json"
    ))));
    assert!(prefilter_message_create(d_of(include_str!(
        "fixtures/gw_message_health_with_audio.json"
    ))));
    assert!(has_health_trigger(br#"{"content":"!health"}"#));
    assert!(has_health_trigger(br#"{"content":"!Ping"}"#));
    assert!(has_health_trigger(br#"{"content":"salut!ping"}"#)); // false positive, resolved later
    assert!(!has_health_trigger(br#"{"content":"salut!"}"#));
    assert!(!has_health_trigger(br#"{"content":"! health"}"#));
    assert!(!has_health_trigger(br#"{"content":"!pin"}"#));
}

#[test]
fn whitespace_around_colon_and_bracket() {
    assert!(has_nonempty_attachments(
        br#"{"attachments" : [ {"id":"1"}]}"#
    ));
    assert!(has_nonempty_attachments(
        b"{\"attachments\"\n:\n[\n\t{\"id\":\"1\"}]}"
    ));
    assert!(!has_nonempty_attachments(br#"{"attachments" : [ ]}"#));
    assert!(!has_nonempty_attachments(br#"{"attachments":null}"#));
    assert!(!has_nonempty_attachments(
        br#"{"name":"attachments","x":[{"a":1}]}"#
    ));
    assert!(!has_nonempty_attachments(
        br#"{"content":"\"attachments\":[{"}"#
    ));
    assert!(has_nonempty_attachments(
        br#"{"a":{"attachments":[]},"attachments":[{"id":"1"}]}"#
    ));
    assert!(!has_nonempty_attachments(b""));
    assert!(!has_nonempty_attachments(br#"{"attachments""#));
}
