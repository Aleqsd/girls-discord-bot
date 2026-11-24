//! Abuse and cost caps (design §5.8), with the clock injected: daily caps, per-author counts, the
//! health cooldown, forbidden channels, the OpenAI audio-minutes cap and hourly log throttles.
//! A cap value of `0` disables that cap.

use std::collections::HashMap;

/// Milliseconds per UTC day.
pub const DAY_MS: i64 = 86_400_000;
/// One reply per channel per 30 s for `!health` / `!ping`.
pub const HEALTH_COOLDOWN_MS: i64 = 30_000;
/// A channel that refused typing (403/404) is skipped for one hour.
pub const FORBIDDEN_CHANNEL_MS: i64 = 3_600_000;
/// Throttled warnings are logged at most once per hour per key.
pub const LOG_GATE_MS: i64 = 3_600_000;

/// Cap configuration (defaults in design §5.8; `0` disables a cap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapConfig {
    pub daily_jobs: u32,
    pub author_daily_jobs: u32,
    pub menu_daily: u32,
    pub health_daily: u32,
    pub openai_daily_audio_minutes: u32,
}

impl Default for CapConfig {
    fn default() -> Self {
        Self {
            daily_jobs: 500,
            author_daily_jobs: 40,
            menu_daily: 100,
            health_daily: 100,
            openai_daily_audio_minutes: 60,
        }
    }
}

/// Which cap stopped an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapKind {
    DailyJobs,
    AuthorDailyJobs,
    MenuDaily,
    HealthDaily,
    HealthCooldown,
    OpenAiAudioMinutes,
}

