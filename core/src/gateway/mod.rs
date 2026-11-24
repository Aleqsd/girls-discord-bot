//! Discord Gateway: constants, the two-stage pre-filter, payload models and the pure protocol state
//! machine driven by the Gateway Durable Object.

pub mod envelope;
pub mod machine;
pub mod model;
pub mod prefilter;

use crate::caps::{utc_day, DAY_MS};
use crate::jobs::Mode;

/// GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT.
pub const INTENTS: u64 = 37_376;
/// The only Gateway object that may connect.
pub const GATEWAY_OBJECT_NAME: &str = "main";
/// Location hint of the Gateway object (next to Discord's gateway).
pub const GATEWAY_LOCATION_HINT: &str = "enam";
/// Header every caller sends to the DO; its value is recorded in `meta.object_name`.
pub const GATEWAY_NAME_HEADER: &str = "X-Gateway-Name";
/// IDENTIFY `properties.browser` / `device`.
pub const CLIENT_NAME: &str = "girls-discord-bot";

/// WebSocket connect timeout.
pub const CONNECT_TIMEOUT_MS: i64 = 10_000;
/// HELLO must arrive within this time after the connection opens.
pub const HELLO_TIMEOUT_MS: i64 = 20_000;
/// READY must follow IDENTIFY, and RESUMED must follow RESUME, within this time.
pub const SESSION_TIMEOUT_MS: i64 = 30_000;
/// The alarm is never more than this far away while the gateway is enabled.
pub const WATCHDOG_MS: i64 = 60_000;
/// `seq` is persisted at a tick when it changed and this long passed since the last persist.
pub const SEQ_PERSIST_MS: i64 = 60_000;
/// Reconnect backoff cap.
pub const BACKOFF_CAP_MS: i64 = 300_000;
/// Identify token bucket: capacity, refill period of one token and minimum spacing.
pub const IDENTIFY_CAPACITY: f64 = 10.0;
pub const IDENTIFY_REFILL_MS: f64 = 600_000.0;
pub const IDENTIFY_SPACING_MS: i64 = 5_500;
/// Close code of every resumable close (only the admin stop sends 1000).
pub const RESUMABLE_CLOSE_CODE: u16 = 4000;
/// Close code of the admin stop (invalidates the session).
pub const ADMIN_CLOSE_CODE: u16 = 1000;

/// Hourly stats and daily maintenance.
pub const STATS_INTERVAL_MS: i64 = 3_600_000;
pub const PURGE_INTERVAL_MS: i64 = DAY_MS;
/// Claims are kept 30 days, `usage_daily` rows 60 days.
pub const CLAIM_RETENTION_MS: i64 = 30 * DAY_MS;
pub const USAGE_RETENTION_DAYS: i64 = 60;
/// The single-gateway guard logs at most once per hour.
pub const GUARD_LOG_INTERVAL_MS: i64 = 3_600_000;
/// `ensure_progress()`: arm the alarm now unless one is due within this time.
pub const ENSURE_PROGRESS_SLACK_MS: i64 = 1_000;

/// The single-gateway guard: connect only from the object named `main` (by its ID name, or by the
/// name recorded from `X-Gateway-Name` when the ID carries none).
pub fn is_primary(id_name: Option<&str>, recorded_name: Option<&str>) -> bool {
    match id_name {
        Some(n) => n == GATEWAY_OBJECT_NAME,
        None => recorded_name == Some(GATEWAY_OBJECT_NAME),
    }
}

/// `🛑 Gateway object name {id_name:?}/{recorded:?} is not "main"; not connecting`.
pub fn guard_log(id_name: Option<&str>, recorded_name: Option<&str>) -> String {
    format!(
        "\u{1F6D1} Gateway object name {id_name:?}/{recorded_name:?} is not \"{GATEWAY_OBJECT_NAME}\"; not connecting"
    )
}

/// Counters behind the hourly `📊 Gateway stats (1h)` line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HourlyStats {
    pub events: u64,
    pub voice: u64,
    pub health: u64,
    pub dupes: u64,
    pub capped: u64,
    pub unparsed: u64,
    pub reconnects: u64,
    pub resumes: u64,
    pub identifies: u64,
}

impl HourlyStats {
    /// `📊 Gateway stats (1h): events={n} voice={n} health={n} dupes={n} capped={n} unparsed={n} reconnects={n} resumes={n} identifies={n} mode={m}`.
    pub fn line(&self, mode: Mode) -> String {
        format!(
            "\u{1F4CA} Gateway stats (1h): events={} voice={} health={} dupes={} capped={} unparsed={} reconnects={} resumes={} identifies={} mode={}",
            self.events,
            self.voice,
            self.health,
            self.dupes,
            self.capped,
            self.unparsed,
            self.reconnects,
            self.resumes,
            self.identifies,
            mode.as_str()
        )
    }
}

/// True when the hourly stats line is due.
pub fn stats_due(last_stats_at: Option<i64>, now_ms: i64) -> bool {
    last_stats_at.is_none_or(|t| now_ms.saturating_sub(t) >= STATS_INTERVAL_MS)
}

/// True when the daily purge is due (`meta.last_purge_at` older than 24 h).
pub fn purge_due(last_purge_at: Option<i64>, now_ms: i64) -> bool {
    last_purge_at.is_none_or(|t| now_ms.saturating_sub(t) >= PURGE_INTERVAL_MS)
}

/// `DELETE FROM claims WHERE updated_at < ?` bound.
pub fn claim_purge_before(now_ms: i64) -> i64 {
    now_ms.saturating_sub(CLAIM_RETENTION_MS)
}

/// `DELETE FROM usage_daily WHERE day < ?` bound (`YYYY-MM-DD`, string order = date order).
pub fn usage_purge_before(now_ms: i64) -> String {
    utc_day(now_ms.saturating_sub(USAGE_RETENTION_DAYS * DAY_MS))
}

/// `🧹 Purged {n} old claims`.
pub fn purged_log(n: u64) -> String {
    format!("\u{1F9F9} Purged {n} old claims")
}

/// `🔔 Interaction received over the gateway: the interactions endpoint URL is not set` (WARN,
/// at most hourly, live mode only).
pub const INTERACTION_OVER_GATEWAY_LOG: &str =
    "\u{1F514} Interaction received over the gateway: the interactions endpoint URL is not set";
