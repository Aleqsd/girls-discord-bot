//! Pure Discord Gateway protocol state machine (design F1, §3.3–3.5): phases, heartbeats and zombie
//! detection, RESUME vs IDENTIFY, persisted exponential backoff, the identify token bucket, close-code
//! policy, `seq` persistence and the alarm schedule. No `worker` types: the DO feeds events with the
//! current time and a random number, and executes the returned actions.

use serde::Serialize;

use super::{
    ADMIN_CLOSE_CODE, BACKOFF_CAP_MS, CLIENT_NAME, CONNECT_TIMEOUT_MS, HELLO_TIMEOUT_MS,
    IDENTIFY_CAPACITY, IDENTIFY_REFILL_MS, IDENTIFY_SPACING_MS, INTENTS, RESUMABLE_CLOSE_CODE,
    SEQ_PERSIST_MS, SESSION_TIMEOUT_MS, WATCHDOG_MS,
};
use crate::config::gateway_url_allowed;
use crate::detect::url_host;
use crate::health::gateway_healthy;
use crate::LogLine;

/// Connection phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Admin stop (or never started).
    Disabled,
    /// No socket; connect at `reconnect_at`.
    Disconnected {
        reconnect_at: i64,
    },
    /// `WebSocket::connect` in flight (the deadline covers a lost result).
    Connecting {
        deadline: i64,
    },
    AwaitingHello {
        deadline: i64,
    },
    Identifying {
        deadline: i64,
    },
    Resuming {
        deadline: i64,
    },
    Ready,
    /// Fatal close: no reconnect until `/admin/gateway/start`.
    Fatal {
        code: u16,
    },
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Disabled => "disabled",
            Phase::Disconnected { .. } => "disconnected",
            Phase::Connecting { .. } => "connecting",
            Phase::AwaitingHello { .. } => "awaiting_hello",
            Phase::Identifying { .. } => "identifying",
            Phase::Resuming { .. } => "resuming",
            Phase::Ready => "ready",
            Phase::Fatal { .. } => "fatal",
        }
    }

    /// A socket exists (or is being opened).
    pub fn has_socket(self) -> bool {
        matches!(
            self,
            Phase::Connecting { .. }
                | Phase::AwaitingHello { .. }
                | Phase::Identifying { .. }
                | Phase::Resuming { .. }
                | Phase::Ready
        )
    }

    /// HELLO was received on the current socket.
    fn after_hello(self) -> bool {
        matches!(
            self,
            Phase::Identifying { .. } | Phase::Resuming { .. } | Phase::Ready
        )
    }

    fn deadline(self) -> Option<i64> {
        match self {
            Phase::Connecting { deadline }
            | Phase::AwaitingHello { deadline }
            | Phase::Identifying { deadline }
            | Phase::Resuming { deadline } => Some(deadline),
            _ => None,
        }
    }
}

/// Events fed to the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GwEvent {
    /// Alarm tick.
    Tick,
    /// The socket opened (events registered before `accept()`).
    Connected,
    /// The connect failed or timed out.
    ConnectFailed,
    Hello {
        interval_ms: u64,
    },
    /// Any dispatch other than READY / RESUMED: only `s` matters.
    Dispatch {
        s: Option<u64>,
    },
    Ready {
        s: Option<u64>,
        session_id: String,
        resume_url: String,
        user_id: String,
        user_name: String,
    },
    Resumed {
        s: Option<u64>,
    },
    HeartbeatAck,
    /// op 1.
    HeartbeatRequest,
    /// op 7.
    Reconnect,
    /// op 9.
    InvalidSession {
        resumable: bool,
    },
    /// The socket closed or errored (`code` is `None` for an error without a close frame).
    Closed {
        code: Option<u16>,
        reason: String,
    },
    /// `/admin/gateway/start`.
    Start,
    /// `/admin/gateway/stop`.
    Stop,
}

