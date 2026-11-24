//! The Gateway Durable Object (design F1, §3): the only long-lived object of the account and the only
//! Discord Gateway session. It owns the outbound WebSocket, drives heartbeats, reconnects and outbox
//! flushes from its **alarm**, pre-filters socket events cheaply, claims jobs atomically in SQLite and
//! serves the internal API (`/claim /progress /complete /health /kick /status /start /stop /mode`).
//!
//! Rules: never hold a `RefCell` borrow across an `.await`; SQL is synchronous and grouped in one turn
//! where atomicity matters; the DO never calls Discord REST, the CDN, Workers AI or OpenAI.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use futures_util::future::{AbortHandle, Abortable};
use futures_util::StreamExt;
use girls_core::caps::{
    check_auto, check_health, menu_cap_reached, utc_day, AuthorCounts, AutoDecision, ExpiringSet,
    HourlyGate, UsageToday, FORBIDDEN_CHANNEL_MS, HEALTH_COOLDOWN_MS,
};
use girls_core::claims::{
    apply_complete, decide_claim, decide_progress, menu_claim_row, ClaimRequest, ClaimResponse,
    CompleteRequest, CompleteResponse, MenuClaim, ProgressRequest, ProgressWrite,
};
use girls_core::config::Config;
use girls_core::gateway::envelope::{
    decode_frame, stage_a, top_level_string, Frame, StageA, HEAD_UNITS,
};
use girls_core::gateway::machine::{
    heartbeat_payload, identify_payload, resume_payload, GwAction, GwEvent, Machine, MachineConfig,
    MachineStatus, Phase,
};
use girls_core::gateway::model::{
    already_claimed_log, author_display, auto_voice_job, cap_reached_log, decide_message,
    health_job, no_voice_log, parse_message_create, parse_ready, queued_log, received_log,
    unparseable_log, MessageCreate, MessageDecision,
};
use girls_core::gateway::prefilter::prefilter_message_create;
use girls_core::gateway::{
    claim_purge_before, guard_log, is_primary, purge_due, purged_log, stats_due,
    usage_purge_before, HourlyStats, ADMIN_CLOSE_CODE, CONNECT_TIMEOUT_MS, GATEWAY_LOCATION_HINT,
    GATEWAY_NAME_HEADER, GATEWAY_OBJECT_NAME, INTERACTION_OVER_GATEWAY_LOG, RESUMABLE_CLOSE_CODE,
};
use girls_core::health::{
    decide_kick, healthcheck_healthy, AlertState, HealthAnswer, KickAnswer, KickInput,
};
use girls_core::jobs::{
    flush_backoff_ms, flush_should_stop, outbox_row_expired, plan_batches, wrap_work, Ctx, JobKind,
    Mode, OUTBOX_BATCH_MAX_MESSAGES, QUEUE_SEND_TIMEOUT_MS,
};
use girls_core::outcome::{outbox_dropped_log, shadow_noop_log};
use girls_core::Level;
use serde::Serialize;
use wasm_bindgen::{JsCast, JsValue};
use worker::{
    durable_object, DurableObject, Env, Headers, MessageBuilder, MessageEvent, Method,
    QueueContentType, Request, RequestInit, Response, Result, ScheduledTime, SqlStorage, State,
    Url, WebSocket, WebsocketEvent,
};

use crate::env;
use crate::gateway_sql::{self, LoadedState, OutboxRow, UsageDelta, UsageRow};
use crate::log;
use crate::panic_abort;
use crate::time::{self, now_ms, rand01};

/// The Durable Object class `Gateway` (fetch and alarm handlers only).
#[durable_object(alarm)]
pub struct Gateway {
    inner: Rc<Inner>,
}

impl DurableObject for Gateway {
    fn new(state: State, env: Env) -> Self {
        Self {
            inner: Rc::new(Inner::new(state, env)),
        }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        self.inner.clone().on_fetch(req).await
    }

    async fn alarm(&self) -> Result<Response> {
        self.inner.clone().on_alarm().await
    }
}

struct Inner {
    state: State,
    env: Env,
    sql: SqlStorage,
    cfg: Rc<Config>,
    id_name: Option<String>,
    recorded_name: RefCell<Option<String>>,
    machine: RefCell<Machine>,
    mode: Cell<Mode>,
    ws: RefCell<Option<WebSocket>>,
    /// Bumped for every new or closed socket: events of an older socket are ignored.
    generation: Cell<u64>,
    reader: RefCell<Option<AbortHandle>>,
    /// The alarm this instance set last (each `setAlarm` is one row written).
    scheduled_alarm_at: Cell<Option<i64>>,
    outbox_pending: Cell<u32>,
    flush_failures: Cell<u32>,
    flush_retry_at: Cell<i64>,
    today: RefCell<UsageToday>,
    author_jobs: RefCell<AuthorCounts>,
    health_cooldown: RefCell<ExpiringSet>,
    forbidden_channels: RefCell<ExpiringSet>,
    alert: Cell<AlertState>,
    stats: RefCell<HourlyStats>,
    log_gate: RefCell<HourlyGate>,
    last_stats_at: Cell<i64>,
    last_purge_at: Cell<Option<i64>>,
}

fn json_response(status: u16, body: String) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/json")?;
    Ok(Response::from_bytes(body.into_bytes())?
        .with_status(status)
        .with_headers(headers))
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
}

#[derive(Serialize)]
struct OutboxStatus {
    pending: u32,
    flush_failures: u32,
    flush_retry_at: i64,
}

#[derive(Serialize)]
struct NameStatus<'a> {
    id_name: Option<&'a str>,
    recorded: Option<String>,
    primary: bool,
}

#[derive(Serialize)]
struct StatusBody<'a> {
    healthy: bool,
    mode: &'static str,
    gateway: MachineStatus,
    outbox: OutboxStatus,
    usage: Vec<UsageRow>,
    object_name: NameStatus<'a>,
    alarm_at: Option<i64>,
    now: i64,
}

#[derive(serde::Deserialize)]
struct ModeBody {
    mode: String,
}

