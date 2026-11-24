//! Configuration parsing (design §1.4–1.6, §9.5): Python-compatible `MAX_AUDIO_BYTES` and `LOG_LEVEL`,
//! locale validation (B12), caps, provider settings and the credential-bearing URL override policy.
//!
//! The glue passes a variable lookup; secrets are read separately and never pass through here.

use crate::caps::CapConfig;
use crate::detect::parse_url;
use crate::text::py_strip;

pub const DEFAULT_MAX_AUDIO_BYTES: u64 = 26_214_400;
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";
pub const DEFAULT_SUMMARY_MODEL: &str = "gpt-6-luna";
pub const DEFAULT_WAI_TRANSCRIPTION_MODEL: &str = "@cf/openai/whisper-large-v3-turbo";
pub const DEFAULT_WAI_SUMMARY_MODEL: &str = "@cf/google/gemma-4-26b-a4b-it";
pub const DEFAULT_WHISPER_MAX_BYTES: u64 = 1_000_000;
pub const DEFAULT_WAI_SUMMARY_NEURON_CUTOFF: f64 = 8_000.0;
pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
pub const DEFAULT_DISCORD_API_BASE: &str = "https://discord.com/api/v10";
pub const DEFAULT_OPENAI_API_BASE: &str = "https://api.openai.com/v1";
/// Python `logging.INFO`.
pub const DEFAULT_LOG_LEVEL: u32 = 20;

/// A configuration problem, logged as ERROR `🛑 {message}` (the default value is used instead).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub var: &'static str,
    pub message: String,
}

impl ConfigIssue {
    fn new(var: &'static str, message: impl Into<String>) -> Self {
        Self {
            var,
            message: message.into(),
        }
    }

    /// The log line text.
    pub fn log_text(&self) -> String {
        format!("\u{1F6D1} {}", self.message)
    }
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.filter(|s| !s.is_empty())
}

/// Python `int(s)` for base 10: surrounding whitespace, an optional sign, ASCII digits with single
/// underscores between digits. (Python also accepts non-ASCII decimal digits; they are rejected here.)
pub fn python_int(s: &str) -> Option<i128> {
    let t = py_strip(s);
    let (negative, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    let mut after_separator = true; // rejects a leading underscore
    for c in digits.chars() {
        if c == '_' {
            if after_separator {
                return None;
            }
            after_separator = true;
            continue;
        }
        let d = c.to_digit(10)?;
        value = value.checked_mul(10)?.checked_add(i128::from(d))?;
        after_separator = false;
    }
    if after_separator {
        return None; // trailing underscore
    }
    Some(if negative { -value } else { value })
}

/// `MAX_AUDIO_BYTES`: unset or empty → 26,214,400; parsed like Python `int`; invalid or ≤ 0 → the
/// default plus an issue.
pub fn parse_max_audio_bytes(raw: Option<&str>) -> (u64, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw) else {
        return (DEFAULT_MAX_AUDIO_BYTES, None);
    };
    match python_int(s) {
        Some(v) if v > 0 => match u64::try_from(v) {
            Ok(v) => (v, None),
            Err(_) => (
                DEFAULT_MAX_AUDIO_BYTES,
                Some(ConfigIssue::new(
                    "MAX_AUDIO_BYTES",
                    "MAX_AUDIO_BYTES is too large; using 26214400.",
                )),
            ),
        },
        Some(_) => (
            DEFAULT_MAX_AUDIO_BYTES,
            Some(ConfigIssue::new(
                "MAX_AUDIO_BYTES",
                "MAX_AUDIO_BYTES must be a positive integer; using 26214400.",
            )),
        ),
        None => (
            DEFAULT_MAX_AUDIO_BYTES,
            Some(ConfigIssue::new(
                "MAX_AUDIO_BYTES",
                "MAX_AUDIO_BYTES must be an integer value; using 26214400.",
            )),
        ),
    }
}

/// `LOG_LEVEL` with `bot.py:209-212` semantics: upper-cased; a string of ASCII digits is the numeric
/// threshold; `DEBUG` 10, `INFO` 20, `WARNING`/`WARN` 30, `ERROR` 40, `CRITICAL`/`FATAL` 50,
/// `NOTSET` 0; anything else (and unset or empty) → INFO.
pub fn parse_log_level(raw: Option<&str>) -> u32 {
    let Some(s) = non_empty(raw) else {
        return DEFAULT_LOG_LEVEL;
    };
    let upper = s.to_uppercase();
    if !upper.is_empty() && upper.bytes().all(|b| b.is_ascii_digit()) {
        return upper
            .parse::<u64>()
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
            .unwrap_or(u32::MAX);
    }
    match upper.as_str() {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" | "WARN" => 30,
        "ERROR" => 40,
        "CRITICAL" | "FATAL" => 50,
        "NOTSET" => 0,
        _ => DEFAULT_LOG_LEVEL,
    }
}

