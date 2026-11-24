//! Discord REST error classification and rate-limit pacing (PD §1.9, §3.6).

use serde::Deserialize;

use crate::outcome::PostResponse;

/// `X-RateLimit-*` headers of a response, as extracted by the glue.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RateLimitHeaders {
    pub remaining: Option<u32>,
    pub reset_after_s: Option<f64>,
    pub global: bool,
    pub scope: Option<String>,
    /// `Retry-After` header (seconds), used when a 429 body has no `retry_after`.
    pub retry_after_s: Option<f64>,
}

impl RateLimitHeaders {
    /// Builds the struct from a header lookup (case-insensitive names are the caller's job).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let num = |name: &str| get(name).and_then(|v| v.trim().parse::<f64>().ok());
        Self {
            remaining: get("x-ratelimit-remaining").and_then(|v| v.trim().parse::<u32>().ok()),
            reset_after_s: num("x-ratelimit-reset-after"),
            global: get("x-ratelimit-global")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true")),
            scope: get("x-ratelimit-scope"),
            retry_after_s: num("retry-after"),
        }
    }
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    code: Option<serde_json::Value>,
    #[serde(default)]
    retry_after: Option<f64>,
}

/// Parsed error body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiscordError {
    pub status: u16,
    pub code: Option<u64>,
    pub retry_after_s: Option<f64>,
    pub json: bool,
}

/// Reads `{"code": …, "retry_after": …}` from an error body; non-JSON bodies (e.g. Cloudflare's
/// `error code: 1015` page) give `json: false`.
pub fn parse_error_body(status: u16, body: &str) -> DiscordError {
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(b) => DiscordError {
            status,
            code: b.code.as_ref().and_then(|v| match v {
                serde_json::Value::Number(n) => n.as_u64(),
                serde_json::Value::String(s) => s.parse().ok(),
                _ => None,
            }),
            retry_after_s: b.retry_after,
            json: true,
        },
        Err(_) => DiscordError {
            status,
            code: None,
            retry_after_s: None,
            json: false,
        },
    }
}

/// Classification of a non-2xx Discord response.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiscordFailure {
    /// JSON 429 with `retry_after` (seconds).
    RateLimited { retry_after_s: f64 },
    /// 429 without a JSON body (shared-IP 1015): back off 60 s.
    RateLimitedNoJson,
    /// 401: the bot token is invalid.
    TokenRejected,
    /// 10062: unknown interaction (deferred response not processed yet, or expired).
    UnknownInteraction,
    /// 50027: invalid webhook token (the 15-minute interaction token expired).
    InvalidWebhookToken,
    /// Terminal for the message: 403 (50001, 50013), 400 160002, 404 10003, 400 50035, 10008, other 4xx.
    Terminal { status: u16, code: Option<u64> },
    /// 5xx: retry.
    Transient { status: u16 },
}

/// Delay used for a non-JSON 429.
pub const NON_JSON_429_BACKOFF_S: f64 = 60.0;

/// Classifies a Discord error response.
pub fn classify_discord(status: u16, body: &str, headers: &RateLimitHeaders) -> DiscordFailure {
    let err = parse_error_body(status, body);
    if status == 429 {
        if !err.json {
            return DiscordFailure::RateLimitedNoJson;
        }
        let retry_after_s = err
            .retry_after_s
            .or(headers.retry_after_s)
            .or(headers.reset_after_s)
            .unwrap_or(1.0);
        return DiscordFailure::RateLimited { retry_after_s };
    }
    if status == 401 {
        return DiscordFailure::TokenRejected;
    }
    match err.code {
        Some(10062) => return DiscordFailure::UnknownInteraction,
        Some(50027) => return DiscordFailure::InvalidWebhookToken,
        _ => {}
    }
    if (500..600).contains(&status) {
        return DiscordFailure::Transient { status };
    }
    DiscordFailure::Terminal {
        status,
        code: err.code,
    }
}

/// The glue's [`PostResponse`] for a Discord answer.
pub fn post_response(status: u16, body: &str, headers: &RateLimitHeaders) -> PostResponse {
    let err = parse_error_body(status, body);
    PostResponse {
        status: Some(status),
        code: err.code,
        retry_after_s: if status == 429 {
            err.retry_after_s.or(headers.retry_after_s)
        } else {
            None
        },
        json: err.json,
    }
}

/// Pacing after any response: when `X-RateLimit-Remaining` is 0, wait `X-RateLimit-Reset-After`
/// before the next request to the same route.
pub fn pacing_delay_ms(headers: &RateLimitHeaders) -> Option<u64> {
    match (headers.remaining, headers.reset_after_s) {
        (Some(0), Some(s)) if s.is_finite() && s > 0.0 => Some((s * 1000.0).ceil() as u64),
        _ => None,
    }
}

/// True for the codes that make a typing / reply target unusable for this channel.
pub fn is_forbidden_channel(status: u16, code: Option<u64>) -> bool {
    matches!((status, code), (403, _) | (404, Some(10003)))
}
