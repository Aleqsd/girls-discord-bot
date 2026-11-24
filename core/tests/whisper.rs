//! Workers AI (§9.6 row `whisper`): results, error classes, timeouts, neuron estimates, routing.

use girls_core::outcome::WaiMiss;
use girls_core::whisper::*;

#[test]
fn interpret_whisper_results() {
    let out: WaiWhisperOut = serde_json::from_str(
        r#"{"text":" Bonjour, je serai en retard.","word_count":5,"segments":[],"vtt":"WEBVTT",
            "transcription_info":{"language":"fr","language_probability":0.98,"duration":3.2,"duration_after_vad":2.9}}"#,
    )
    .unwrap();
    assert_eq!(
        interpret_wai(&out),
        WaiResult::Text("Bonjour, je serai en retard.".to_owned())
    );
    let empty: WaiWhisperOut =
        serde_json::from_str(r#"{"text":"  ","transcription_info":{"duration":12.5}}"#).unwrap();
    assert_eq!(
        interpret_wai(&empty),
        WaiResult::Empty {
            duration: Some(12.5)
        }
    );
    let missing: WaiWhisperOut = serde_json::from_str("{}").unwrap();
    assert_eq!(interpret_wai(&missing), WaiResult::Empty { duration: None });
}

#[test]
fn every_error_code() {
    let cases = [
        (
            "AiError: 3036: You have used up your daily free allocation of 10,000 neurons.",
            WaiErrorClass::Quota,
        ),
        (
            "3040: Capacity temporarily exceeded, please try again.",
            WaiErrorClass::Transient,
        ),
        (
            "InferenceUpstreamError: 3007: Request timeout",
            WaiErrorClass::Transient,
        ),
        ("3008: Request was aborted", WaiErrorClass::Transient),
        (
            "5035: This model requires a Workers Paid plan.",
            WaiErrorClass::PaidOnly,
        ),
        ("3006: Request is too large", WaiErrorClass::Permanent),
        (
            "5004: Invalid data type for base64 input: object",
            WaiErrorClass::Permanent,
        ),
        (
            "5007: No such model @cf/x or task",
            WaiErrorClass::Permanent,
        ),
        ("Network connection lost.", WaiErrorClass::Transient),
        ("TypeError: fetch failed", WaiErrorClass::Transient),
        (
            "You have used up your daily free allocation",
            WaiErrorClass::Quota,
        ),
        ("something odd happened", WaiErrorClass::Permanent),
        // A 5-digit number is not a code; a model name with digits neither.
        (
            "error 30360 in @cf/openai/whisper-large-v3-turbo",
            WaiErrorClass::Permanent,
        ),
    ];
    for (message, class) in cases {
        assert_eq!(classify_wai_error(message), class, "{message}");
    }
    assert_eq!(WaiErrorClass::Transient.miss(), WaiMiss::Transient);
    for c in [
        WaiErrorClass::Quota,
        WaiErrorClass::PaidOnly,
        WaiErrorClass::Permanent,
    ] {
        assert_eq!(c.miss(), WaiMiss::Other);
    }
}

#[test]
fn quota_and_paid_only_state() {
    let day0 = 1_795_478_400_000; // 2026-11-24T00:00:00Z
    let mut s = WaiIsolateState::default();
    assert!(!s.exhausted_today(day0));
    assert!(s.record(WaiErrorClass::Quota, true, day0 + 1_000));
    assert!(
        !s.record(WaiErrorClass::Quota, false, day0 + 2_000),
        "warned once per day"
    );
    assert!(s.exhausted_today(day0 + 86_399_999));
    assert!(!s.exhausted_today(day0 + 86_400_000), "resets at 00:00 UTC");
    assert!(!s.record(WaiErrorClass::PaidOnly, false, day0));
    assert!(s.gemma_disabled && !s.whisper_disabled);
    s.record(WaiErrorClass::Transient, true, day0);
    assert!(!s.whisper_disabled);
}

#[test]
fn timeout_bounds() {
    assert_eq!(whisper_timeout_ms(0.0), 30_000);
    assert_eq!(whisper_timeout_ms(1.0), 34_000);
    assert_eq!(whisper_timeout_ms(10.0), 70_000);
    assert_eq!(whisper_timeout_ms(1_000.0), 180_000);
    assert_eq!(whisper_timeout_ms(-5.0), 30_000);
    assert_eq!(whisper_timeout_ms(f64::NAN), 180_000);
    assert_eq!(openai_transcription_timeout_ms(0.0), 60_000);
    assert_eq!(openai_transcription_timeout_ms(20.0), 120_000);
    assert_eq!(openai_transcription_timeout_ms(109.0), 387_000);
    assert_eq!(openai_transcription_timeout_ms(500.0), 480_000);
    assert_eq!((GEMMA_TIMEOUT_MS, LUNA_TIMEOUT_MS), (15_000, 20_000));
}