impl Inner {
    fn new(state: State, env: Env) -> Self {
        panic_abort::install(&state);
        let cfg = env::config(&env);
        let now = now_ms();
        let sql = state.storage().sql();
        match gateway_sql::ensure_schema(&sql) {
            Ok(true) => log::info("\u{1F5C4}\u{FE0F} Gateway storage initialised (schema 1)"),
            Ok(false) => {}
            Err(e) => log::error(format!("\u{1F6D1} Gateway schema setup failed: {e}")),
        }
        let loaded = gateway_sql::load_state(&sql).unwrap_or_else(|e| {
            log::error(format!("\u{1F6D1} Gateway state could not be loaded: {e}"));
            LoadedState::default()
        });
        let recorded = gateway_sql::meta_get(&sql, "object_name").ok().flatten();
        let id_name = state.id().name();
        let primary = is_primary(id_name.as_deref(), recorded.as_deref());
        let machine = Machine::new(
            MachineConfig {
                gateway_url: cfg.gateway_url.clone(),
                kill_switch_on: cfg.gateway_enabled,
                primary,
                dev_overrides: cfg.dev_allow_overrides,
            },
            loaded.persisted,
            now,
        );
        let outbox_pending = gateway_sql::outbox_count(&sql).unwrap_or(0);
        let today = gateway_sql::load_usage(&sql, &utc_day(now)).unwrap_or_else(|e| {
            log::error(format!("\u{1F6D1} Usage could not be loaded: {e}"));
            UsageToday::new(now)
        });
        let last_alert_at = gateway_sql::meta_get_i64(&sql, "last_alert_at");
        let last_stats_at = gateway_sql::meta_get_i64(&sql, "last_stats_at").unwrap_or(now);
        let last_purge_at = gateway_sql::meta_get_i64(&sql, "last_purge_at");
        Self {
            state,
            env,
            sql,
            cfg,
            id_name,
            recorded_name: RefCell::new(recorded),
            machine: RefCell::new(machine),
            mode: Cell::new(loaded.mode.unwrap_or(Mode::Shadow)),
            ws: RefCell::new(None),
            generation: Cell::new(0),
            reader: RefCell::new(None),
            scheduled_alarm_at: Cell::new(None),
            outbox_pending: Cell::new(outbox_pending),
            flush_failures: Cell::new(0),
            flush_retry_at: Cell::new(0),
            today: RefCell::new(today),
            author_jobs: RefCell::new(AuthorCounts::default()),
            health_cooldown: RefCell::new(ExpiringSet::default()),
            forbidden_channels: RefCell::new(ExpiringSet::default()),
            alert: Cell::new(AlertState {
                last_alert_at,
                ..AlertState::default()
            }),
            stats: RefCell::new(HourlyStats::default()),
            log_gate: RefCell::new(HourlyGate::default()),
            last_stats_at: Cell::new(last_stats_at),
            last_purge_at: Cell::new(last_purge_at),
        }
    }

    fn gate(&self, key: &str) -> bool {
        self.log_gate.borrow_mut().allow(key, now_ms())
    }

    fn feed(&self, ev: GwEvent) -> Vec<GwAction> {
        self.machine.borrow_mut().on(ev, now_ms(), rand01())
    }

    fn roll_day(&self, now: i64) {
        self.today.borrow_mut().roll(now);
    }

    fn add_usage(&self, delta: &UsageDelta) {
        let day = self.today.borrow().day.clone();
        if let Err(e) = gateway_sql::add_usage(&self.sql, &day, delta) {
            log::error(format!("\u{1F6D1} Usage write failed: {e}"));
        }
        let mut t = self.today.borrow_mut();
        t.jobs = t.jobs.saturating_add(delta.jobs);
        t.menu_jobs = t.menu_jobs.saturating_add(delta.menu_jobs);
        t.health_replies = t.health_replies.saturating_add(delta.health_replies);
        t.add_usage(&delta.usage);
    }

    // -----------------------------------------------------------------------------------------
    // Alarm scheduling
    // -----------------------------------------------------------------------------------------

    async fn set_alarm(&self, at: i64) -> Result<()> {
        let previous = self.scheduled_alarm_at.replace(Some(at));
        let date = js_sys::Date::new(&JsValue::from_f64(at as f64));
        let result = self
            .state
            .storage()
            .set_alarm(ScheduledTime::new(date))
            .await;
        if result.is_err() {
            self.scheduled_alarm_at.set(previous);
        }
        result
    }

