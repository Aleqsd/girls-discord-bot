//! Health surfaces: the static `/healthz` answer (aiohttp parity, spec §12.3), admin bearer
//! authentication, the gateway health predicate (§3.6) and the cron alert decision (F8).

use serde::{Deserialize, Serialize};

use crate::caps::iso_utc;

/// Outcome of the `/admin/*` bearer check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminAuth {
    /// `ADMIN_TOKEN` unset or empty: every admin route answers 404.
    Disabled,
    /// Missing or wrong bearer token: 401.
    Unauthorized,
    Authorized,
}

/// Compares two byte strings in time independent of where they differ (the length is not secret).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Authorization: Bearer <ADMIN_TOKEN>`, compared in constant time.
pub fn admin_auth(authorization: Option<&str>, admin_token: Option<&str>) -> AdminAuth {
    let Some(secret) = admin_token.filter(|s| !s.is_empty()) else {
        return AdminAuth::Disabled;
    };
    match authorization.and_then(|h| h.strip_prefix("Bearer ")) {
        Some(given) if constant_time_eq(given.as_bytes(), secret.as_bytes()) => {
            AdminAuth::Authorized
        }
        _ => AdminAuth::Unauthorized,
    }
}

/// A fixed HTTP answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticResponse {
    pub status: u16,
    pub content_type: &'static str,
    /// Empty for HEAD.
    pub body: &'static str,
    pub allow: Option<&'static str>,
}

/// `{"status": "ok"}` (16 bytes, space after the colon: `json.dumps` default).
pub const HEALTHZ_BODY: &str = "{\"status\": \"ok\"}";
pub const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";
pub const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
pub const NOT_FOUND_BODY: &str = "404: Not Found";
pub const METHOD_NOT_ALLOWED_BODY: &str = "405: Method Not Allowed";

/// 404 answer for unknown paths.
pub fn not_found() -> StaticResponse {
    StaticResponse {
        status: 404,
        content_type: TEXT_CONTENT_TYPE,
        body: NOT_FOUND_BODY,
        allow: None,
    }
}

/// 405 answer with an `Allow` header.
pub fn method_not_allowed(allow: &'static str) -> StaticResponse {
    StaticResponse {
        status: 405,
        content_type: TEXT_CONTENT_TYPE,
        body: METHOD_NOT_ALLOWED_BODY,
        allow: Some(allow),
    }
}

/// Router fallback: `GET`/`HEAD /healthz` → 200 `{"status": "ok"}` (empty for HEAD); another method
/// on `/healthz` → 405 with `Allow: GET,HEAD`; any other path (`/health`, `/healthz/`, …) → 404.
pub fn healthz_response(method: &str, path: &str) -> StaticResponse {
    if path != "/healthz" {
        return not_found();
    }
    match method {
        "GET" => StaticResponse {
            status: 200,
            content_type: JSON_CONTENT_TYPE,
            body: HEALTHZ_BODY,
            allow: None,
        },
        "HEAD" => StaticResponse {
            status: 200,
            content_type: JSON_CONTENT_TYPE,
            body: "",
            allow: None,
        },
        _ => method_not_allowed("GET,HEAD"),
    }
}

/// Healthy: enabled, phase `Ready`, last heartbeat ACK younger than 2 × `heartbeat_interval`.
pub fn gateway_healthy(
    enabled: bool,
    phase_ready: bool,
    last_ack_at: Option<i64>,
    heartbeat_interval_ms: Option<u64>,
    now_ms: i64,
) -> bool {
    let (Some(ack), Some(interval)) = (last_ack_at, heartbeat_interval_ms) else {
        return false;
    };
    let max_age = i64::try_from(interval)
        .unwrap_or(i64::MAX / 4)
        .saturating_mul(2);
    enabled && phase_ready && now_ms.saturating_sub(ack) < max_age
}

/// DO `GET /health` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthAnswer {
    pub healthy: bool,
}