/// Actions for the DO glue, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GwAction {
    /// Open a socket to `url` (raced against 10 s), then feed `Connected` / `ConnectFailed`.
    Connect {
        url: String,
    },
    /// Send the IDENTIFY payload ([`identify_payload`]).
    SendIdentify,
    /// Send the RESUME payload ([`resume_payload`]).
    SendResume {
        session_id: String,
        seq: u64,
    },
    /// Send `{"op":1,"d":seq}`.
    SendHeartbeat {
        seq: Option<u64>,
    },
    /// Close the socket with `code`; later events of that socket must be ignored.
    Close {
        code: u16,
    },
    /// Persist `session_id`, `resume_gateway_url`, `seq`, `bot_user_*`, `last_ready_at`.
    PersistSession,
    /// Persist a cleared session (`session_id`, `resume_gateway_url`, `seq` NULL).
    ClearSession,
    /// Persist `seq`.
    PersistSeq,
    /// Persist `attempts_since_ready`.
    PersistAttempts,
    /// Persist `identify_tokens`, `identify_tokens_at`, `last_identify_at`.
    PersistIdentifyBucket,
    /// Persist `enabled` (and clear `fatal_close_code` on start).
    PersistEnabled,
    /// Persist `fatal_close_code`.
    SetFatal {
        code: u16,
    },
    Log(LogLine),
}

/// `backoff(n)`: 0 for `n ≤ 2`, else `min(1000 × 2^(n−1), 300,000)` ms, plus `rand01 × 1000` ms.
pub fn backoff_ms(attempts: u32, rand01: f64) -> i64 {
    let base = if attempts <= 2 {
        0
    } else {
        let exp = (attempts - 1).min(20);
        (1000i64 << exp).min(BACKOFF_CAP_MS)
    };
    base + jitter_ms(rand01, 1000.0)
}

fn jitter_ms(rand01: f64, span: f64) -> i64 {
    let r = if rand01.is_finite() {
        rand01.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (r * span) as i64
}

/// What a close code means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClosePolicy {
    /// 4004, 4010–4014: no reconnect until an admin start.
    Fatal,
    /// 4007, 4009: clear the session, IDENTIFY after backoff.
    NewSession,
    /// Anything else: RESUME after backoff if a session exists, else IDENTIFY.
    Resume,
}

pub fn close_policy(code: Option<u16>) -> ClosePolicy {
    match code {
        Some(4004 | 4010 | 4011 | 4012 | 4013 | 4014) => ClosePolicy::Fatal,
        Some(4007 | 4009) => ClosePolicy::NewSession,
        _ => ClosePolicy::Resume,
    }
}

/// Identify token bucket: capacity 10, +1 token per 10 min, ≥ 5.5 s between IDENTIFYs
/// (≤ 10 + 144 = 154 per 24 h, far below Discord's 1,000).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdentifyBucket {
    pub tokens: f64,
    /// Time of the last refill computation (ms).
    pub tokens_at: i64,
    pub last_identify_at: i64,
}

/// Float tolerance on the token count (refills are fractional).
const TOKEN_EPSILON: f64 = 1e-6;

impl Default for IdentifyBucket {
    fn default() -> Self {
        Self {
            tokens: IDENTIFY_CAPACITY,
            tokens_at: 0,
            last_identify_at: 0,
        }
    }
}

impl IdentifyBucket {
    pub fn refill(&mut self, now_ms: i64) {
        if now_ms > self.tokens_at {
            let gained = (now_ms - self.tokens_at) as f64 / IDENTIFY_REFILL_MS;
            self.tokens = (self.tokens + gained).min(IDENTIFY_CAPACITY);
            self.tokens_at = now_ms;
        }
        if !self.tokens.is_finite() || self.tokens < 0.0 {
            self.tokens = 0.0;
        }
    }

    /// A whole token is there (with a tolerance for float rounding of the refill).
    fn has_token(&self) -> bool {
        self.tokens >= 1.0 - TOKEN_EPSILON
    }

    /// A token is available and the spacing is respected (call `refill` first).
    pub fn available(&self, now_ms: i64) -> bool {
        self.has_token() && now_ms.saturating_sub(self.last_identify_at) >= IDENTIFY_SPACING_MS
    }

    /// Earliest time an IDENTIFY is allowed (call `refill` first).
    pub fn next_available_at(&self, now_ms: i64) -> i64 {
        let token_at = if self.has_token() {
            now_ms
        } else {
            now_ms + ((1.0 - self.tokens) * IDENTIFY_REFILL_MS).ceil() as i64
        };
        token_at.max(self.last_identify_at.saturating_add(IDENTIFY_SPACING_MS))
    }