/// `DEFAULT_VOICE_LOCALE` (B12): `^[A-Za-z]{2,3}$`, lower-cased; empty → no hint; anything else is
/// rejected (no hint) with an issue, instead of failing every transcription.
pub fn parse_locale(raw: Option<&str>) -> (Option<String>, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw) else {
        return (None, None);
    };
    let valid = (2..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic());
    if valid {
        (Some(s.to_ascii_lowercase()), None)
    } else {
        (
            None,
            Some(ConfigIssue::new(
                "DEFAULT_VOICE_LOCALE",
                "DEFAULT_VOICE_LOCALE must be a 2-3 letter ISO 639 code (e.g. fr); ignoring it.",
            )),
        )
    }
}

/// Boolean vars: `true` (trimmed, ASCII case-insensitive) is true, anything else false; unset or
/// empty → `default`.
pub fn parse_bool(raw: Option<&str>, default: bool) -> bool {
    match non_empty(raw) {
        None => default,
        Some(s) => s.trim().eq_ignore_ascii_case("true"),
    }
}

/// Unsigned integer vars (caps, byte limits); unset or empty → `default`, invalid → `default` + issue.
pub fn parse_u64(var: &'static str, raw: Option<&str>, default: u64) -> (u64, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw) else {
        return (default, None);
    };
    match python_int(s).and_then(|v| u64::try_from(v).ok()) {
        Some(v) => (v, None),
        None => (
            default,
            Some(ConfigIssue::new(
                var,
                format!("{var} must be a non-negative integer; using {default}."),
            )),
        ),
    }
}

fn parse_u32(var: &'static str, raw: Option<&str>, default: u32) -> (u32, Option<ConfigIssue>) {
    let (v, issue) = parse_u64(var, raw, u64::from(default));
    match u32::try_from(v) {
        Ok(v) => (v, issue),
        Err(_) => (
            default,
            Some(ConfigIssue::new(
                var,
                format!("{var} is too large; using {default}."),
            )),
        ),
    }
}

fn parse_f64(var: &'static str, raw: Option<&str>, default: f64) -> (f64, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw) else {
        return (default, None);
    };
    match py_strip(s).parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => (v, None),
        _ => (
            default,
            Some(ConfigIssue::new(
                var,
                format!("{var} must be a non-negative number; using {default}."),
            )),
        ),
    }
}

/// `TRANSCRIPTION_MODEL` / `SUMMARY_MODEL`: empty → default (parity `config.py:52-53`).
pub fn model_or_default(raw: Option<&str>, default: &str) -> String {
    match non_empty(raw).map(py_strip).filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None => default.to_owned(),
    }
}

/// How the audio reaches Whisper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhisperInput {
    /// Base64 string of the downloaded body (≤ `WHISPER_MAX_BYTES`).
    Base64,
    /// The CDN body stream as `{body, contentType}`.
    Stream,
}

/// How OpenAI uploads are built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadMode {
    /// CDN body piped into a `FixedLengthStream` multipart body.
    Stream,
    /// FormData + Blob from a downloaded buffer (contingency).
    Buffered,
}

/// True for `wss://` URLs on a `*.discord.gg` host (no userinfo, default port).
pub fn gateway_url_allowed(url: &str) -> bool {
    let Some(p) = parse_url(url) else {
        return false;
    };
    let host = p.host.to_ascii_lowercase();
    p.scheme.eq_ignore_ascii_case("wss")
        && p.userinfo.is_none()
        && p.port.is_none_or(|port| port.is_empty() || port == "443")
        && host.len() > ".discord.gg".len()
        && host.ends_with(".discord.gg")
}

/// `GATEWAY_URL` (and READY's `resume_gateway_url`): without dev overrides, anything that is not
/// `wss://*.discord.gg` is ignored with an issue and the default is used.
pub fn resolve_gateway_url(
    raw: Option<&str>,
    dev_overrides: bool,
) -> (String, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw).map(str::trim) else {
        return (DEFAULT_GATEWAY_URL.to_owned(), None);
    };
    let dev_ok = dev_overrides && (s.starts_with("ws://") || s.starts_with("wss://"));
    if dev_ok || gateway_url_allowed(s) {
        (s.to_owned(), None)
    } else {
        (
            DEFAULT_GATEWAY_URL.to_owned(),
            Some(ConfigIssue::new(
                "GATEWAY_URL",
                "GATEWAY_URL must be wss:// on a *.discord.gg host; using the default.",
            )),
        )
    }
}