    /// Re-arms the alarm when the machine needs it earlier than the alarm already set (or when no
    /// alarm is known). Called after socket events and fetch handlers (`ensure_progress`).
    async fn reschedule_if_earlier(&self) {
        let now = now_ms();
        let next = self.machine.borrow().next_alarm(
            now,
            self.outbox_pending.get(),
            self.flush_retry_at.get(),
        );
        let Some(next) = next else { return };
        let earlier = match self.scheduled_alarm_at.get() {
            None => true,
            Some(scheduled) => next.saturating_add(1_000) < scheduled,
        };
        if earlier {
            if let Err(e) = self.set_alarm(next).await {
                log::error(format!("\u{1F6D1} setAlarm failed: {e}"));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Protocol actions
    // -----------------------------------------------------------------------------------------

    /// Runs actions in order; `Connect` is awaited (only alarm ticks produce it).
    async fn run_actions(self: &Rc<Self>, actions: Vec<GwAction>) {
        let mut queue: VecDeque<GwAction> = actions.into();
        while let Some(action) = queue.pop_front() {
            let more = match action {
                GwAction::Connect { url } => self.connect(&url).await,
                other => self.exec(other),
            };
            queue.extend(more);
        }
    }

    /// Runs actions synchronously (socket events and fetch handlers never produce `Connect`).
    fn run_sync(&self, actions: Vec<GwAction>) {
        let mut queue: VecDeque<GwAction> = actions.into();
        while let Some(action) = queue.pop_front() {
            if let GwAction::Connect { .. } = action {
                log::error("\u{1F6D1} Unexpected gateway connect outside an alarm tick; ignored");
                continue;
            }
            queue.extend(self.exec(action));
        }
    }

    fn exec(&self, action: GwAction) -> Vec<GwAction> {
        let now = now_ms();
        let written: Result<()> = match action {
            GwAction::SendIdentify => return self.send_identify(),
            GwAction::SendResume { session_id, seq } => return self.send_resume(&session_id, seq),
            GwAction::SendHeartbeat { seq } => return self.send_frame(&heartbeat_payload(seq)),
            GwAction::Close { code } => {
                self.close_socket(code);
                Ok(())
            }
            GwAction::PersistSession => {
                gateway_sql::persist_session(&self.sql, &self.machine.borrow(), now)
            }
            GwAction::ClearSession => gateway_sql::clear_session(&self.sql, now),
            GwAction::PersistSeq => {
                let seq = self.machine.borrow().seq();
                gateway_sql::persist_seq(&self.sql, seq, now)
            }
            GwAction::PersistAttempts => {
                let attempts = self.machine.borrow().attempts();
                gateway_sql::persist_attempts(&self.sql, attempts, now)
            }
            GwAction::PersistIdentifyBucket => {
                let bucket = self.machine.borrow().bucket();
                gateway_sql::persist_bucket(&self.sql, &bucket, now)
            }
            GwAction::PersistEnabled => {
                let (enabled, fatal) = {
                    let m = self.machine.borrow();
                    (m.enabled(), m.fatal_close_code())
                };
                gateway_sql::persist_enabled(&self.sql, enabled, fatal, now)
            }
            GwAction::SetFatal { code } => gateway_sql::set_fatal(&self.sql, code, now),
            GwAction::Log(line) => {
                log::line(&line);
                Ok(())
            }
            GwAction::Connect { .. } => Ok(()),
        };
        if let Err(e) = written {
            log::error(format!("\u{1F6D1} Gateway state write failed: {e}"));
        }
        Vec::new()
    }

    fn send_frame(&self, text: &str) -> Vec<GwAction> {
        let ws = self.ws.borrow().clone();
        let Some(ws) = ws else { return Vec::new() };
        match ws.send_with_str(text) {
            Ok(()) => Vec::new(),
            Err(e) => self.socket_lost(&format!("send failed: {e}")),
        }
    }

    fn send_identify(&self) -> Vec<GwAction> {
        match env::secret(&self.env, "DISCORD_BOT_TOKEN") {
            Some(token) => self.send_frame(&identify_payload(&token)),
            None => {
                if self.gate("missing-token") {
                    log::error(
                        "\u{1F6D1} DISCORD_BOT_TOKEN is not set; the gateway cannot identify",
                    );
                }
                self.socket_lost("DISCORD_BOT_TOKEN is not set")
            }
        }
    }

    fn send_resume(&self, session_id: &str, seq: u64) -> Vec<GwAction> {
        match env::secret(&self.env, "DISCORD_BOT_TOKEN") {
            Some(token) => self.send_frame(&resume_payload(&token, session_id, seq)),
            None => {
                if self.gate("missing-token") {
                    log::error("\u{1F6D1} DISCORD_BOT_TOKEN is not set; the gateway cannot resume");
                }
                self.socket_lost("DISCORD_BOT_TOKEN is not set")
            }
        }
    }

    /// Closes the current socket (`Close` action); later events of that socket are ignored.
    fn close_socket(&self, code: u16) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(reader) = self.reader.borrow_mut().take() {
            reader.abort();
        }
        let ws = self.ws.borrow_mut().take();
        if let Some(ws) = ws {
            let reason = if code == ADMIN_CLOSE_CODE {
                "admin stop"
            } else {
                "reconnect"
            };
            let _ = ws.close(Some(code), Some(reason));
        }
    }

    /// The socket failed without a close frame (send error, missing token): drop it and let the
    /// machine back off.
    fn socket_lost(&self, reason: &str) -> Vec<GwAction> {
        self.close_socket(RESUMABLE_CLOSE_CODE);
        self.feed(GwEvent::Closed {
            code: None,
            reason: reason.to_owned(),
        })
    }

    async fn connect(self: &Rc<Self>, url: &str) -> Vec<GwAction> {
        let parsed = match Url::parse(url) {
            Ok(u) => u,
            Err(e) => {
                log::error(format!("\u{1F6D1} Invalid gateway URL: {e}"));
                return self.feed(GwEvent::ConnectFailed);
            }
        };
        let timeout = u64::try_from(CONNECT_TIMEOUT_MS).unwrap_or(10_000);
        match time::with_timeout(timeout, WebSocket::connect(parsed)).await {
            Some(Ok(ws)) => {
                let generation = self.generation.get().wrapping_add(1);
                self.generation.set(generation);
                let old = self.ws.borrow_mut().replace(ws.clone());
                if let Some(old) = old {
                    let _ = old.close(Some(RESUMABLE_CLOSE_CODE), Some("replaced"));
                }
                self.spawn_reader(generation, ws);
                self.feed(GwEvent::Connected)
            }
            Some(Err(e)) => {
                log::warn(format!("\u{1F50C} Gateway connection error: {e}"));
                self.feed(GwEvent::ConnectFailed)
            }
            None => self.feed(GwEvent::ConnectFailed),
        }
    }

    fn spawn_reader(self: &Rc<Self>, generation: u64, ws: WebSocket) {
        let (handle, registration) = AbortHandle::new_pair();
        let previous = self.reader.borrow_mut().replace(handle);
        if let Some(previous) = previous {
            previous.abort();
        }
        let inner = Rc::clone(self);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = Abortable::new(reader_loop(inner, generation, ws), registration).await;
        });
    }

    fn on_socket_closed(
        &self,
        generation: u64,
        code: Option<u16>,
        reason: String,
    ) -> Vec<GwAction> {
        if self.generation.get() != generation {
            return Vec::new();
        }
        self.generation.set(generation.wrapping_add(1));
        self.ws.borrow_mut().take();
        self.reader.borrow_mut().take();
        self.feed(GwEvent::Closed { code, reason })
    }