#[test]
fn neuron_estimates() {
    assert!((whisper_neurons(60.0) - 46.63).abs() < 1e-9);
    assert!((whisper_neurons(45.0) - 34.9725).abs() < 1e-9);
    assert_eq!(whisper_neurons(-1.0), 0.0);
    // 214 audio minutes fit in the 10,000 free neurons.
    assert!(whisper_neurons(214.0 * 60.0) < 10_000.0);
    assert!(whisper_neurons(215.0 * 60.0) > 10_000.0);
    assert!((gemma_neurons(1_000_000, 0) - 9_091.0).abs() < 1e-9);
    assert!((gemma_neurons(0, 1_000_000) - 27_273.0).abs() < 1e-9);
    // ≈ 1.9 + 2.27 m neurons for an m-minute message (≈ 900 characters per minute).
    let one_minute = gemma_neurons_estimate(900);
    assert!((one_minute - (1.9 + 2.27)).abs() < 0.1, "{one_minute}");
    let five = gemma_neurons_estimate(4_500);
    assert!((five - (1.9 + 5.0 * 2.27)).abs() < 0.2, "{five}");
    let resp = GemmaResponse {
        choices: vec![],
        usage: Some(GemmaUsage {
            prompt_tokens: 400,
            completion_tokens: 40,
        }),
    };
    assert!((gemma_spend(Some(&resp), 0) - gemma_neurons(400, 40)).abs() < 1e-12);
    assert!((gemma_spend(None, 900) - one_minute).abs() < 1e-12);
}

#[test]
fn routing() {
    let now = 1_795_478_400_000;
    let fresh = WaiIsolateState::default();
    assert_eq!(
        transcription_route(true, &fresh, 48_213, 1_000_000, now),
        TranscriptionRoute::WorkersAi
    );
    assert_eq!(
        transcription_route(true, &fresh, 1_000_000, 1_000_000, now),
        TranscriptionRoute::WorkersAi
    );
    assert_eq!(
        transcription_route(true, &fresh, 1_000_001, 1_000_000, now),
        TranscriptionRoute::OpenAi
    );
    assert_eq!(
        transcription_route(false, &fresh, 1, 1_000_000, now),
        TranscriptionRoute::OpenAi
    );
    let mut exhausted = WaiIsolateState::default();
    exhausted.record(WaiErrorClass::Quota, true, now);
    assert_eq!(
        transcription_route(true, &exhausted, 1, 1_000_000, now),
        TranscriptionRoute::OpenAi
    );
    let mut paid = WaiIsolateState::default();
    paid.record(WaiErrorClass::PaidOnly, true, now);
    assert_eq!(
        transcription_route(true, &paid, 1, 1_000_000, now),
        TranscriptionRoute::OpenAi
    );

    assert_eq!(
        summary_plan(true, &fresh, 1_000.0, 8_000.0, false, now),
        SummaryPlan {
            gemma: true,
            luna: true
        }
    );
    assert_eq!(
        summary_plan(true, &fresh, 8_000.0, 8_000.0, false, now),
        SummaryPlan {
            gemma: true,
            luna: true
        }
    );
    assert_eq!(
        summary_plan(true, &fresh, 8_000.1, 8_000.0, false, now),
        SummaryPlan {
            gemma: false,
            luna: true
        }
    );
    assert_eq!(
        summary_plan(true, &fresh, 0.0, 8_000.0, true, now),
        SummaryPlan {
            gemma: true,
            luna: false
        }
    );
    assert_eq!(
        summary_plan(false, &fresh, 0.0, 8_000.0, false, now),
        SummaryPlan {
            gemma: false,
            luna: true
        }
    );
    assert!(!summary_plan(true, &exhausted, 0.0, 8_000.0, false, now).gemma);
}

#[test]
fn request_shapes() {
    assert_eq!(
        serde_json::to_string(&whisper_options(Some("fr"))).unwrap(),
        r#"{"task":"transcribe","vad_filter":true,"condition_on_previous_text":false,"language":"fr"}"#
    );
    assert_eq!(
        serde_json::to_string(&whisper_options(None)).unwrap(),
        r#"{"task":"transcribe","vad_filter":true,"condition_on_previous_text":false}"#
    );
    let g = serde_json::to_value(gemma_request("Salut")).unwrap();
    assert_eq!(g["messages"][0]["role"], "system");
    assert_eq!(
        g["messages"][0]["content"],
        girls_core::strings::SUMMARY_PROMPT
    );
    assert_eq!(
        g["messages"][1],
        serde_json::json!({"role": "user", "content": "Salut"})
    );
    assert_eq!(g["max_completion_tokens"], 80);
    assert_eq!(
        g["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    assert!(g.get("temperature").is_none());
}

#[test]
fn gemma_text_accepts_length_finish() {
    let ok: GemmaResponse = serde_json::from_str(
        r#"{"id":"x","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"Elle sera en retard.","refusal":null},"finish_reason":"length","logprobs":null}],"usage":{"prompt_tokens":120,"completion_tokens":80,"total_tokens":200}}"#,
    )
    .unwrap();
    assert_eq!(gemma_text(&ok).as_deref(), Some("Elle sera en retard."));
    let empty: GemmaResponse = serde_json::from_str(
        r#"{"choices":[{"message":{"content":"  "},"finish_reason":"stop"}]}"#,
    )
    .unwrap();
    assert_eq!(gemma_text(&empty), None);
    let null: GemmaResponse =
        serde_json::from_str(r#"{"choices":[{"message":{"content":null}}]}"#).unwrap();
    assert_eq!(gemma_text(&null), None);
    assert_eq!(gemma_text(&GemmaResponse::default()), None);
    assert_eq!(
        transcribed_log("voice-message.ogg", "workers-ai", 812, 11.9),
        "\u{1F399}\u{FE0F} Transcribed voice-message.ogg via workers-ai in 812 ms (11.9s audio)"
    );
    assert_eq!(
        QUOTA_LOG,
        "\u{1F9EF} Workers AI daily neurons exhausted; using OpenAI until 00:00 UTC"
    );
    assert_eq!(
        wai_fallback_log("voice-message.ogg", "transient"),
        "\u{1F501} Workers AI transcription failed for voice-message.ogg (transient); falling back to OpenAI"
    );
}