/// `DISCORD_API_BASE` / `OPENAI_API_BASE`: without dev overrides they must equal their defaults (any
/// other value is ignored with an issue), so a config mistake never sends a credential elsewhere.
pub fn resolve_api_base(
    var: &'static str,
    raw: Option<&str>,
    default: &str,
    dev_overrides: bool,
) -> (String, Option<ConfigIssue>) {
    let Some(s) = non_empty(raw).map(str::trim) else {
        return (default.to_owned(), None);
    };
    let s = s.trim_end_matches('/');
    if s == default {
        return (default.to_owned(), None);
    }
    let http = s.starts_with("http://") || s.starts_with("https://");
    if dev_overrides && http {
        (s.to_owned(), None)
    } else {
        (
            default.to_owned(),
            Some(ConfigIssue::new(
                var,
                format!(
                    "{var} override ignored (DEV_ALLOW_OVERRIDES is not true); using the default."
                ),
            )),
        )
    }
}

/// `ALERT_WEBHOOK_URL` must be a Discord webhook URL; anything else is ignored.
pub fn alert_webhook_allowed(url: &str) -> bool {
    let u = url.trim();
    (u.starts_with("https://discord.com/api/webhooks/")
        || u.starts_with("https://discordapp.com/api/webhooks/"))
        && parse_url(u).is_some_and(|p| p.userinfo.is_none() && p.port.is_none())
}

/// True for a 64-character hex Ed25519 public key.
pub fn public_key_valid(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Application flags `GATEWAY_MESSAGE_CONTENT` (1 << 18) and `GATEWAY_MESSAGE_CONTENT_LIMITED` (1 << 19).
pub const APP_FLAG_MESSAGE_CONTENT: u64 = 1 << 18;
pub const APP_FLAG_MESSAGE_CONTENT_LIMITED: u64 = 1 << 19;

/// `GET /admin/discord/app`: is the MESSAGE_CONTENT intent enabled for the application?
pub fn message_content_intent(app_flags: u64) -> bool {
    app_flags & (APP_FLAG_MESSAGE_CONTENT | APP_FLAG_MESSAGE_CONTENT_LIMITED) != 0
}

/// Typed Worker configuration (vars only; secrets are read by the glue).
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub application_id: String,
    pub public_key: String,
    pub gateway_enabled: bool,
    pub log_level: u32,
    pub default_voice_locale: Option<String>,
    pub max_audio_bytes: u64,
    pub wai_enabled: bool,
    pub wai_transcription_model: String,
    pub wai_summary_model: String,
    pub whisper_audio_input: WhisperInput,
    pub whisper_max_bytes: u64,
    pub wai_summary_neuron_cutoff: f64,
    pub transcription_model: String,
    pub summary_model: String,
    pub openai_upload_mode: UploadMode,
    pub caps: CapConfig,
    pub dev_allow_overrides: bool,
    pub gateway_url: String,
    pub discord_api_base: String,
    pub openai_api_base: String,
}

impl Config {
    /// Reads every var through `get` (unset → `None`); returns the config and the issues to log.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> (Config, Vec<ConfigIssue>) {
        let mut issues = Vec::new();
        let mut note = |i: Option<ConfigIssue>| {
            if let Some(i) = i {
                issues.push(i);
            }
        };
        let var = |name: &str| get(name);