    // -----------------------------------------------------------------------------------------
    // Socket events: stage A (every event) and stage B (MESSAGE_CREATE)
    // -----------------------------------------------------------------------------------------

    fn on_message(&self, msg: &MessageEvent) -> Vec<GwAction> {
        let data = msg.as_ref().data();
        let Some(js) = data.dyn_ref::<js_sys::JsString>() else {
            if self.gate("binary-frame") {
                log::warn(
                    "\u{1F9E9} Binary gateway frame ignored (compression is never requested)",
                );
            }
            return Vec::new();
        };
        self.stats.borrow_mut().events += 1;
        let head = js.slice(0, HEAD_UNITS).as_string().unwrap_or_default();
        #[cfg(feature = "test-panic")]
        test_panic(&head);
        match stage_a(&head) {
            StageA::SeqOnly { s, interaction } => {
                if interaction && self.mode.get() == Mode::Live && self.gate("interaction") {
                    log::warn(INTERACTION_OVER_GATEWAY_LOG);
                }
                self.feed(GwEvent::Dispatch { s })
            }
            StageA::CopyFull => {
                let text = js.as_string().unwrap_or_default();
                self.on_frame(&text)
            }
        }
    }

    fn on_frame(&self, text: &str) -> Vec<GwAction> {
        let frame = match decode_frame(text) {
            Ok(f) => f,
            Err(e) => {
                if self.gate("bad-frame") {
                    log::error(format!("\u{1F9E9} Unreadable gateway frame ({e:?})"));
                }
                return Vec::new();
            }
        };
        match frame {
            Frame::Hello {
                heartbeat_interval_ms,
            } => self.feed(GwEvent::Hello {
                interval_ms: heartbeat_interval_ms,
            }),
            Frame::HeartbeatAck => self.feed(GwEvent::HeartbeatAck),
            Frame::HeartbeatRequest => self.feed(GwEvent::HeartbeatRequest),
            Frame::Reconnect => self.feed(GwEvent::Reconnect),
            Frame::InvalidSession { resumable } => self.feed(GwEvent::InvalidSession { resumable }),
            Frame::Other { .. } => Vec::new(),
            Frame::Dispatch { t, s, d } => match t {
                "READY" => match parse_ready(d) {
                    Ok(ready) => self.feed(GwEvent::Ready {
                        s,
                        session_id: ready.session_id.into_owned(),
                        resume_url: ready.resume_gateway_url.into_owned(),
                        user_name: author_display(
                            &ready.user.username,
                            ready.user.discriminator.as_deref(),
                        ),
                        user_id: ready.user.id.into_owned(),
                    }),
                    Err(e) => {
                        log::error(format!("\u{1F9E9} Unparseable READY: {e}"));
                        self.feed(GwEvent::Dispatch { s })
                    }
                },
                "RESUMED" => self.feed(GwEvent::Resumed { s }),
                "MESSAGE_CREATE" => {
                    let actions = self.feed(GwEvent::Dispatch { s });
                    self.on_message_create(d);
                    actions
                }
                _ => self.feed(GwEvent::Dispatch { s }),
            },
        }
    }

    fn on_message_create(&self, d: &str) {
        let debug = log::enabled(Level::Debug);
        if !debug && !prefilter_message_create(d) {
            return;
        }
        let msg = match parse_message_create(d) {
            Ok(m) => m,
            Err(_) => {
                self.stats.borrow_mut().unparsed += 1;
                log::error(unparseable_log(top_level_string(d, "id")));
                return;
            }
        };
        if debug {
            log::debug(received_log(&msg));
        }
        let bot_id = self
            .machine
            .borrow()
            .bot_user_id()
            .map(str::to_owned)
            .or_else(|| Some(self.cfg.application_id.clone()).filter(|id| !id.is_empty()));
        match decide_message(&msg, bot_id.as_deref()) {
            MessageDecision::IgnoreSelf => {}
            MessageDecision::Health => self.on_health(&msg),
            MessageDecision::NoVoice => log::debug(no_voice_log(&msg.id)),
            MessageDecision::Voice { indices } => self.on_voice(&msg, &indices),
        }
    }

    /// D2 + D3: caps, then the claim, the outbox row and the usage in one synchronous turn.
    fn on_voice(&self, msg: &MessageCreate<'_>, indices: &[usize]) {
        let now = now_ms();
        self.roll_day(now);
        let n = u32::try_from(indices.len()).unwrap_or(u32::MAX);
        let forbidden = self
            .forbidden_channels
            .borrow()
            .contains(&msg.channel_id, now);
        let author_today = self.author_jobs.borrow_mut().get(&msg.author.id, now);
        let jobs_today = self.today.borrow().jobs;
        match check_auto(&self.cfg.caps, jobs_today, author_today, n, forbidden) {
            AutoDecision::Allowed => {}
            AutoDecision::ForbiddenChannel => {
                log::debug(format!(
                    "\u{1F9F1} Channel {} refused replies within the last hour; message {} not claimed",
                    msg.channel_id, msg.id
                ));
                return;
            }
            AutoDecision::Capped(kind) => {
                self.stats.borrow_mut().capped += 1;
                if self.gate(kind.name()) {
                    log::warn(cap_reached_log(kind.name()));
                }
                return;
            }
        }
        let job = auto_voice_job(msg, indices, self.mode.get(), now);
        match gateway_sql::insert_auto_claim(&self.sql, &job.message_id, JobKind::Voice, now) {
            Ok(true) => {}
            Ok(false) => {
                self.stats.borrow_mut().dupes += 1;
                log::debug(already_claimed_log(&msg.id));
                return;
            }
            Err(e) => {
                log::error(format!(
                    "\u{1F6D1} Claim write failed for message {}: {e}",
                    msg.id
                ));
                return;
            }
        }
        if let Err(e) = gateway_sql::outbox_insert(&self.sql, &job.message_id, &job.to_json(), now)
        {
            log::error(format!(
                "\u{1F6D1} Outbox write failed for message {}: {e}",
                msg.id
            ));
            return;
        }
        self.add_usage(&UsageDelta {
            jobs: n,
            ..UsageDelta::default()
        });
        self.author_jobs.borrow_mut().add(&msg.author.id, n, now);
        self.outbox_pending
            .set(self.outbox_pending.get().saturating_add(1));
        self.stats.borrow_mut().voice += 1;
        log::info(queued_log(JobKind::Voice, &msg.id));
    }