/// What `/healthcheck` reports (F4): S2 only while the gateway is healthy **and** live. In shadow
/// mode nothing is posted, so it answers N7, as the rollback "mode shadow" promises (§11.6 level 2).
/// `/admin/status` and the cron's `/kick` keep the plain gateway predicate, so a shadow canary is
/// still watched and alerted on.
pub fn healthcheck_healthy(gateway_healthy: bool, live: bool) -> bool {
    gateway_healthy && live
}

// ---------------------------------------------------------------------------------------------
// Cron watchdog and alerting (F8)
// ---------------------------------------------------------------------------------------------

/// No alert again within this window.
pub const ALERT_BACKOFF_MS: i64 = 6 * 3_600_000;
/// Unhealthy at this many consecutive kicks → alert.
pub const UNHEALTHY_KICKS_FOR_ALERT: u32 = 2;

/// Alert bookkeeping kept by the DO (`meta.last_alert_at` is persisted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlertState {
    pub unhealthy_kicks: u32,
    /// Time of the first unhealthy kick of the current streak.
    pub unhealthy_since: Option<i64>,
    pub last_alert_at: Option<i64>,
}

/// Inputs of one `/kick`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KickInput {
    pub enabled: bool,
    pub healthy: bool,
    pub fatal_close_code: Option<u16>,
    /// Phase name, for the alert reason.
    pub phase: String,
    /// Time of the fatal close, or of the last known-good state, when known.
    pub since_hint: Option<i64>,
    pub now_ms: i64,
}

/// Outcome of one `/kick`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KickDecision {
    pub alert: bool,
    pub reason: Option<String>,
    pub since_ms: Option<i64>,
    pub state: AlertState,
}

/// F8: alert when a fatal close is recorded, or when the gateway is enabled and unhealthy at two
/// consecutive kicks, and no alert was sent in the last 6 h. An admin stop never alerts.
pub fn decide_kick(prev: &AlertState, input: &KickInput) -> KickDecision {
    let mut state = *prev;
    let now = input.now_ms;
    let (problem, reason) = if !input.enabled {
        // Admin stop (or never started): never alerts.
        state.unhealthy_kicks = 0;
        state.unhealthy_since = None;
        (false, None)
    } else if let Some(code) = input.fatal_close_code {
        (true, Some(format!("fatal close {code}")))
    } else if !input.healthy {
        state.unhealthy_kicks = state.unhealthy_kicks.saturating_add(1);
        let reason = format!("phase {}", input.phase);
        (
            state.unhealthy_kicks >= UNHEALTHY_KICKS_FOR_ALERT,
            Some(reason),
        )
    } else {
        state.unhealthy_kicks = 0;
        state.unhealthy_since = None;
        (false, None)
    };
    if reason.is_some() && state.unhealthy_since.is_none() {
        state.unhealthy_since = Some(input.since_hint.unwrap_or(now));
    }
    let backoff_ok = state
        .last_alert_at
        .is_none_or(|t| now.saturating_sub(t) >= ALERT_BACKOFF_MS);
    let alert = problem && backoff_ok;
    if alert {
        state.last_alert_at = Some(now);
    }
    KickDecision {
        alert,
        reason: if problem { reason } else { None },
        since_ms: state.unhealthy_since,
        state,
    }
}

/// When the DO itself is unreachable, the Worker alerts only on the `:00` cron run (≤ 24 per day).
pub fn alert_when_do_unreachable(scheduled_ms: i64) -> bool {
    scheduled_ms.rem_euclid(3_600_000) < 60_000
}

/// `📣 Gateway alert sent ({reason})`.
pub fn alert_sent_log(reason: &str) -> String {
    format!("\u{1F4E3} Gateway alert sent ({reason})")
}

/// `since` text of the alert body.
pub fn alert_since(since_ms: i64) -> String {
    iso_utc(since_ms)
}

/// DO `POST /kick` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KickAnswer {
    pub healthy: bool,
    pub enabled: bool,
    pub phase: String,
    pub fatal_close_code: Option<u16>,
    pub alert: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub since: Option<i64>,
}