        let dev = parse_bool(var("DEV_ALLOW_OVERRIDES").as_deref(), false);
        let (max_audio_bytes, i) = parse_max_audio_bytes(var("MAX_AUDIO_BYTES").as_deref());
        note(i);
        let (locale, i) = parse_locale(var("DEFAULT_VOICE_LOCALE").as_deref());
        note(i);
        let (whisper_max_bytes, i) = parse_u64(
            "WHISPER_MAX_BYTES",
            var("WHISPER_MAX_BYTES").as_deref(),
            DEFAULT_WHISPER_MAX_BYTES,
        );
        note(i);
        let (cutoff, i) = parse_f64(
            "WAI_SUMMARY_NEURON_CUTOFF",
            var("WAI_SUMMARY_NEURON_CUTOFF").as_deref(),
            DEFAULT_WAI_SUMMARY_NEURON_CUTOFF,
        );
        note(i);
        let defaults = CapConfig::default();
        let (daily_jobs, i) = parse_u32(
            "DAILY_JOBS_CAP",
            var("DAILY_JOBS_CAP").as_deref(),
            defaults.daily_jobs,
        );
        note(i);
        let (author_daily_jobs, i) = parse_u32(
            "AUTHOR_DAILY_JOBS_CAP",
            var("AUTHOR_DAILY_JOBS_CAP").as_deref(),
            defaults.author_daily_jobs,
        );
        note(i);
        let (menu_daily, i) = parse_u32(
            "MENU_DAILY_CAP",
            var("MENU_DAILY_CAP").as_deref(),
            defaults.menu_daily,
        );
        note(i);
        let (health_daily, i) = parse_u32(
            "HEALTH_DAILY_CAP",
            var("HEALTH_DAILY_CAP").as_deref(),
            defaults.health_daily,
        );
        note(i);
        let (openai_minutes, i) = parse_u32(
            "OPENAI_DAILY_AUDIO_MINUTES_CAP",
            var("OPENAI_DAILY_AUDIO_MINUTES_CAP").as_deref(),
            defaults.openai_daily_audio_minutes,
        );
        note(i);
        let whisper_audio_input = match var("WHISPER_AUDIO_INPUT").as_deref().map(str::trim) {
            None | Some("") | Some("base64") => WhisperInput::Base64,
            Some("stream") => WhisperInput::Stream,
            Some(_) => {
                note(Some(ConfigIssue::new(
                    "WHISPER_AUDIO_INPUT",
                    "WHISPER_AUDIO_INPUT must be base64 or stream; using base64.",
                )));
                WhisperInput::Base64
            }
        };
        let openai_upload_mode = match var("OPENAI_UPLOAD_MODE").as_deref().map(str::trim) {
            None | Some("") | Some("stream") => UploadMode::Stream,
            Some("buffered") => UploadMode::Buffered,
            Some(_) => {
                note(Some(ConfigIssue::new(
                    "OPENAI_UPLOAD_MODE",
                    "OPENAI_UPLOAD_MODE must be stream or buffered; using stream.",
                )));
                UploadMode::Stream
            }
        };
        let (gateway_url, i) = resolve_gateway_url(var("GATEWAY_URL").as_deref(), dev);
        note(i);
        let (discord_api_base, i) = resolve_api_base(
            "DISCORD_API_BASE",
            var("DISCORD_API_BASE").as_deref(),
            DEFAULT_DISCORD_API_BASE,
            dev,
        );
        note(i);
        let (openai_api_base, i) = resolve_api_base(
            "OPENAI_API_BASE",
            var("OPENAI_API_BASE").as_deref(),
            DEFAULT_OPENAI_API_BASE,
            dev,
        );
        note(i);
        let application_id = var("DISCORD_APPLICATION_ID")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if application_id.is_empty() || !application_id.bytes().all(|b| b.is_ascii_digit()) {
            note(Some(ConfigIssue::new(
                "DISCORD_APPLICATION_ID",
                "DISCORD_APPLICATION_ID must be the numeric application ID.",
            )));
        }
        let public_key = var("DISCORD_PUBLIC_KEY")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !public_key_valid(&public_key) {
            note(Some(ConfigIssue::new(
                "DISCORD_PUBLIC_KEY",
                "DISCORD_PUBLIC_KEY must be the 64-character hex public key.",
            )));
        }

        let config = Config {
            application_id,
            public_key,
            gateway_enabled: parse_bool(var("GATEWAY_ENABLED").as_deref(), true),
            log_level: parse_log_level(var("LOG_LEVEL").as_deref()),
            default_voice_locale: locale,
            max_audio_bytes,
            wai_enabled: parse_bool(var("WAI_ENABLED").as_deref(), true),
            wai_transcription_model: model_or_default(
                var("WAI_TRANSCRIPTION_MODEL").as_deref(),
                DEFAULT_WAI_TRANSCRIPTION_MODEL,
            ),
            wai_summary_model: model_or_default(
                var("WAI_SUMMARY_MODEL").as_deref(),
                DEFAULT_WAI_SUMMARY_MODEL,
            ),
            whisper_audio_input,
            whisper_max_bytes,
            wai_summary_neuron_cutoff: cutoff,
            transcription_model: model_or_default(
                var("TRANSCRIPTION_MODEL").as_deref(),
                DEFAULT_TRANSCRIPTION_MODEL,
            ),
            summary_model: model_or_default(var("SUMMARY_MODEL").as_deref(), DEFAULT_SUMMARY_MODEL),
            openai_upload_mode,
            caps: CapConfig {
                daily_jobs,
                author_daily_jobs,
                menu_daily,
                health_daily,
                openai_daily_audio_minutes: openai_minutes,
            },
            dev_allow_overrides: dev,
            gateway_url,
            discord_api_base,
            openai_api_base,
        };
        (config, issues)
    }
}