    /// F3: live mode only, 30 s per-channel cooldown and the daily cap, then the same atomic claim.
    fn on_health(&self, msg: &MessageCreate<'_>) {
        if self.mode.get() != Mode::Live {
            log::debug(shadow_noop_log(&format!(
                "health reply for message {}",
                msg.id
            )));
            return;
        }
        let now = now_ms();
        self.roll_day(now);
        let cooling = self.health_cooldown.borrow().contains(&msg.channel_id, now);
        let health_today = self.today.borrow().health_replies;
        if let Err(kind) = check_health(&self.cfg.caps, health_today, cooling) {
            log::debug(format!(
                "\u{1F6A6} {} reached; health reply for message {} skipped",
                kind.name(),
                msg.id
            ));
            return;
        }
        let job = health_job(msg, Mode::Live, now);
        match gateway_sql::insert_auto_claim(&self.sql, &job.message_id, JobKind::Health, now) {
            Ok(true) => {}
            Ok(false) => {
                self.stats.borrow_mut().dupes += 1;
                log::debug(already_claimed_log(&msg.id));
                return;
            }
            Err(e) => {
                log::error(format!(
                    "\u{1F6D1} Claim write failed for message {}: {e}",
                    msg.id
                ));
                return;
            }
        }
        if let Err(e) = gateway_sql::outbox_insert(&self.sql, &job.message_id, &job.to_json(), now)
        {
            log::error(format!(
                "\u{1F6D1} Outbox write failed for message {}: {e}",
                msg.id
            ));
            return;
        }
        self.add_usage(&UsageDelta {
            health_replies: 1,
            ..UsageDelta::default()
        });
        self.health_cooldown
            .borrow_mut()
            .insert(&msg.channel_id, now, HEALTH_COOLDOWN_MS);
        self.outbox_pending
            .set(self.outbox_pending.get().saturating_add(1));
        self.stats.borrow_mut().health += 1;
        log::info(queued_log(JobKind::Health, &msg.id));
    }

    // -----------------------------------------------------------------------------------------
    // Alarm tick
    // -----------------------------------------------------------------------------------------

    async fn on_alarm(self: Rc<Self>) -> Result<Response> {
        self.scheduled_alarm_at.set(None);
        let now = now_ms();
        self.roll_day(now);
        if !self.machine.borrow().is_primary() && self.gate("guard") {
            log::error(guard_log(
                self.id_name.as_deref(),
                self.recorded_name.borrow().as_deref(),
            ));
        }
        let actions = self.feed(GwEvent::Tick);
        self.run_actions(actions).await;
        self.flush_outbox().await;
        self.maintenance(now_ms());
        let now = now_ms();
        let next = self.machine.borrow().next_alarm(
            now,
            self.outbox_pending.get(),
            self.flush_retry_at.get(),
        );
        if let Some(next) = next {
            let already = self
                .scheduled_alarm_at
                .get()
                .is_some_and(|s| s <= next.saturating_add(1_000));
            if !already {
                // An error makes the runtime retry this alarm.
                self.set_alarm(next).await?;
            }
        }
        Response::ok("ok")
    }

