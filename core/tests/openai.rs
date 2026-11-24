//! OpenAI fallbacks (§9.6 row `openai`).

use girls_core::openai::*;

#[test]
fn output_text_concatenates_message_parts() {
    let two_messages = r#"{"id":"resp_1","status":"completed","output":[
        {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thinking"}]},
        {"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"Elle sera ","annotations":[]},
            {"type":"refusal","refusal":"no"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"en retard.","annotations":[]}]}
    ]}"#;
    assert_eq!(
        responses_output_text(two_messages).as_deref(),
        Some("Elle sera en retard.")
    );
    let refusal_only = r#"{"status":"completed","output":[{"type":"message","content":[{"type":"refusal","refusal":"Je ne peux pas."}]}]}"#;
    assert_eq!(responses_output_text(refusal_only), None);
    let reasoning_only = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"reasoning","summary":[]}]}"#;
    assert_eq!(responses_output_text(reasoning_only), None);
    let incomplete_with_text = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"Elle arrive"}]}]}"#;
    assert_eq!(
        responses_output_text(incomplete_with_text).as_deref(),
        Some("Elle arrive")
    );
    assert_eq!(responses_output_text(r#"{"output":[]}"#), None);
    assert_eq!(
        responses_output_text(
            r#"{"output":[{"type":"message","content":[{"type":"output_text","text":""}]}]}"#
        ),
        None
    );
    assert_eq!(responses_output_text("{}"), None);
    assert_eq!(responses_output_text("not json"), None);
}

#[test]
fn summary_body_exact() {
    assert_eq!(
        summary_body("gpt-6-luna", "Salut \"toi\""),
        concat!(
            r#"{"model":"gpt-6-luna","input":[{"role":"system","content":"Tu es une assistante utile appelée GirlsBot. "#,
            r#"Résume en UNE phrase claire et factuelle le message vocal fourni. Utilise la langue du texte lorsque c'est possible. "#,
            r#"Pas de sarcasme, pas d'emoji, pas de jugement. Limite la réponse à 140 caractères."},"#,
            r#"{"role":"user","content":"Salut \"toi\""}],"max_output_tokens":80,"reasoning":{"effort":"none"},"#,
            r#""text":{"verbosity":"low"},"store":false}"#
        )
    );
}

#[test]
fn language_field_per_model() {
    assert_eq!(
        transcription_language_field("gpt-transcribe"),
        "languages[]"
    );
    assert_eq!(
        transcription_language_field("gpt-6-transcribe"),
        "languages[]"
    );
    assert_eq!(transcription_language_field("whisper-1"), "language");
    assert_eq!(
        transcription_language_field("gpt-4o-mini-transcribe"),
        "language"
    );
    assert_eq!(
        transcription_language_field("gpt-4o-transcribe"),
        "language"
    );
}

#[test]
fn multipart_framing() {
    let boundary = multipart_boundary(0x0123_4567_89ab_cdef_0011_2233_4455_6677);
    assert_eq!(boundary, "----girls0123456789abcdef0011223344556677");
    let prefix = multipart_prefix(
        &boundary,
        "gpt-transcribe",
        Some("fr"),
        "voice-message.ogg",
        "audio/ogg",
    );
    assert_eq!(
        prefix,
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-transcribe\r\n\
             --{b}\r\nContent-Disposition: form-data; name=\"languages[]\"\r\n\r\nfr\r\n\
             --{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice-message.ogg\"\r\nContent-Type: audio/ogg\r\n\r\n",
            b = boundary
        )
    );
    let suffix = multipart_suffix(&boundary);
    assert_eq!(suffix, format!("\r\n--{boundary}--\r\n"));
    assert_eq!(
        multipart_content_type(&boundary),
        format!("multipart/form-data; boundary={boundary}")
    );
    assert_eq!(
        multipart_len(&prefix, 48_213, &suffix),
        prefix.len() as u64 + 48_213 + suffix.len() as u64
    );
    // No locale: no language field; singular field for whisper-1.
    let p = multipart_prefix(&boundary, "gpt-transcribe", None, "a.mp3", "audio/mpeg");
    assert!(!p.contains("language"));
    let p = multipart_prefix(&boundary, "whisper-1", Some("en"), "a.mp3", "audio/mpeg");
    assert!(p.contains("name=\"language\"\r\n\r\nen\r\n"));
    // The whole body parses as multipart: header/body separators and the closing boundary.
    let body = format!("{prefix}OggS...{suffix}");
    assert_eq!(body.matches(&format!("--{boundary}\r\n")).count(), 3);
    assert!(body.ends_with(&format!("--{boundary}--\r\n")));
}

