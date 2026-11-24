//! Stage A head routing, the string-aware scanner and frame decoding (§9.6 row `gateway::envelope`).

use girls_core::gateway::envelope::{
    decode_frame, route_head, scan_envelope, stage_a, top_level_string, Frame, FrameError,
    HeadRoute, StageA, HEAD_UNITS,
};

/// The DO copies the first 96 UTF-16 units of a frame.
fn head(frame: &str) -> String {
    let units: Vec<u16> = frame.encode_utf16().take(HEAD_UNITS as usize).collect();
    String::from_utf16_lossy(&units)
}

#[test]
fn route_head_on_ack_and_hello() {
    let ack = include_str!("fixtures/gw_heartbeat_ack.json");
    assert_eq!(
        route_head(&head(ack)),
        HeadRoute::Known {
            op: 11,
            s: None,
            t: None
        }
    );
    assert_eq!(stage_a(&head(ack)), StageA::CopyFull);
    let hello = include_str!("fixtures/gw_hello.json");
    assert_eq!(
        route_head(&head(hello)),
        HeadRoute::Known {
            op: 10,
            s: None,
            t: None
        }
    );
    assert_eq!(stage_a(&head(hello)), StageA::CopyFull);
}

#[test]
fn route_head_dispatches() {
    let voice = include_str!("fixtures/gw_message_voice.json");
    assert_eq!(
        route_head(&head(voice)),
        HeadRoute::Known {
            op: 0,
            s: Some(12),
            t: Some("MESSAGE_CREATE".to_owned())
        }
    );
    assert_eq!(stage_a(&head(voice)), StageA::CopyFull);
    let ready = include_str!("fixtures/gw_ready.json");
    assert_eq!(stage_a(&head(ready)), StageA::CopyFull);
    let resumed = include_str!("fixtures/gw_resumed.json");
    assert_eq!(stage_a(&head(resumed)), StageA::CopyFull);
    let guild = include_str!("fixtures/gw_guild_create.json");
    assert_eq!(
        stage_a(&head(guild)),
        StageA::SeqOnly {
            s: Some(2),
            interaction: false
        }
    );
    let update = include_str!("fixtures/gw_message_update.json");
    assert_eq!(
        stage_a(&head(update)),
        StageA::SeqOnly {
            s: Some(78),
            interaction: false
        }
    );
    let interaction = include_str!("fixtures/gw_interaction_create.json");
    assert_eq!(
        stage_a(&head(interaction)),
        StageA::SeqOnly {
            s: Some(77),
            interaction: true
        }
    );
}