    /// D4: oldest rows first, batches of ≤ 100 messages and ≤ 240 KB; a failed batch is retried row
    /// by row; rows that failed 8 times or are older than 12 h are dropped (claim `failed`).
    async fn flush_outbox(&self) {
        let now = now_ms();
        if self.outbox_pending.get() == 0 || now < self.flush_retry_at.get() {
            return;
        }
        let rows = match gateway_sql::outbox_oldest(&self.sql, OUTBOX_BATCH_MAX_MESSAGES) {
            Ok(rows) => rows,
            Err(e) => {
                log::error(format!("\u{1F6D1} Outbox read failed: {e}"));
                return;
            }
        };
        let mut live: Vec<OutboxRow> = Vec::with_capacity(rows.len());
        let mut dropped: Vec<i64> = Vec::new();
        for row in rows {
            let attempts = u32::try_from(row.attempts).unwrap_or(u32::MAX);
            if outbox_row_expired(attempts, row.created_at, now) {
                log::error(outbox_dropped_log(&row.message_id));
                if let Err(e) = gateway_sql::fail_pending_claim(&self.sql, &row.message_id, now) {
                    log::error(format!("\u{1F6D1} Claim update failed: {e}"));
                }
                dropped.push(row.seq);
            } else {
                live.push(row);
            }
        }
        if let Err(e) = gateway_sql::outbox_delete(&self.sql, &dropped) {
            log::error(format!("\u{1F6D1} Outbox delete failed: {e}"));
        }
        let ctx = {
            let t = self.today.borrow();
            Ctx {
                neurons_today_est: t.wai_neurons_est,
                openai_audio_seconds_today: t.openai_audio_seconds,
                flushed_at: now,
            }
        };
        let wrapped: Vec<String> = live.iter().map(|r| wrap_work(&ctx, &r.body)).collect();
        let sizes: Vec<usize> = wrapped.iter().map(String::len).collect();
        let mut failed = false;
        match self.env.queue("JOBS") {
            Err(e) => {
                log::error(format!("\u{1F6D1} Queue binding JOBS unavailable: {e}"));
                failed = !live.is_empty();
            }
            Ok(queue) => {
                // Runs inside the heartbeat alarm: every send has a timeout, and the flush stops
                // after consecutive failures (a Queues incident) or when its time budget is spent.
                // Rows not tried keep their attempt counts and wait for the next flush.
                let started = now_ms();
                let mut streak = 0u32;
                'batches: for range in plan_batches(&sizes) {
                    if flush_should_stop(streak, started, now_ms()) {
                        failed = true;
                        break;
                    }
                    let batch_rows = live.get(range.clone()).unwrap_or_default();
                    let batch_bodies = wrapped.get(range).unwrap_or_default();
                    let messages: Vec<_> = batch_bodies
                        .iter()
                        .map(|b| {
                            MessageBuilder::new(b.clone())
                                .content_type(QueueContentType::Text)
                                .build()
                        })
                        .collect();
                    match bounded_send(queue.send_batch(messages)).await {
                        Ok(()) => {
                            streak = 0;
                            let seqs: Vec<i64> = batch_rows.iter().map(|r| r.seq).collect();
                            if let Err(e) = gateway_sql::outbox_delete(&self.sql, &seqs) {
                                log::error(format!("\u{1F6D1} Outbox delete failed: {e}"));
                            }
                        }
                        Err(e) => {
                            log::warn(format!(
                                "\u{1F4EE} Queue batch of {} failed ({e}); retrying row by row",
                                batch_rows.len()
                            ));
                            for (row, body) in batch_rows.iter().zip(batch_bodies) {
                                if flush_should_stop(streak, started, now_ms()) {
                                    failed = true;
                                    log::warn(format!(
                                        "\u{1F4EE} Queue sends keep failing; flush paused after {streak} failed rows"
                                    ));
                                    break 'batches;
                                }
                                let message = MessageBuilder::new(body.clone())
                                    .content_type(QueueContentType::Text)
                                    .build();
                                match bounded_send(queue.send(message)).await {
                                    Ok(()) => {
                                        streak = 0;
                                        if let Err(e) =
                                            gateway_sql::outbox_delete(&self.sql, &[row.seq])
                                        {
                                            log::error(format!(
                                                "\u{1F6D1} Outbox delete failed: {e}"
                                            ));
                                        }
                                    }
                                    Err(e) => {
                                        failed = true;
                                        streak = streak.saturating_add(1);
                                        log::warn(format!(
                                            "\u{1F4EE} Queue send failed for message {}: {e}",
                                            row.message_id
                                        ));
                                        if let Err(e) =
                                            gateway_sql::outbox_bump_attempts(&self.sql, row.seq)
                                        {
                                            log::error(format!(
                                                "\u{1F6D1} Outbox update failed: {e}"
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if failed {
            let failures = self.flush_failures.get().saturating_add(1);
            self.flush_failures.set(failures);
            self.flush_retry_at
                .set(now_ms().saturating_add(flush_backoff_ms(failures)));
        } else {
            self.flush_failures.set(0);
            self.flush_retry_at.set(0);
        }
        match gateway_sql::outbox_count(&self.sql) {
            Ok(n) => self.outbox_pending.set(n),
            Err(e) => log::error(format!("\u{1F6D1} Outbox count failed: {e}")),
        }
    }

    /// F10: hourly stats line and the daily purge.
    fn maintenance(&self, now: i64) {
        if stats_due(Some(self.last_stats_at.get()), now) {
            let protocol = std::mem::take(&mut self.machine.borrow_mut().stats);
            let line = {
                let mut stats = self.stats.borrow_mut();
                stats.reconnects = protocol.reconnects;
                stats.resumes = protocol.resumes;
                stats.identifies = protocol.identifies;
                let line = stats.line(self.mode.get());
                *stats = HourlyStats::default();
                line
            };
            log::info(line);
            self.last_stats_at.set(now);
            if let Err(e) = gateway_sql::meta_set(&self.sql, "last_stats_at", &now.to_string()) {
                log::error(format!("\u{1F6D1} Meta write failed: {e}"));
            }
        }
        if purge_due(self.last_purge_at.get(), now) {
            match gateway_sql::purge(&self.sql, claim_purge_before(now), &usage_purge_before(now)) {
                Ok(n) => log::info(purged_log(n)),
                Err(e) => log::error(format!("\u{1F6D1} Purge failed: {e}")),
            }
            self.last_purge_at.set(Some(now));
            if let Err(e) = gateway_sql::meta_set(&self.sql, "last_purge_at", &now.to_string()) {
                log::error(format!("\u{1F6D1} Meta write failed: {e}"));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Internal API
    // -----------------------------------------------------------------------------------------

    /// Records `X-Gateway-Name` once (single-gateway guard when the ID carries no name).
    fn note_name(&self, req: &Request) {
        if self.recorded_name.borrow().is_some() {
            return;
        }
        let Ok(Some(name)) = req.headers().get(GATEWAY_NAME_HEADER) else {
            return;
        };
        if let Err(e) = gateway_sql::meta_set(&self.sql, "object_name", &name) {
            log::error(format!("\u{1F6D1} Meta write failed: {e}"));
            return;
        }
        let primary = is_primary(self.id_name.as_deref(), Some(name.as_str()));
        *self.recorded_name.borrow_mut() = Some(name);
        self.machine.borrow_mut().set_primary(primary);
    }

    async fn on_fetch(self: Rc<Self>, mut req: Request) -> Result<Response> {
        let now = now_ms();
        self.note_name(&req);
        self.roll_day(now);
        let path = req.path();
        let method = req.method();
        let result: Result<(u16, String)> = match (method, path.as_str()) {
            (Method::Post, "/claim") => {
                let body = req.text().await?;
                self.handle_claim(&body)
            }
            (Method::Post, "/progress") => {
                let body = req.text().await?;
                self.handle_progress(&body)
            }
            (Method::Post, "/complete") => {
                let body = req.text().await?;
                self.handle_complete(&body)
            }
            (Method::Get, "/health") => Ok((
                200,
                to_json(&HealthAnswer {
                    healthy: healthcheck_healthy(
                        self.machine.borrow().is_healthy(now_ms()),
                        self.mode.get() == Mode::Live,
                    ),
                }),
            )),
            (Method::Post, "/kick") => self.handle_kick().await,
            (Method::Get, "/status") => self.handle_status().await,
            (Method::Post, "/start") => self.handle_start().await,
            (Method::Post, "/stop") => self.handle_stop().await,
            (Method::Post, "/mode") => {
                let body = req.text().await?;
                self.handle_mode(&body)
            }
            _ => Ok((404, "{\"error\":\"not found\"}".to_owned())),
        };
        // ensure_progress(): an enabled but disconnected gateway reconnects at once.
        self.reschedule_if_earlier().await;
        match result {
            Ok((status, body)) => json_response(status, body),
            Err(e) => {
                log::error(format!("\u{1F4A5} Gateway {path} failed: {e}"));
                json_response(500, "{\"error\":\"internal\"}".to_owned())
            }
        }
    }

    fn handle_claim(&self, body: &str) -> Result<(u16, String)> {
        let req: ClaimRequest = serde_json::from_str(body)?;
        let now = now_ms();
        let job = req.job;
        let existing = gateway_sql::get_claim(&self.sql, &job.message_id)?;
        let capped = menu_cap_reached(&self.cfg.caps, self.today.borrow().menu_jobs);
        let decision = decide_claim(existing.as_ref(), &job.lease, now, capped);
        if decision == MenuClaim::Claimed {
            gateway_sql::upsert_claim(
                &self.sql,
                &menu_claim_row(&job.message_id, &job.lease, now),
            )?;
            gateway_sql::outbox_insert(&self.sql, &job.message_id, &job.to_json(), now)?;
            self.add_usage(&UsageDelta {
                menu_jobs: 1,
                ..UsageDelta::default()
            });
            self.outbox_pending
                .set(self.outbox_pending.get().saturating_add(1));
            log::info(queued_log(JobKind::Voice, &job.message_id));
        }
        Ok((200, to_json(&ClaimResponse::from(decision))))
    }

    fn handle_progress(&self, body: &str) -> Result<(u16, String)> {
        let req: ProgressRequest = serde_json::from_str(body)?;
        let now = now_ms();
        let existing = gateway_sql::get_claim(&self.sql, &req.message_id)?;
        let capped = menu_cap_reached(&self.cfg.caps, self.today.borrow().menu_jobs);
        let decision = decide_progress(existing.as_ref(), &req, now, capped);
        match &decision.write {
            ProgressWrite::None => {}
            ProgressWrite::Refresh => {
                gateway_sql::refresh_claim(&self.sql, &req.message_id, &req.lease, now)?;
            }
            ProgressWrite::Claim(row) => {
                gateway_sql::upsert_claim(&self.sql, row)?;
                if req.unclaimed {
                    self.add_usage(&UsageDelta {
                        menu_jobs: 1,
                        ..UsageDelta::default()
                    });
                }
            }
        }
        Ok((200, to_json(&decision.response)))
    }

    fn handle_complete(&self, body: &str) -> Result<(u16, String)> {
        let req: CompleteRequest = serde_json::from_str(body)?;
        let now = now_ms();
        let existing = gateway_sql::get_claim(&self.sql, &req.message_id)?;
        let effect = apply_complete(existing.as_ref(), &req, now);
        if let Some(row) = &effect.claim {
            gateway_sql::upsert_claim(&self.sql, row)?;
        }
        if effect.insert_continuation {
            if let Some(next) = &req.continuation {
                gateway_sql::outbox_insert(&self.sql, &next.message_id, &next.to_json(), now)?;
                self.outbox_pending
                    .set(self.outbox_pending.get().saturating_add(1));
            }
        }
        if effect.add_usage {
            self.add_usage(&UsageDelta {
                usage: req.usage.clone(),
                ..UsageDelta::default()
            });
        }
        if let Some(channel) = &req.forbidden_channel {
            self.forbidden_channels
                .borrow_mut()
                .insert(channel, now, FORBIDDEN_CHANNEL_MS);
        }
        Ok((
            200,
            to_json(&CompleteResponse {
                applied: effect.claim.is_some(),
            }),
        ))
    }

    async fn handle_kick(&self) -> Result<(u16, String)> {
        let now = now_ms();
        let alarm = self.state.storage().get_alarm().await.ok().flatten();
        let (wants, disconnected, enabled, healthy, fatal, phase, since_hint) = {
            let m = self.machine.borrow();
            (
                m.wants_connection(),
                matches!(m.phase(), Phase::Disconnected { .. }),
                m.enabled(),
                m.is_healthy(now),
                m.fatal_close_code(),
                m.phase().name(),
                m.last_ack_at().or(m.last_ready_at()),
            )
        };
        let arm = (wants && (disconnected || alarm.is_none())) || self.outbox_pending.get() > 0;
        if arm {
            if let Err(e) = self.set_alarm(now).await {
                log::error(format!("\u{1F6D1} setAlarm failed: {e}"));
            }
        }
        let decision = decide_kick(
            &self.alert.get(),
            &KickInput {
                enabled: enabled && self.cfg.gateway_enabled,
                healthy,
                fatal_close_code: fatal,
                phase: phase.to_owned(),
                since_hint,
                now_ms: now,
            },
        );
        self.alert.set(decision.state);
        if decision.alert {
            if let Err(e) = gateway_sql::meta_set(&self.sql, "last_alert_at", &now.to_string()) {
                log::error(format!("\u{1F6D1} Meta write failed: {e}"));
            }
        }
        Ok((
            200,
            to_json(&KickAnswer {
                healthy,
                enabled,
                phase: phase.to_owned(),
                fatal_close_code: fatal,
                alert: decision.alert,
                reason: decision.reason,
                since: decision.since_ms,
            }),
        ))
    }

    async fn handle_status(&self) -> Result<(u16, String)> {
        let now = now_ms();
        let alarm_at = self.state.storage().get_alarm().await.ok().flatten();
        let gateway = self.machine.borrow().status(now);
        let healthy = gateway.healthy;
        let usage = gateway_sql::latest_usage(&self.sql).unwrap_or_default();
        let body = StatusBody {
            healthy,
            mode: self.mode.get().as_str(),
            gateway,
            outbox: OutboxStatus {
                pending: self.outbox_pending.get(),
                flush_failures: self.flush_failures.get(),
                flush_retry_at: self.flush_retry_at.get(),
            },
            usage,
            object_name: NameStatus {
                id_name: self.id_name.as_deref(),
                recorded: self.recorded_name.borrow().clone(),
                primary: self.machine.borrow().is_primary(),
            },
            alarm_at,
            now,
        };
        Ok((if healthy { 200 } else { 503 }, to_json(&body)))
    }

    async fn handle_start(self: &Rc<Self>) -> Result<(u16, String)> {
        let actions = self.feed(GwEvent::Start);
        self.run_sync(actions);
        log::info("\u{25B6}\u{FE0F} Gateway enabled by /admin/gateway/start");
        self.set_alarm(now_ms()).await?;
        self.handle_status().await.map(|(_, body)| (200, body))
    }

    async fn handle_stop(&self) -> Result<(u16, String)> {
        let actions = self.feed(GwEvent::Stop);
        self.run_sync(actions);
        log::info("\u{23F9}\u{FE0F} Gateway disabled by /admin/gateway/stop");
        if self.outbox_pending.get() == 0 {
            self.state.storage().delete_alarm().await?;
            self.scheduled_alarm_at.set(None);
        }
        self.handle_status().await.map(|(_, body)| (200, body))
    }

    fn handle_mode(&self, body: &str) -> Result<(u16, String)> {
        let Some(mode) = serde_json::from_str::<ModeBody>(body)
            .ok()
            .and_then(|b| Mode::parse(&b.mode))
        else {
            return Ok((
                400,
                "{\"error\":\"body must be {\\\"mode\\\":\\\"shadow\\\"} or {\\\"mode\\\":\\\"live\\\"}\"}"
                    .to_owned(),
            ));
        };
        gateway_sql::set_mode(&self.sql, mode, now_ms())?;
        self.mode.set(mode);
        log::info(format!(
            "\u{1F39A}\u{FE0F} Gateway mode set to {}",
            mode.as_str()
        ));
        Ok((200, format!("{{\"mode\":\"{}\"}}", mode.as_str())))
    }
}

/// A queue `send` / `sendBatch` raced against `QUEUE_SEND_TIMEOUT_MS` (a timeout is a failure).
async fn bounded_send<F>(send: F) -> std::result::Result<(), String>
where
    F: std::future::Future<Output = Result<()>>,
{
    match time::with_timeout(QUEUE_SEND_TIMEOUT_MS, send).await {
        Some(result) => result.map_err(|e| e.to_string()),
        None => Err(format!("timed out after {QUEUE_SEND_TIMEOUT_MS} ms")),
    }
}

/// The socket reader of one connection (`generation`): events are registered before `accept()`.
async fn reader_loop(inner: Rc<Inner>, generation: u64, ws: WebSocket) {
    let mut events = match ws.events() {
        Ok(events) => events,
        Err(e) => {
            let actions = inner.on_socket_closed(generation, None, format!("events failed: {e}"));
            inner.run_sync(actions);
            inner.reschedule_if_earlier().await;
            return;
        }
    };
    if let Err(e) = ws.accept() {
        let actions = inner.on_socket_closed(generation, None, format!("accept failed: {e}"));
        inner.run_sync(actions);
        inner.reschedule_if_earlier().await;
        return;
    }
    while let Some(event) = events.next().await {
        if inner.generation.get() != generation {
            return;
        }
        let (actions, last) = match event {
            Ok(WebsocketEvent::Message(msg)) => (inner.on_message(&msg), false),
            Ok(WebsocketEvent::Close(close)) => (
                inner.on_socket_closed(generation, Some(close.code()), close.reason()),
                true,
            ),
            Err(e) => (
                inner.on_socket_closed(generation, None, e.to_string()),
                true,
            ),
        };
        inner.run_sync(actions);
        inner.reschedule_if_earlier().await;
        if last {
            return;
        }
    }
}

/// Dev-only (`--features test-panic`): the fake gateway's `panic` command sends a dispatch named
/// `GIRLS_TEST_PANIC`, which panics here to exercise the abort hook (design §3.7, §11.1 step 7).
#[cfg(feature = "test-panic")]
#[allow(clippy::panic)]
fn test_panic(head: &str) {
    if head.contains("\"GIRLS_TEST_PANIC\"") {
        panic!("test-panic: panic requested by the fake gateway");
    }
}

// ---------------------------------------------------------------------------------------------
// Client side: calls from the Worker (interactions, consumer, cron, admin)
// ---------------------------------------------------------------------------------------------

/// Calls the Gateway object `main` (location hint `enam`) with `X-Gateway-Name`, raced against
/// `timeout_ms`. Returns the status and the body text.
pub async fn call(
    env: &Env,
    method: Method,
    path: &str,
    body: Option<String>,
    timeout_ms: u64,
) -> std::result::Result<(u16, String), String> {
    let work = async {
        let stub = env
            .durable_object("GATEWAY")?
            .get_by_name_with_location_hint(GATEWAY_OBJECT_NAME, GATEWAY_LOCATION_HINT)?;
        let headers = Headers::new();
        headers.set(GATEWAY_NAME_HEADER, GATEWAY_OBJECT_NAME)?;
        let mut init = RequestInit::new();
        if let Some(body) = body {
            headers.set("Content-Type", "application/json")?;
            init.with_body(Some(JsValue::from_str(&body)));
        }
        init.with_method(method).with_headers(headers);
        let req = Request::new_with_init(&format!("https://gateway{path}"), &init)?;
        let mut resp = stub.fetch_with_request(req).await?;
        let status = resp.status_code();
        let text = resp.text().await?;
        Ok::<(u16, String), worker::Error>((status, text))
    };
    match time::with_timeout(timeout_ms, work).await {
        None => Err(format!("timed out after {timeout_ms} ms")),
        Some(Err(e)) => Err(e.to_string()),
        Some(Ok(answer)) => Ok(answer),
    }
}