#[test]
fn filename_escaping() {
    assert_eq!(
        escape_multipart_filename("voice-message.ogg"),
        "voice-message.ogg"
    );
    assert_eq!(escape_multipart_filename("a\"b.ogg"), "a%22b.ogg");
    assert_eq!(
        escape_multipart_filename("a\r\nContent-Type: x\r\n.ogg"),
        "aContent-Type: x.ogg"
    );
    assert_eq!(escape_multipart_filename("vocal été.ogg"), "vocal été.ogg");
    let p = multipart_prefix("B", "m", None, "x\"\r\ny.ogg", "audio/ogg");
    assert!(p.contains("filename=\"x%22y.ogg\"\r\n"));
}

#[test]
fn transcription_parsing() {
    assert_eq!(
        parse_transcription(r#"{"text":" Bonjour à tous. ","usage":{"seconds":3}}"#),
        Ok(TranscriptionText::Text("Bonjour à tous.".to_owned()))
    );
    assert_eq!(
        parse_transcription(r#"{"text":"  \n\t "}"#),
        Ok(TranscriptionText::Empty)
    );
    assert_eq!(
        parse_transcription(r#"{"text":""}"#),
        Ok(TranscriptionText::Empty)
    );
    assert_eq!(
        parse_transcription(r#"{"text":null}"#),
        Ok(TranscriptionText::Empty)
    );
    assert_eq!(parse_transcription(r#"{}"#), Ok(TranscriptionText::Empty));
    assert!(parse_transcription("<html>").is_err());
}

#[test]
fn retry_after_header() {
    assert_eq!(retry_after_ms(Some("2")), Some(2_000));
    assert_eq!(retry_after_ms(Some("0.5")), Some(500));
    assert_eq!(retry_after_ms(Some("5")), Some(5_000));
    assert_eq!(retry_after_ms(Some("6")), None);
    assert_eq!(retry_after_ms(Some("soon")), None);
    assert_eq!(retry_after_ms(None), None);
    assert_eq!(
        transcription_failed_log("a.ogg", "HTTP 503"),
        "\u{274C} Transcription failed for a.ogg: HTTP 503"
    );
    assert_eq!(
        summary_failed_log("gpt-6-luna", "HTTP 429"),
        "\u{274C} Summary generation failed (gpt-6-luna): HTTP 429"
    );
}

#[test]
fn upload_plans() {
    use girls_core::config::UploadMode;
    const MAX: u64 = 26_214_400;
    // The base64-mode buffer is reused.
    assert_eq!(
        upload_plan(true, UploadMode::Stream, None, 900_000, MAX),
        UploadPlan::FromBuffer
    );
    // Streamed when the CDN length equals att.size.
    assert_eq!(
        upload_plan(false, UploadMode::Stream, Some(20_000_000), 20_000_000, MAX),
        UploadPlan::Stream {
            file_len: 20_000_000
        }
    );
    // Mismatch or missing length: buffered only up to 8 MB, else transient.
    assert_eq!(
        upload_plan(false, UploadMode::Stream, Some(5_000_001), 5_000_000, MAX),
        UploadPlan::Buffered
    );
    assert_eq!(
        upload_plan(false, UploadMode::Stream, None, 8_388_608, MAX),
        UploadPlan::Buffered
    );
    assert_eq!(
        upload_plan(false, UploadMode::Stream, None, 8_388_609, MAX),
        UploadPlan::LengthMismatch
    );
    assert_eq!(
        upload_plan(false, UploadMode::Stream, Some(20_000_001), 20_000_000, MAX),
        UploadPlan::LengthMismatch
    );
    // Content-Length above the limit: S5 + S9.
    assert_eq!(
        upload_plan(false, UploadMode::Stream, Some(MAX + 1), 100, MAX),
        UploadPlan::TooLarge
    );
    assert_eq!(
        upload_plan(false, UploadMode::Buffered, Some(MAX + 1), 100, MAX),
        UploadPlan::TooLarge
    );
    // Contingency mode.
    assert_eq!(
        upload_plan(false, UploadMode::Buffered, Some(100), 100, MAX),
        UploadPlan::Buffered
    );
}

#[test]
fn transcription_billed_duration() {
    let reply = |json: &str| parse_transcription_reply(json).unwrap();
    let r = reply(r#"{"text":" Salut. ","usage":{"type":"duration","seconds":42.5}}"#);
    assert_eq!(r.text, TranscriptionText::Text("Salut.".to_owned()));
    assert_eq!(r.billed_seconds, Some(42.5));
    assert_eq!(
        reply(r#"{"text":"a","usage":{"seconds":3}}"#).billed_seconds,
        Some(3.0)
    );
    // Token-based usage carries no duration.
    let tokens = r#"{"text":"a","usage":{"type":"tokens","input_tokens":120,"output_tokens":9,"total_tokens":129,"input_token_details":{"audio_tokens":100,"text_tokens":20}}}"#;
    assert_eq!(reply(tokens).billed_seconds, None);
    // Unknown or broken usage never fails the transcript.
    for json in [
        r#"{"text":"a"}"#,
        r#"{"text":"a","usage":null}"#,
        r#"{"text":"a","usage":"60s"}"#,
        r#"{"text":"a","usage":{"type":"duration","seconds":"60"}}"#,
        r#"{"text":"a","usage":{"type":"duration","seconds":-1}}"#,
        r#"{"text":"a","usage":[1,2]}"#,
    ] {
        let r = reply(json);
        assert_eq!(r.text, TranscriptionText::Text("a".to_owned()), "{json}");
        assert_eq!(r.billed_seconds, None, "{json}");
    }
    assert!(parse_transcription_reply("<html>").is_err());
}

#[test]
fn transcription_usage_shape_is_logged() {
    let reply = |json: &str| parse_transcription_reply(json).unwrap();
    let duration = reply(r#"{"text":"a","usage":{"type":"duration","seconds":42.5}}"#);
    // Compact JSON, keys sorted.
    assert_eq!(
        duration.usage.as_deref(),
        Some(r#"{"seconds":42.5,"type":"duration"}"#)
    );
    assert_eq!(
        usage_log(duration.usage.as_deref()),
        "\u{1F9FE} OpenAI transcription usage: {\"seconds\":42.5,\"type\":\"duration\"}"
    );
    let tokens = reply(
        r#"{"text":"a","usage":{"type":"tokens","input_tokens":120,"input_token_details":{"audio_tokens":100}}}"#,
    );
    assert_eq!(
        tokens.usage.as_deref(),
        Some(r#"{"input_token_details":{"audio_tokens":100},"input_tokens":120,"type":"tokens"}"#)
    );
    for json in [r#"{"text":"a"}"#, r#"{"text":"a","usage":null}"#] {
        let r = reply(json);
        assert_eq!(r.usage, None, "{json}");
        assert_eq!(
            usage_log(r.usage.as_deref()),
            "\u{1F9FE} OpenAI transcription answer carries no usage"
        );
    }
    // Each shape has its own hourly gate.
    assert_eq!(
        usage_log_key(duration.usage.as_deref()),
        "openai-usage:duration"
    );
    assert_eq!(
        usage_log_key(tokens.usage.as_deref()),
        "openai-usage:tokens"
    );
    assert_eq!(usage_log_key(None), "openai-usage:none");
    assert_eq!(usage_log_key(Some("{\"seconds\":3}")), "openai-usage:other");
    assert_eq!(usage_log_key(Some("{\"type\":7}")), "openai-usage:other");
    assert_eq!(usage_log_key(Some("{\"note\":\"é…")), "openai-usage:other"); // cut JSON
                                                                             // A huge or odd usage value is cut for the log (never the transcript).
    let long = format!(r#"{{"text":"a","usage":{{"note":"{}"}}}}"#, "é".repeat(500));
    let r = reply(&long);
    let usage = r.usage.unwrap();
    assert_eq!(usage.chars().count(), USAGE_LOG_MAX_CHARS + 1);
    assert!(usage.ends_with('…'));
    assert_eq!(r.text, TranscriptionText::Text("a".to_owned()));
}