#[test]
fn route_head_key_orders() {
    // op first, then s and t.
    let f = r#"{"op":0,"s":5,"t":"TYPING_START","d":{"channel_id":"1"}}"#;
    assert_eq!(
        route_head(f),
        HeadRoute::Known {
            op: 0,
            s: Some(5),
            t: Some("TYPING_START".to_owned())
        }
    );
    // Whitespace everywhere.
    let f = "{ \"s\" : 6 ,\n \"op\" : 0 , \"t\" : \"MESSAGE_CREATE\" , \"d\" : {} }";
    assert_eq!(stage_a(f), StageA::CopyFull);
    // d first: the head cannot tell, copy the whole frame.
    let f = r#"{"d":{"id":"1","content":"x"},"op":0,"s":7,"t":"MESSAGE_DELETE"}"#;
    assert_eq!(route_head(f), HeadRoute::NeedFull);
    assert_eq!(stage_a(f), StageA::CopyFull);
    // Keys missing from a truncated head.
    let long = format!(
        r#"{{"x":"{}","op":0,"s":1,"t":"GUILD_CREATE","d":{{}}}}"#,
        "a".repeat(200)
    );
    assert_eq!(route_head(&head(&long)), HeadRoute::NeedFull);
    // Garbage.
    assert_eq!(route_head("not json"), HeadRoute::NeedFull);
    assert_eq!(route_head(""), HeadRoute::NeedFull);
    assert_eq!(route_head(r#"{"op":"zero"}"#), HeadRoute::NeedFull);
}

#[test]
fn scan_envelope_handles_strings_braces_and_unicode() {
    let f = r#"{"t":"MESSAGE_CREATE","s":9,"op":0,"d":{"content":"a \"}\" { [ ] \\ é 😀 é","x":[1,{"y":"}"}]}}"#;
    let raw = scan_envelope(f).unwrap();
    assert_eq!(raw.op, Some(0));
    assert_eq!(raw.s, Some(9));
    assert_eq!(raw.t, Some("MESSAGE_CREATE"));
    let d = raw.d.unwrap();
    assert!(d.starts_with("{\"content\""));
    assert!(d.ends_with("}]}"));
    let parsed: serde_json::Value = serde_json::from_str(d).unwrap();
    assert_eq!(parsed["x"][1]["y"], "}");

    // d before the other keys.
    let f = r#"{"d":{"a":"\"op\":1"},"op":0,"t":"X","s":3}"#;
    let raw = scan_envelope(f).unwrap();
    assert_eq!((raw.op, raw.s, raw.t), (Some(0), Some(3), Some("X")));
    assert_eq!(raw.d, Some(r#"{"a":"\"op\":1"}"#));
}

#[test]
fn scan_envelope_rejects_truncation() {
    let full = include_str!("fixtures/gw_message_voice.json");
    for cut in [10, 100, full.len() / 2, full.trim_end().len() - 1] {
        let mut cut = cut;
        while !full.is_char_boundary(cut) {
            cut -= 1;
        }
        assert_eq!(
            scan_envelope(&full[..cut]),
            Err(FrameError::Malformed),
            "cut {cut}"
        );
    }
    assert!(scan_envelope(full).is_ok());
    assert_eq!(
        scan_envelope(r#"{"op":0,"d":"unterminated}"#),
        Err(FrameError::Malformed)
    );
    assert_eq!(scan_envelope("[]"), Err(FrameError::Malformed));
}

#[test]
fn decode_frames() {
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_hello.json")),
        Ok(Frame::Hello {
            heartbeat_interval_ms: 41_250
        })
    );
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_heartbeat_ack.json")),
        Ok(Frame::HeartbeatAck)
    );
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_heartbeat_request.json")),
        Ok(Frame::HeartbeatRequest)
    );
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_reconnect.json")),
        Ok(Frame::Reconnect)
    );
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_invalid_session_true.json")),
        Ok(Frame::InvalidSession { resumable: true })
    );
    assert_eq!(
        decode_frame(include_str!("fixtures/gw_invalid_session_false.json")),
        Ok(Frame::InvalidSession { resumable: false })
    );
    match decode_frame(include_str!("fixtures/gw_resumed.json")) {
        Ok(Frame::Dispatch { t, s, .. }) => assert_eq!((t, s), ("RESUMED", Some(4242))),
        other => panic!("{other:?}"),
    }
    match decode_frame(include_str!("fixtures/gw_message_voice.json")) {
        Ok(Frame::Dispatch { t, s, d }) => {
            assert_eq!((t, s), ("MESSAGE_CREATE", Some(12)));
            assert!(d.starts_with('{') && d.ends_with('}'));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        decode_frame(r#"{"op":3,"d":null}"#),
        Ok(Frame::Other { op: 3 })
    );
    assert_eq!(
        decode_frame(r#"{"op":10,"d":{}}"#),
        Err(FrameError::BadHello)
    );
    assert_eq!(
        decode_frame(r#"{"op":10,"d":{"heartbeat_interval":0}}"#),
        Err(FrameError::BadHello)
    );
    assert_eq!(decode_frame(r#"{"d":null}"#), Err(FrameError::MissingOp));
}

#[test]
fn fallback_message_id_scanner() {
    let d =
        r#"{"content":"{\"id\":\"999\"}","nested":{"id":"888"},"id":"1310000000000000010","x":1}"#;
    assert_eq!(top_level_string(d, "id"), Some("1310000000000000010"));
    assert_eq!(top_level_string(r#"{"id":12}"#, "id"), None);
    assert_eq!(top_level_string("garbage", "id"), None);
}
