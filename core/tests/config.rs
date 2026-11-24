//! Configuration parsing (§9.6 row `config`).

use std::collections::HashMap;

use girls_core::config::*;

#[test]
fn max_audio_bytes_like_python_int() {
    assert_eq!(parse_max_audio_bytes(Some("26214400")), (26_214_400, None));
    assert_eq!(parse_max_audio_bytes(Some(" 1_000 ")), (1_000, None));
    assert_eq!(parse_max_audio_bytes(Some("+8388608")), (8_388_608, None));
    assert_eq!(parse_max_audio_bytes(Some("\t100000\n")), (100_000, None));
    assert_eq!(parse_max_audio_bytes(None), (26_214_400, None));
    assert_eq!(parse_max_audio_bytes(Some("")), (26_214_400, None));
    for bad in [
        "abc",
        "0",
        "-5",
        "1__000",
        "_1000",
        "1000_",
        "1e6",
        "12.5",
        " ",
        "99999999999999999999999",
    ] {
        let (v, issue) = parse_max_audio_bytes(Some(bad));
        assert_eq!(v, 26_214_400, "{bad:?}");
        let issue = issue.unwrap_or_else(|| panic!("no issue for {bad:?}"));
        assert_eq!(issue.var, "MAX_AUDIO_BYTES");
        assert!(
            issue.log_text().starts_with("\u{1F6D1} MAX_AUDIO_BYTES"),
            "{}",
            issue.log_text()
        );
    }
    assert_eq!(python_int("-0"), Some(0));
    assert_eq!(python_int("007"), Some(7));
    assert_eq!(python_int("1_2_3"), Some(123));
}

#[test]
fn log_level_like_bot_py() {
    let cases = [
        (None, 20),
        (Some(""), 20),
        (Some("15"), 15),
        (Some("0"), 0),
        (Some("DEBUG"), 10),
        (Some("debug"), 10),
        (Some("INFO"), 20),
        (Some("WARNING"), 30),
        (Some("WARN"), 30),
        (Some("warn"), 30),
        (Some("ERROR"), 40),
        (Some("CRITICAL"), 50),
        (Some("FATAL"), 50),
        (Some("NOTSET"), 0),
        (Some("junk"), 20),
        (Some(" 15"), 20),
        (Some("-5"), 20),
        (Some("1.5"), 20),
    ];
    for (raw, level) in cases {
        assert_eq!(parse_log_level(raw), level, "{raw:?}");
    }
    assert!(girls_core::Level::Debug.enabled(0));
    assert!(!girls_core::Level::Debug.enabled(15));
    assert!(girls_core::Level::Info.enabled(15));
    assert!(!girls_core::Level::Error.enabled(50));
}

#[test]
fn locale_validation() {
    assert_eq!(parse_locale(Some("fr")), (Some("fr".to_owned()), None));
    assert_eq!(parse_locale(Some("EN")), (Some("en".to_owned()), None));
    assert_eq!(parse_locale(Some("yue")), (Some("yue".to_owned()), None));
    assert_eq!(parse_locale(None), (None, None));
    assert_eq!(parse_locale(Some("")), (None, None));
    for bad in ["fr-FR", "f", "fran", "f1", " fr"] {
        let (v, issue) = parse_locale(Some(bad));
        assert_eq!(v, None, "{bad}");
        assert_eq!(issue.unwrap().var, "DEFAULT_VOICE_LOCALE");
    }
}