    pub fn take(&mut self, now_ms: i64) {
        self.tokens = (self.tokens - 1.0).max(0.0);
        self.last_identify_at = now_ms;
    }
}

/// Gateway session stored for RESUME.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    /// Validated `resume_gateway_url` (`None` when READY's URL failed the host check).
    pub resume_url: Option<String>,
}

/// Persisted `gateway_state` (design §4.1). The default is a fresh row: disabled, no session, a full
/// identify bucket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Persisted {
    pub enabled: bool,
    pub fatal_close_code: Option<u16>,
    pub session_id: Option<String>,
    pub resume_gateway_url: Option<String>,
    pub seq: Option<u64>,
    pub bot_user_id: Option<String>,
    pub bot_user_name: Option<String>,
    pub last_ready_at: Option<i64>,
    pub attempts_since_ready: u32,
    pub bucket: IdentifyBucket,
}

/// Settings that do not change during an instance's life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineConfig {
    /// Effective `GATEWAY_URL` (already checked by the override policy).
    pub gateway_url: String,
    /// `GATEWAY_ENABLED` (global kill switch).
    pub kill_switch_on: bool,
    /// Single-gateway guard result.
    pub primary: bool,
    /// `DEV_ALLOW_OVERRIDES`: accept any `ws(s)://` resume URL.
    pub dev_overrides: bool,
}

/// Protocol counters for the hourly stats (taken and reset by the DO).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolStats {
    /// Connection attempts.
    pub reconnects: u64,
    pub resumes: u64,
    pub identifies: u64,
}

/// `/admin/status` view of the machine.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MachineStatus {
    pub phase: &'static str,
    pub enabled: bool,
    pub kill_switch_on: bool,
    pub primary: bool,
    pub fatal_close_code: Option<u16>,
    pub healthy: bool,
    pub attempts_since_ready: u32,
    pub identify_tokens: f64,
    pub heartbeat_interval_ms: Option<u64>,
    pub last_ack_age_ms: Option<i64>,
    pub has_session: bool,
    pub seq: Option<u64>,
    pub bot_user_id: Option<String>,
    pub bot_user_name: Option<String>,
    pub last_ready_at: Option<i64>,
    pub reconnect_at: Option<i64>,
}

/// The protocol state machine.
#[derive(Clone, Debug, PartialEq)]
pub struct Machine {
    cfg: MachineConfig,
    phase: Phase,
    enabled: bool,
    fatal: Option<u16>,
    session: Option<Session>,
    seq: Option<u64>,
    seq_persisted: Option<u64>,
    seq_persisted_at: i64,
    interval_ms: Option<u64>,
    next_heartbeat_at: Option<i64>,
    awaiting_ack: bool,
    last_ack_at: Option<i64>,
    attempts: u32,
    bucket: IdentifyBucket,
    bot_user_id: Option<String>,
    bot_user_name: Option<String>,
    last_ready_at: Option<i64>,
    /// `reconnect_at` of the last `⏳` log, so a waiting tick does not repeat it.
    waiting_logged_for: Option<i64>,
    pub stats: ProtocolStats,
}

impl Machine {
    /// Builds the machine from the persisted row (constructor of the DO): phase
    /// `Disconnected { reconnect_at: now }` when enabled, `Fatal` after a fatal close, else `Disabled`.
    pub fn new(cfg: MachineConfig, p: Persisted, now_ms: i64) -> Self {
        let session = p
            .session_id
            .filter(|s| !s.is_empty())
            .map(|session_id| Session {
                session_id,
                resume_url: p.resume_gateway_url.filter(|u| !u.is_empty()),
            });
        let phase = if let Some(code) = p.fatal_close_code {
            Phase::Fatal { code }
        } else if p.enabled {
            Phase::Disconnected {
                reconnect_at: now_ms,
            }
        } else {
            Phase::Disabled
        };
        Self {
            cfg,
            phase,
            enabled: p.enabled,
            fatal: p.fatal_close_code,
            session,
            seq: p.seq,
            seq_persisted: p.seq,
            seq_persisted_at: now_ms,
            interval_ms: None,
            next_heartbeat_at: None,
            awaiting_ack: false,
            last_ack_at: None,
            attempts: p.attempts_since_ready,
            bucket: p.bucket,
            bot_user_id: p.bot_user_id,
            bot_user_name: p.bot_user_name,
            last_ready_at: p.last_ready_at,
            waiting_logged_for: None,
            stats: ProtocolStats::default(),
        }
    }