impl CapKind {
    /// Name used in `🚦 {cap} reached; …` logs.
    pub fn name(self) -> &'static str {
        match self {
            CapKind::DailyJobs => "DAILY_JOBS_CAP",
            CapKind::AuthorDailyJobs => "AUTHOR_DAILY_JOBS_CAP",
            CapKind::MenuDaily => "MENU_DAILY_CAP",
            CapKind::HealthDaily => "HEALTH_DAILY_CAP",
            CapKind::HealthCooldown => "health cooldown",
            CapKind::OpenAiAudioMinutes => "OPENAI_DAILY_AUDIO_MINUTES_CAP",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// UTC calendar helpers (no chrono)
// ---------------------------------------------------------------------------------------------

/// Days since 1970-01-01 (UTC) of a millisecond timestamp.
pub fn day_index(now_ms: i64) -> i64 {
    now_ms.div_euclid(DAY_MS)
}

/// Proleptic Gregorian date of a day index (Howard Hinnant's `civil_from_days`).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// `YYYY-MM-DD` (UTC) of a millisecond timestamp: the `usage_daily.day` key.
pub fn utc_day(now_ms: i64) -> String {
    let (y, m, d) = civil_from_days(day_index(now_ms));
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` (UTC).
pub fn iso_utc(now_ms: i64) -> String {
    let (y, m, d) = civil_from_days(day_index(now_ms));
    let secs = now_ms.rem_euclid(DAY_MS) / 1000;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

// ---------------------------------------------------------------------------------------------
// Usage of the current UTC day (mirror of the `usage_daily` row)
// ---------------------------------------------------------------------------------------------

/// Today's `usage_daily` row, kept in DO memory and in sync with SQLite.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageToday {
    pub day: String,
    pub jobs: u32,
    pub menu_jobs: u32,
    pub health_replies: u32,
    pub wai_neurons_est: f64,
    pub openai_audio_seconds: f64,
    pub openai_summaries: u32,
    pub failures: u32,
}

impl UsageToday {
    pub fn new(now_ms: i64) -> Self {
        Self {
            day: utc_day(now_ms),
            ..Self::default()
        }
    }

    /// Starts a fresh day when `now_ms` is on another UTC day; returns true when it rolled over.
    pub fn roll(&mut self, now_ms: i64) -> bool {
        let today = utc_day(now_ms);
        if self.day == today {
            return false;
        }
        *self = Self {
            day: today,
            ..Self::default()
        };
        true
    }

    /// Adds the usage reported by `/complete`.
    pub fn add_usage(&mut self, usage: &crate::jobs::Usage) {
        self.wai_neurons_est += usage.wai_neurons_est;
        self.openai_audio_seconds += usage.openai_audio_seconds;
        self.openai_summaries = self.openai_summaries.saturating_add(usage.openai_summaries);
        self.failures = self.failures.saturating_add(usage.failures);
    }
}

// ---------------------------------------------------------------------------------------------
// Per-author counts (DO memory, approximate: reset with the DO)
// ---------------------------------------------------------------------------------------------

/// Automatic jobs per author for the current UTC day.
#[derive(Clone, Debug, Default)]
pub struct AuthorCounts {
    day: i64,
    counts: HashMap<String, u32>,
}

impl AuthorCounts {
    fn roll(&mut self, now_ms: i64) {
        let day = day_index(now_ms);
        if day != self.day {
            self.day = day;
            self.counts.clear();
        }
    }

    pub fn get(&mut self, author_id: &str, now_ms: i64) -> u32 {
        self.roll(now_ms);
        self.counts.get(author_id).copied().unwrap_or(0)
    }

    pub fn add(&mut self, author_id: &str, n: u32, now_ms: i64) {
        self.roll(now_ms);
        let entry = self.counts.entry(author_id.to_owned()).or_insert(0);
        *entry = entry.saturating_add(n);
    }
}

// ---------------------------------------------------------------------------------------------
// Expiring keys: health cooldown and forbidden channels
// ---------------------------------------------------------------------------------------------

/// Keys that expire at a stored time (pruned lazily, so memory stays bounded).
#[derive(Clone, Debug, Default)]
pub struct ExpiringSet {
    until: HashMap<String, i64>,
}

impl ExpiringSet {
    pub fn contains(&self, key: &str, now_ms: i64) -> bool {
        self.until.get(key).is_some_and(|&t| t > now_ms)
    }

    /// Marks `key` until `now + ttl`.
    pub fn insert(&mut self, key: &str, now_ms: i64, ttl_ms: i64) {
        if self.until.len() >= 256 {
            self.until.retain(|_, t| *t > now_ms);
        }
        self.until
            .insert(key.to_owned(), now_ms.saturating_add(ttl_ms));
    }

    pub fn len(&self) -> usize {
        self.until.len()
    }

    pub fn is_empty(&self) -> bool {
        self.until.is_empty()
    }
}

/// At most one log line per key per hour.
#[derive(Clone, Debug, Default)]
pub struct HourlyGate {
    last: HashMap<String, i64>,
}

impl HourlyGate {
    /// True (and records the time) when `key` was not logged within the last hour.
    pub fn allow(&mut self, key: &str, now_ms: i64) -> bool {
        match self.last.get(key) {
            Some(&t) if now_ms - t < LOG_GATE_MS => false,
            _ => {
                if self.last.len() >= 256 {
                    self.last.retain(|_, t| now_ms - *t < LOG_GATE_MS);
                }
                self.last.insert(key.to_owned(), now_ms);
                true
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------------------------

/// D2: may an automatic message with `n` voice attachments be claimed?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoDecision {
    Allowed,
    Capped(CapKind),
    /// The channel refused typing within the last hour.
    ForbiddenChannel,
}

/// D2 check: the daily cap (counted per voice attachment), the author cap and the forbidden-channel set.
pub fn check_auto(
    cfg: &CapConfig,
    jobs_today: u32,
    author_jobs_today: u32,
    n: u32,
    channel_forbidden: bool,
) -> AutoDecision {
    if channel_forbidden {
        return AutoDecision::ForbiddenChannel;
    }
    if cfg.daily_jobs != 0 && jobs_today.saturating_add(n) > cfg.daily_jobs {
        return AutoDecision::Capped(CapKind::DailyJobs);
    }
    if cfg.author_daily_jobs != 0 && author_jobs_today.saturating_add(n) > cfg.author_daily_jobs {
        return AutoDecision::Capped(CapKind::AuthorDailyJobs);
    }
    AutoDecision::Allowed
}

/// `MENU_DAILY_CAP` reached (a new Transcrire claim would exceed it).
pub fn menu_cap_reached(cfg: &CapConfig, menu_jobs_today: u32) -> bool {
    cfg.menu_daily != 0 && menu_jobs_today >= cfg.menu_daily
}

/// F3: may a health reply be sent in this channel now? The cooldown is checked first.
pub fn check_health(
    cfg: &CapConfig,
    health_today: u32,
    channel_cooling_down: bool,
) -> Result<(), CapKind> {
    if channel_cooling_down {
        return Err(CapKind::HealthCooldown);
    }
    if cfg.health_daily != 0 && health_today >= cfg.health_daily {
        return Err(CapKind::HealthDaily);
    }
    Ok(())
}

/// W9: is OpenAI available for `est_seconds` more audio today?
/// Unavailable when `seconds_today + isolate_seconds + est_seconds > cap × 60`.
pub fn openai_audio_available(
    cap_minutes: u32,
    seconds_today: f64,
    isolate_seconds: f64,
    est_seconds: f64,
) -> bool {
    if cap_minutes == 0 {
        return true;
    }
    seconds_today + isolate_seconds + est_seconds <= f64::from(cap_minutes) * 60.0
}

// ---------------------------------------------------------------------------------------------
// Isolate spend ledger (F2 W9 "isolate-local additions", W11 neuron cutoff)
// ---------------------------------------------------------------------------------------------

/// Ledger entries kept one by one before the old ones are merged.
pub const LEDGER_COMPACT_AT: usize = 256;
/// Entries added longer ago than this may be merged (no attachment run lasts that long).
pub const LEDGER_MERGE_AGE_MS: i64 = 3_600_000;

#[derive(Clone, Debug, PartialEq)]
struct SpendEntry {
    id: u64,
    /// [`crate::jobs::spend_key`] of the attachment run; empty for merged entries.
    key: String,
    added_at: i64,
    openai_seconds: f64,
    neurons: f64,
    /// When the DO counted this spend (a `/complete` that carried it succeeded), or the time a queue
    /// message carrying it becomes visible; `None` while the DO cannot know it.
    reported_at: Option<i64>,
}

/// The spend one consumer isolate caused today, so a cap check can add exactly what the DO's `ctx`
/// does not contain yet. Spend the DO already counted when it took a `ctx` is not added again.
#[derive(Clone, Debug, Default)]
pub struct SpendLedger {
    day: i64,
    next_id: u64,
    entries: Vec<SpendEntry>,
}

/// Today's spend as one job sees it: its `ctx` plus the isolate's entries the `ctx` cannot contain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpendToday {
    pub openai_seconds: f64,
    pub neurons: f64,
}

impl SpendLedger {
    fn roll(&mut self, now_ms: i64) {
        let day = day_index(now_ms);
        if day != self.day {
            self.day = day;
            self.entries.clear();
        }
    }

    /// Records spend of the run `key` (not yet known to the DO); returns its id for [`Self::set`].
    pub fn add(&mut self, key: &str, now_ms: i64, openai_seconds: f64, neurons: f64) -> u64 {
        self.roll(now_ms);
        if self.entries.len() >= LEDGER_COMPACT_AT {
            self.compact(now_ms);
        }
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push(SpendEntry {
            id: self.next_id,
            key: key.to_owned(),
            added_at: now_ms,
            openai_seconds,
            neurons,
            reported_at: None,
        });
        self.next_id
    }

    /// Settles a reservation: entry `id` now holds these amounts.
    pub fn set(&mut self, id: u64, openai_seconds: f64, neurons: f64) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.openai_seconds = openai_seconds;
            e.neurons = neurons;
        }
    }

    /// A `/complete` carrying the spend of `key` succeeded at `at`: the DO counts it from then on.
    pub fn confirm(&mut self, key: &str, at: i64) {
        for e in self.entries.iter_mut().filter(|e| e.key == key) {
            e.reported_at = Some(at);
        }
    }

    /// The spend of `key` left in a queue message (deferred `complete`, post continuation, classified
    /// retry) that becomes visible at `at`: the DO cannot count it earlier. Entries already reported
    /// keep their time; a later [`Self::confirm`] of the same run overrides this estimate.
    pub fn hand_off(&mut self, key: &str, at: i64) {
        for e in self
            .entries
            .iter_mut()
            .filter(|e| e.key == key && e.reported_at.is_none())
        {
            e.reported_at = Some(at);
        }
    }

    /// `(openai_seconds, neurons)` of today's entries that a `ctx` taken at `flushed_at` cannot
    /// include: not reported yet, or reported after it.
    pub fn unknown_to(&self, flushed_at: i64, now_ms: i64) -> (f64, f64) {
        if self.day != day_index(now_ms) {
            return (0.0, 0.0);
        }
        self.entries
            .iter()
            .filter(|e| e.reported_at.is_none_or(|r| r > flushed_at))
            .fold((0.0, 0.0), |(s, n), e| {
                (s + e.openai_seconds, n + e.neurons)
            })
    }

    /// Number of entries (merged ones count once).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Merges entries older than an hour into one reported entry (at the latest report time, so it is
    /// never under-counted) and one unreported entry.
    fn compact(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(LEDGER_MERGE_AGE_MS);
        let (old, mut kept): (Vec<SpendEntry>, Vec<SpendEntry>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|e| e.added_at < cutoff);
        let mut reported: Option<SpendEntry> = None;
        let mut unreported: Option<SpendEntry> = None;
        for e in old {
            let slot = if e.reported_at.is_some() {
                &mut reported
            } else {
                &mut unreported
            };
            match slot {
                Some(m) => {
                    m.openai_seconds += e.openai_seconds;
                    m.neurons += e.neurons;
                    m.added_at = m.added_at.min(e.added_at);
                    m.reported_at = m.reported_at.max(e.reported_at);
                }
                None => {
                    *slot = Some(SpendEntry {
                        key: String::new(),
                        ..e
                    })
                }
            }
        }
        let mut merged: Vec<SpendEntry> = reported.into_iter().chain(unreported).collect();
        merged.append(&mut kept);
        self.entries = merged;
    }
}

/// Today's spend for a job whose `ctx` is `ctx`: the DO's totals (same UTC day only) plus the
/// isolate's spend the DO had not counted when it took that `ctx`.
pub fn spend_today(ctx: &crate::jobs::Ctx, ledger: &SpendLedger, now_ms: i64) -> SpendToday {
    let (ctx_seconds, ctx_neurons) = ctx.today(now_ms);
    let (isolate_seconds, isolate_neurons) = ledger.unknown_to(ctx.flushed_at, now_ms);
    SpendToday {
        openai_seconds: ctx_seconds + isolate_seconds,
        neurons: ctx_neurons + isolate_neurons,
    }
}