#[test]
fn override_policy() {
    // Production (no dev overrides): only the defaults.
    assert_eq!(
        resolve_api_base("DISCORD_API_BASE", None, DEFAULT_DISCORD_API_BASE, false),
        (DEFAULT_DISCORD_API_BASE.to_owned(), None)
    );
    assert_eq!(
        resolve_api_base(
            "DISCORD_API_BASE",
            Some("https://discord.com/api/v10/"),
            DEFAULT_DISCORD_API_BASE,
            false
        ),
        (DEFAULT_DISCORD_API_BASE.to_owned(), None)
    );
    let (v, issue) = resolve_api_base(
        "OPENAI_API_BASE",
        Some("https://evil.example/v1"),
        DEFAULT_OPENAI_API_BASE,
        false,
    );
    assert_eq!(v, DEFAULT_OPENAI_API_BASE);
    assert_eq!(issue.unwrap().var, "OPENAI_API_BASE");
    let (v, issue) = resolve_api_base(
        "DISCORD_API_BASE",
        Some("http://127.0.0.1:8723/api/v10"),
        DEFAULT_DISCORD_API_BASE,
        false,
    );
    assert_eq!(v, DEFAULT_DISCORD_API_BASE);
    assert!(issue.is_some());
    // Dev: local fakes allowed.
    assert_eq!(
        resolve_api_base(
            "DISCORD_API_BASE",
            Some("http://127.0.0.1:8723/api/v10"),
            DEFAULT_DISCORD_API_BASE,
            true
        ),
        ("http://127.0.0.1:8723/api/v10".to_owned(), None)
    );
    // Gateway URL: wss on *.discord.gg only, unless dev.
    assert!(gateway_url_allowed(
        "wss://gateway.discord.gg/?v=10&encoding=json"
    ));
    assert!(gateway_url_allowed("wss://gateway-us-east1-c.discord.gg"));
    assert!(!gateway_url_allowed("ws://gateway.discord.gg"));
    assert!(!gateway_url_allowed("wss://discord.gg"));
    assert!(!gateway_url_allowed(
        "wss://gateway.discord.gg.evil.example"
    ));
    assert!(!gateway_url_allowed("wss://u@gateway.discord.gg"));
    assert!(!gateway_url_allowed("wss://gateway.discord.gg:8443"));
    let (v, issue) = resolve_gateway_url(Some("ws://127.0.0.1:8722/?v=10&encoding=json"), false);
    assert_eq!(v, DEFAULT_GATEWAY_URL);
    assert_eq!(issue.unwrap().var, "GATEWAY_URL");
    assert_eq!(
        resolve_gateway_url(Some("ws://127.0.0.1:8722/?v=10&encoding=json"), true),
        ("ws://127.0.0.1:8722/?v=10&encoding=json".to_owned(), None)
    );
    assert_eq!(
        resolve_gateway_url(None, false),
        (DEFAULT_GATEWAY_URL.to_owned(), None)
    );
    // Alert webhook.
    assert!(alert_webhook_allowed(
        "https://discord.com/api/webhooks/123/abc"
    ));
    assert!(alert_webhook_allowed(
        "https://discordapp.com/api/webhooks/123/abc"
    ));
    assert!(!alert_webhook_allowed(
        "https://evil.example/api/webhooks/123/abc"
    ));
    assert!(!alert_webhook_allowed(
        "http://discord.com/api/webhooks/123/abc"
    ));
    assert!(!alert_webhook_allowed(
        "https://discord.com/api/v10/channels/1/messages"
    ));
}

#[test]
fn bools_models_and_numbers() {
    assert!(parse_bool(Some("true"), false));
    assert!(parse_bool(Some(" TRUE "), false));
    assert!(!parse_bool(Some("false"), true));
    assert!(!parse_bool(Some("1"), false));
    assert!(parse_bool(None, true));
    assert!(parse_bool(Some(""), true));
    assert_eq!(
        model_or_default(Some(""), DEFAULT_SUMMARY_MODEL),
        "gpt-6-luna"
    );
    assert_eq!(
        model_or_default(None, DEFAULT_TRANSCRIPTION_MODEL),
        "gpt-transcribe"
    );
    assert_eq!(
        model_or_default(Some("gpt-6.1-terra"), DEFAULT_SUMMARY_MODEL),
        "gpt-6.1-terra"
    );
    assert_eq!(parse_u64("DAILY_JOBS_CAP", Some("0"), 500), (0, None));
    assert_eq!(parse_u64("DAILY_JOBS_CAP", Some("-1"), 500).0, 500);
    assert!(public_key_valid(&"ab".repeat(32)));
    assert!(!public_key_valid("xyz"));
}