    // ----- accessors used by the glue to persist and report -----

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn fatal_close_code(&self) -> Option<u16> {
        self.fatal
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub fn seq(&self) -> Option<u64> {
        self.seq
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn bucket(&self) -> IdentifyBucket {
        self.bucket
    }

    pub fn bot_user_id(&self) -> Option<&str> {
        self.bot_user_id.as_deref()
    }

    pub fn bot_user_name(&self) -> Option<&str> {
        self.bot_user_name.as_deref()
    }

    pub fn last_ready_at(&self) -> Option<i64> {
        self.last_ready_at
    }

    pub fn last_ack_at(&self) -> Option<i64> {
        self.last_ack_at
    }

    pub fn heartbeat_interval_ms(&self) -> Option<u64> {
        self.interval_ms
    }

    /// The single-gateway guard result (updated when the DO records its name).
    pub fn set_primary(&mut self, primary: bool) {
        self.cfg.primary = primary;
    }

    pub fn is_primary(&self) -> bool {
        self.cfg.primary
    }

    /// Enabled, kill switch on, primary and not fatal: the gateway should be connected.
    pub fn wants_connection(&self) -> bool {
        self.enabled && self.cfg.kill_switch_on && self.cfg.primary && self.fatal.is_none()
    }

    /// RESUME is possible: session ID, resume URL and `seq` exist.
    pub fn has_resumable_session(&self) -> bool {
        self.seq.is_some()
            && self
                .session
                .as_ref()
                .is_some_and(|s| !s.session_id.is_empty() && s.resume_url.is_some())
    }

    /// Healthy: enabled, phase `Ready`, last ACK younger than 2 × `heartbeat_interval`.
    pub fn is_healthy(&self, now_ms: i64) -> bool {
        gateway_healthy(
            self.enabled,
            self.phase == Phase::Ready,
            self.last_ack_at,
            self.interval_ms,
            now_ms,
        )
    }

    /// Enabled and without a socket: `ensure_progress()` and `/kick` arm the alarm.
    pub fn needs_connection(&self) -> bool {
        self.wants_connection() && matches!(self.phase, Phase::Disconnected { .. })
    }

    pub fn status(&self, now_ms: i64) -> MachineStatus {
        MachineStatus {
            phase: self.phase.name(),
            enabled: self.enabled,
            kill_switch_on: self.cfg.kill_switch_on,
            primary: self.cfg.primary,
            fatal_close_code: self.fatal,
            healthy: self.is_healthy(now_ms),
            attempts_since_ready: self.attempts,
            identify_tokens: self.bucket.tokens,
            heartbeat_interval_ms: self.interval_ms,
            last_ack_age_ms: self.last_ack_at.map(|t| now_ms.saturating_sub(t)),
            has_session: self.has_resumable_session(),
            seq: self.seq,
            bot_user_id: self.bot_user_id.clone(),
            bot_user_name: self.bot_user_name.clone(),
            last_ready_at: self.last_ready_at,
            reconnect_at: match self.phase {
                Phase::Disconnected { reconnect_at } => Some(reconnect_at),
                _ => None,
            },
        }
    }

    /// Next alarm time: the earliest of the heartbeat, the reconnect time, the current deadline,
    /// the outbox flush (`max(flush_retry_at, now)` when rows are pending) and `now + 60 s` (only
    /// while the gateway wants a connection). `None`: no alarm needed.
    pub fn next_alarm(&self, now_ms: i64, outbox_pending: u32, flush_retry_at: i64) -> Option<i64> {
        let mut next: Option<i64> = None;
        let mut consider = |t: i64| next = Some(next.map_or(t, |n| n.min(t)));
        if self.wants_connection() {
            match self.phase {
                Phase::Disconnected { reconnect_at } => consider(reconnect_at.max(now_ms)),
                p => {
                    if let Some(d) = p.deadline() {
                        consider(d.max(now_ms));
                    }
                }
            }
            if self.phase.after_hello() {
                if let Some(h) = self.next_heartbeat_at {
                    consider(h.max(now_ms));
                }
            }
            consider(now_ms + WATCHDOG_MS);
        } else if self.phase.has_socket() {
            // A socket that must go away (kill switch or guard): close it at the next tick.
            consider(now_ms);
        }
        if outbox_pending > 0 {
            consider(flush_retry_at.max(now_ms));
        }
        next
    }

    /// Feeds one event; returns the actions to execute in order.
    pub fn on(&mut self, ev: GwEvent, now_ms: i64, rand01: f64) -> Vec<GwAction> {
        let mut out = Vec::new();
        match ev {
            GwEvent::Tick => self.on_tick(now_ms, rand01, &mut out),
            GwEvent::Connected => self.on_connected(now_ms, &mut out),
            GwEvent::ConnectFailed => {
                if matches!(self.phase, Phase::Connecting { .. }) {
                    let delay = backoff_ms(self.attempts, rand01);
                    out.push(GwAction::Log(LogLine::warn(format!(
                        "\u{1F50C} Gateway connection failed (attempt {}); retrying in {}s",
                        self.attempts,
                        (delay + 999) / 1000
                    ))));
                    self.disconnect_at(now_ms + delay);
                }
            }
            GwEvent::Hello { interval_ms } => self.on_hello(interval_ms, now_ms, rand01, &mut out),
            GwEvent::Dispatch { s } => self.update_seq(s),
            GwEvent::Ready {
                s,
                session_id,
                resume_url,
                user_id,
                user_name,
            } => self.on_ready(
                s, session_id, resume_url, user_id, user_name, now_ms, &mut out,
            ),
            GwEvent::Resumed { s } => {
                if self.phase.has_socket() {
                    self.update_seq(s);
                    self.attempts = 0;
                    self.phase = Phase::Ready;
                    self.last_ack_at = Some(now_ms);
                    self.seq_persisted = self.seq;
                    self.seq_persisted_at = now_ms;
                    out.push(GwAction::PersistAttempts);
                    out.push(GwAction::PersistSeq);
                    out.push(GwAction::Log(LogLine::info(
                        "\u{1F501} Resumed gateway session",
                    )));
                }
            }
            GwEvent::HeartbeatAck => {
                if self.phase.has_socket() {
                    self.awaiting_ack = false;
                    self.last_ack_at = Some(now_ms);
                }
            }
            GwEvent::HeartbeatRequest => {
                if self.phase.after_hello() || matches!(self.phase, Phase::AwaitingHello { .. }) {
                    out.push(GwAction::SendHeartbeat { seq: self.seq });
                }
            }
            GwEvent::Reconnect => {
                if self.phase.has_socket() {
                    out.push(GwAction::Log(LogLine::info(
                        "\u{1F501} Gateway asked to reconnect (op 7)",
                    )));
                    self.close_and_backoff(now_ms, rand01, &mut out);
                }
            }
            GwEvent::InvalidSession { resumable } => {
                if self.phase.has_socket() {
                    if resumable {
                        out.push(GwAction::Log(LogLine::warn(
                            "\u{1F501} Invalid session (resumable); reconnecting",
                        )));
                        self.close_and_backoff(now_ms, rand01, &mut out);
                    } else {
                        out.push(GwAction::Log(LogLine::warn(
                            "\u{1F501} Invalid session; starting a new session",
                        )));
                        self.clear_session(&mut out);
                        out.push(GwAction::Close {
                            code: RESUMABLE_CLOSE_CODE,
                        });
                        let wait = (1000 + jitter_ms(rand01, 4000.0))
                            .max(backoff_ms(self.attempts, rand01));
                        self.disconnect_at(now_ms + wait);
                    }
                }
            }
            GwEvent::Closed { code, reason } => {
                self.on_closed(code, &reason, now_ms, rand01, &mut out)
            }
            GwEvent::Start => {
                self.enabled = true;
                self.fatal = None;
                out.push(GwAction::PersistEnabled);
                if !self.phase.has_socket() {
                    self.disconnect_at(now_ms);
                }
            }
            GwEvent::Stop => {
                self.enabled = false;
                if self.phase.has_socket() {
                    // 1000 invalidates the session at Discord (the bot shows offline).
                    out.push(GwAction::Close {
                        code: ADMIN_CLOSE_CODE,
                    });
                    self.clear_session(&mut out);
                }
                out.push(GwAction::PersistEnabled);
                self.phase = Phase::Disabled;
                self.reset_socket_state();
            }
        }
        out
    }

    fn update_seq(&mut self, s: Option<u64>) {
        if let Some(s) = s {
            self.seq = Some(s);
        }
    }

    fn reset_socket_state(&mut self) {
        self.awaiting_ack = false;
        self.next_heartbeat_at = None;
    }

    fn disconnect_at(&mut self, at: i64) {
        self.phase = Phase::Disconnected { reconnect_at: at };
        self.reset_socket_state();
    }

    fn close_and_backoff(&mut self, now_ms: i64, rand01: f64, out: &mut Vec<GwAction>) {
        out.push(GwAction::Close {
            code: RESUMABLE_CLOSE_CODE,
        });
        self.disconnect_at(now_ms + backoff_ms(self.attempts, rand01));
    }

    fn clear_session(&mut self, out: &mut Vec<GwAction>) {
        self.session = None;
        self.seq = None;
        self.seq_persisted = None;
        out.push(GwAction::ClearSession);
    }

    fn connect_url(&self) -> String {
        match (&self.session, self.has_resumable_session()) {
            (
                Some(Session {
                    resume_url: Some(url),
                    ..
                }),
                true,
            ) => normalize_resume_url(url),
            _ => self.cfg.gateway_url.clone(),
        }
    }

    fn on_tick(&mut self, now_ms: i64, rand01: f64, out: &mut Vec<GwAction>) {
        if !self.wants_connection() {
            if self.phase.has_socket() {
                out.push(GwAction::Log(LogLine::warn(
                    "\u{1F6D1} Gateway disabled by GATEWAY_ENABLED or the name guard; closing",
                )));
                out.push(GwAction::Close {
                    code: RESUMABLE_CLOSE_CODE,
                });
                self.disconnect_at(now_ms);
            }
            self.maybe_persist_seq(now_ms, out);
            return;
        }
        match self.phase {
            Phase::Disabled | Phase::Fatal { .. } | Phase::Ready => {}
            Phase::Disconnected { reconnect_at } => {
                if now_ms >= reconnect_at {
                    self.connect_tick(now_ms, out);
                }
            }
            Phase::Connecting { deadline } => {
                if now_ms >= deadline {
                    let delay = backoff_ms(self.attempts, rand01);
                    out.push(GwAction::Log(LogLine::warn(
                        "\u{1F50C} Gateway connection attempt timed out",
                    )));
                    self.disconnect_at(now_ms + delay);
                }
            }
            Phase::AwaitingHello { deadline }
            | Phase::Identifying { deadline }
            | Phase::Resuming { deadline } => {
                if now_ms >= deadline {
                    out.push(GwAction::Log(LogLine::warn(format!(
                        "\u{23F1}\u{FE0F} Gateway {} timed out; reconnecting",
                        self.phase.name()
                    ))));
                    self.close_and_backoff(now_ms, rand01, out);
                }
            }
        }
        if self.phase.after_hello() {
            self.heartbeat_tick(now_ms, rand01, out);
        }
        self.maybe_persist_seq(now_ms, out);
    }

    fn connect_tick(&mut self, now_ms: i64, out: &mut Vec<GwAction>) {
        let resumable = self.has_resumable_session();
        if !resumable {
            self.bucket.refill(now_ms);
            if !self.bucket.available(now_ms) {
                let at = self.bucket.next_available_at(now_ms);
                self.phase = Phase::Disconnected { reconnect_at: at };
                if self.waiting_logged_for != Some(at) {
                    self.waiting_logged_for = Some(at);
                    out.push(GwAction::Log(LogLine::warn(format!(
                        "\u{23F3} Identify budget empty; next identify in {}s",
                        (at - now_ms + 999) / 1000
                    ))));
                }
                return;
            }
        }
        self.attempts = self.attempts.saturating_add(1);
        self.stats.reconnects += 1;
        let url = self.connect_url();
        out.push(GwAction::PersistAttempts);
        out.push(GwAction::Log(LogLine::info(format!(
            "\u{1F50C} Gateway connecting to {} (attempt {})",
            url_host(&url).unwrap_or("?"),
            self.attempts
        ))));
        self.phase = Phase::Connecting {
            deadline: now_ms + CONNECT_TIMEOUT_MS + 5_000,
        };
        out.push(GwAction::Connect { url });
    }

    fn on_connected(&mut self, now_ms: i64, out: &mut Vec<GwAction>) {
        if matches!(self.phase, Phase::Connecting { .. }) {
            self.phase = Phase::AwaitingHello {
                deadline: now_ms + HELLO_TIMEOUT_MS,
            };
            self.reset_socket_state();
        } else {
            // Stopped (or superseded) while connecting: drop the new socket.
            let code = if self.enabled {
                RESUMABLE_CLOSE_CODE
            } else {
                ADMIN_CLOSE_CODE
            };
            out.push(GwAction::Close { code });
        }
    }

    fn on_hello(&mut self, interval_ms: u64, now_ms: i64, rand01: f64, out: &mut Vec<GwAction>) {
        if !matches!(self.phase, Phase::AwaitingHello { .. }) {
            return;
        }
        let interval_ms = interval_ms.max(1);
        self.interval_ms = Some(interval_ms);
        let interval = i64::try_from(interval_ms).unwrap_or(i64::MAX / 4);
        self.next_heartbeat_at =
            Some(now_ms + jitter_ms(rand01, interval as f64).min(interval - 1).max(0));
        self.awaiting_ack = false;
        if self.has_resumable_session() {
            if let (Some(session), Some(seq)) = (&self.session, self.seq) {
                out.push(GwAction::SendResume {
                    session_id: session.session_id.clone(),
                    seq,
                });
            }
            self.stats.resumes += 1;
            self.phase = Phase::Resuming {
                deadline: now_ms + SESSION_TIMEOUT_MS,
            };
            return;
        }
        self.bucket.refill(now_ms);
        if self.bucket.available(now_ms) {
            self.bucket.take(now_ms);
            self.stats.identifies += 1;
            out.push(GwAction::SendIdentify);
            out.push(GwAction::PersistIdentifyBucket);
            out.push(GwAction::Log(LogLine::info(format!(
                "\u{1F194} Identifying (tokens left {:.1})",
                self.bucket.tokens
            ))));
            self.phase = Phase::Identifying {
                deadline: now_ms + SESSION_TIMEOUT_MS,
            };
        } else {
            let at = self.bucket.next_available_at(now_ms);
            out.push(GwAction::Close {
                code: RESUMABLE_CLOSE_CODE,
            });
            out.push(GwAction::Log(LogLine::warn(format!(
                "\u{23F3} Identify budget empty; next identify in {}s",
                (at - now_ms + 999) / 1000
            ))));
            self.waiting_logged_for = Some(at);
            self.disconnect_at(at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_ready(
        &mut self,
        s: Option<u64>,
        session_id: String,
        resume_url: String,
        user_id: String,
        user_name: String,
        now_ms: i64,
        out: &mut Vec<GwAction>,
    ) {
        if !self.phase.has_socket() {
            return;
        }
        self.update_seq(s);
        let resume_ok = if self.cfg.dev_overrides {
            resume_url.starts_with("ws://") || resume_url.starts_with("wss://")
        } else {
            gateway_url_allowed(&resume_url)
        };
        if !resume_ok {
            out.push(GwAction::Log(LogLine::error(format!(
                "\u{1F6D1} resume_gateway_url host {} is not allowed; sessions will IDENTIFY instead of RESUME",
                url_host(&resume_url).unwrap_or("?")
            ))));
        }
        self.session = Some(Session {
            session_id,
            resume_url: resume_ok.then_some(resume_url),
        });
        self.bot_user_id = Some(user_id.clone());
        self.bot_user_name = Some(user_name.clone());
        self.last_ready_at = Some(now_ms);
        self.attempts = 0;
        self.phase = Phase::Ready;
        self.last_ack_at = Some(now_ms);
        self.waiting_logged_for = None;
        self.seq_persisted = self.seq;
        self.seq_persisted_at = now_ms;
        out.push(GwAction::PersistSession);
        out.push(GwAction::PersistAttempts);
        out.push(GwAction::Log(LogLine::info(format!(
            "\u{2705} Logged in as {user_name} (ID: {user_id})"
        ))));
    }

    fn heartbeat_tick(&mut self, now_ms: i64, rand01: f64, out: &mut Vec<GwAction>) {
        let (Some(next), Some(interval)) = (self.next_heartbeat_at, self.interval_ms) else {
            return;
        };
        if now_ms < next {
            return;
        }
        if self.awaiting_ack {
            out.push(GwAction::Log(LogLine::warn(
                "\u{1F493} Heartbeat ACK missing; zombie connection, reconnecting",
            )));
            self.close_and_backoff(now_ms, rand01, out);
            return;
        }
        out.push(GwAction::SendHeartbeat { seq: self.seq });
        self.awaiting_ack = true;
        let interval = i64::try_from(interval).unwrap_or(i64::MAX / 4);
        // A late alarm must not schedule the next heartbeat so close that its ACK cannot arrive.
        self.next_heartbeat_at = Some((next + interval).max(now_ms + interval / 2));
    }

    fn maybe_persist_seq(&mut self, now_ms: i64, out: &mut Vec<GwAction>) {
        if self.seq != self.seq_persisted
            && now_ms.saturating_sub(self.seq_persisted_at) >= SEQ_PERSIST_MS
        {
            self.seq_persisted = self.seq;
            self.seq_persisted_at = now_ms;
            out.push(GwAction::PersistSeq);
        }
    }

    fn on_closed(
        &mut self,
        code: Option<u16>,
        reason: &str,
        now_ms: i64,
        rand01: f64,
        out: &mut Vec<GwAction>,
    ) {
        if !self.phase.has_socket() {
            return;
        }
        let code_text = code.map_or_else(|| "none".to_owned(), |c| c.to_string());
        out.push(GwAction::Log(LogLine::warn(format!(
            "\u{1F512} Gateway closed {code_text} {reason}"
        ))));
        match close_policy(code) {
            ClosePolicy::Fatal => {
                let code = code.unwrap_or(0);
                self.fatal = Some(code);
                self.phase = Phase::Fatal { code };
                self.reset_socket_state();
                out.push(GwAction::SetFatal { code });
                out.push(GwAction::Log(LogLine::error(format!(
                    "\u{1F6D1} Fatal gateway close {code}; gateway disabled until /admin/gateway/start"
                ))));
            }
            ClosePolicy::NewSession => {
                self.clear_session(out);
                self.disconnect_at(now_ms + backoff_ms(self.attempts, rand01));
            }
            ClosePolicy::Resume => {
                self.disconnect_at(now_ms + backoff_ms(self.attempts, rand01));
            }
        }
    }
}

/// `resume_gateway_url` without a trailing slash or query, plus `/?v=10&encoding=json`.
pub fn normalize_resume_url(url: &str) -> String {
    let base = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    format!("{base}/?v=10&encoding=json")
}

#[derive(Serialize)]
struct Op<D> {
    op: u8,
    d: D,
}

#[derive(Serialize)]
struct IdentifyData<'a> {
    token: &'a str,
    intents: u64,
    properties: IdentifyProperties,
}

#[derive(Serialize)]
struct IdentifyProperties {
    os: &'static str,
    browser: &'static str,
    device: &'static str,
}

#[derive(Serialize)]
struct ResumeData<'a> {
    token: &'a str,
    session_id: &'a str,
    seq: u64,
}

/// IDENTIFY: intents 37376, no compression, no presence (online, no activity).
pub fn identify_payload(token: &str) -> String {
    serde_json::to_string(&Op {
        op: 2,
        d: IdentifyData {
            token,
            intents: INTENTS,
            properties: IdentifyProperties {
                os: "linux",
                browser: CLIENT_NAME,
                device: CLIENT_NAME,
            },
        },
    })
    .unwrap_or_default()
}

/// RESUME on `resume_gateway_url`.
pub fn resume_payload(token: &str, session_id: &str, seq: u64) -> String {
    serde_json::to_string(&Op {
        op: 6,
        d: ResumeData {
            token,
            session_id,
            seq,
        },
    })
    .unwrap_or_default()
}

/// HEARTBEAT with the last `s` (null before any dispatch).
pub fn heartbeat_payload(seq: Option<u64>) -> String {
    match seq {
        Some(s) => format!("{{\"op\":1,\"d\":{s}}}"),
        None => "{\"op\":1,\"d\":null}".to_owned(),
    }
}