#[test]
fn config_from_production_vars() {
    let vars: HashMap<&str, &str> = HashMap::from([
        ("DISCORD_APPLICATION_ID", "1200000000000000001"),
        (
            "DISCORD_PUBLIC_KEY",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        ),
        ("GATEWAY_ENABLED", "true"),
        ("LOG_LEVEL", "INFO"),
        ("DEFAULT_VOICE_LOCALE", ""),
        ("MAX_AUDIO_BYTES", "26214400"),
        ("WAI_ENABLED", "true"),
        (
            "WAI_TRANSCRIPTION_MODEL",
            "@cf/openai/whisper-large-v3-turbo",
        ),
        ("WAI_SUMMARY_MODEL", "@cf/google/gemma-4-26b-a4b-it"),
        ("WHISPER_AUDIO_INPUT", "base64"),
        ("WHISPER_MAX_BYTES", "1000000"),
        ("WAI_SUMMARY_NEURON_CUTOFF", "8000"),
        ("TRANSCRIPTION_MODEL", "gpt-transcribe"),
        ("SUMMARY_MODEL", "gpt-6-luna"),
        ("OPENAI_UPLOAD_MODE", "stream"),
        ("DAILY_JOBS_CAP", "500"),
        ("AUTHOR_DAILY_JOBS_CAP", "40"),
        ("MENU_DAILY_CAP", "100"),
        ("HEALTH_DAILY_CAP", "100"),
        ("OPENAI_DAILY_AUDIO_MINUTES_CAP", "60"),
    ]);
    let (c, issues) = Config::from_lookup(|k| vars.get(k).map(|v| (*v).to_owned()));
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(c.max_audio_bytes, 26_214_400);
    assert_eq!(c.log_level, 20);
    assert_eq!(c.default_voice_locale, None);
    assert!(c.gateway_enabled && c.wai_enabled && !c.dev_allow_overrides);
    assert_eq!(c.whisper_audio_input, WhisperInput::Base64);
    assert_eq!(c.openai_upload_mode, UploadMode::Stream);
    assert_eq!(c.whisper_max_bytes, 1_000_000);
    assert_eq!(c.wai_summary_neuron_cutoff, 8_000.0);
    assert_eq!(c.caps, girls_core::caps::CapConfig::default());
    assert_eq!(c.gateway_url, DEFAULT_GATEWAY_URL);
    assert_eq!(c.discord_api_base, DEFAULT_DISCORD_API_BASE);
    assert_eq!(c.openai_api_base, DEFAULT_OPENAI_API_BASE);

    // Empty lookup: defaults plus issues for the two required public values.
    let (c, issues) = Config::from_lookup(|_| None);
    assert_eq!(c.transcription_model, "gpt-transcribe");
    assert_eq!(c.summary_model, "gpt-6-luna");
    let vars: Vec<&str> = issues.iter().map(|i| i.var).collect();
    assert_eq!(vars, ["DISCORD_APPLICATION_ID", "DISCORD_PUBLIC_KEY"]);
}

#[test]
fn config_dev_overrides_and_bad_values() {
    let dev_key = "0f".repeat(32);
    let vars: HashMap<&str, &str> = HashMap::from([
        ("DEV_ALLOW_OVERRIDES", "true"),
        ("GATEWAY_URL", "ws://127.0.0.1:8722/?v=10&encoding=json"),
        ("DISCORD_API_BASE", "http://127.0.0.1:8723/api/v10"),
        ("OPENAI_API_BASE", "http://127.0.0.1:8723/v1"),
        ("WHISPER_AUDIO_INPUT", "carrier-pigeon"),
        ("DAILY_JOBS_CAP", "lots"),
        ("DEFAULT_VOICE_LOCALE", "fr-FR"),
        ("LOG_LEVEL", "0"),
        ("DISCORD_APPLICATION_ID", "000000000000000000"),
        ("DISCORD_PUBLIC_KEY", dev_key.as_str()),
    ]);
    let (c, issues) = Config::from_lookup(|k| vars.get(k).map(|v| (*v).to_owned()));
    assert!(c.dev_allow_overrides);
    assert_eq!(c.gateway_url, "ws://127.0.0.1:8722/?v=10&encoding=json");
    assert_eq!(c.discord_api_base, "http://127.0.0.1:8723/api/v10");
    assert_eq!(c.openai_api_base, "http://127.0.0.1:8723/v1");
    assert_eq!(c.whisper_audio_input, WhisperInput::Base64);
    assert_eq!(c.caps.daily_jobs, 500);
    assert_eq!(c.default_voice_locale, None);
    assert_eq!(c.log_level, 0);
    let mut vars: Vec<&str> = issues.iter().map(|i| i.var).collect();
    vars.sort_unstable();
    assert_eq!(
        vars,
        [
            "DAILY_JOBS_CAP",
            "DEFAULT_VOICE_LOCALE",
            "WHISPER_AUDIO_INPUT"
        ]
    );
}

#[test]
fn message_content_intent_flags() {
    assert!(message_content_intent(1 << 18));
    assert!(message_content_intent(1 << 19));
    assert!(message_content_intent(8_953_856)); // READY fixture's application flags
    assert!(!message_content_intent((1 << 12) | (1 << 15) | (1 << 23)));
    assert!(!message_content_intent(0));
}
