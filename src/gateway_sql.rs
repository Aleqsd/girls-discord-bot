//! SQLite schema (design §4.1), statements and row mapping of the Gateway Durable Object.
//!
//! Every function is synchronous and consumes its cursor before returning, so callers can group
//! several statements in one synchronous turn (atomic, PC §2.3).

use girls_core::caps::UsageToday;
use girls_core::claims::{kind_str, origin_str, ClaimRow, ClaimState};
use girls_core::gateway::machine::{IdentifyBucket, Machine, Persisted};
use girls_core::jobs::{JobKind, Mode, Origin, ReplyRef, Usage};
use serde::Deserialize;
use worker::{Result, SqlStorage, SqlStorageValue};

/// Schema version 1, run when `meta.schema_version` is absent.
pub const DDL: &str = "
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS gateway_state (
  id                   INTEGER PRIMARY KEY CHECK (id = 1),
  enabled              INTEGER NOT NULL DEFAULT 0,
  mode                 TEXT NOT NULL DEFAULT 'shadow' CHECK (mode IN ('shadow', 'live')),
  fatal_close_code     INTEGER,
  session_id           TEXT,
  resume_gateway_url   TEXT,
  seq                  INTEGER,
  bot_user_id          TEXT,
  bot_user_name        TEXT,
  last_ready_at        INTEGER,
  attempts_since_ready INTEGER NOT NULL DEFAULT 0,
  identify_tokens      REAL NOT NULL DEFAULT 10,
  identify_tokens_at   INTEGER NOT NULL DEFAULT 0,
  last_identify_at     INTEGER NOT NULL DEFAULT 0,
  updated_at           INTEGER NOT NULL
);
INSERT OR IGNORE INTO gateway_state (id, updated_at) VALUES (1, 0);

CREATE TABLE IF NOT EXISTS claims (
  message_id        TEXT PRIMARY KEY,
  kind              TEXT NOT NULL CHECK (kind IN ('voice', 'health')),
  origin            TEXT NOT NULL CHECK (origin IN ('auto', 'menu')),
  state             TEXT NOT NULL CHECK (state IN ('pending', 'posted', 'private', 'failed', 'shadow')),
  lease             TEXT NOT NULL,
  next_index        INTEGER NOT NULL DEFAULT 0,
  outcome_bits      INTEGER NOT NULL DEFAULT 0,
  claimed_at        INTEGER NOT NULL,
  updated_at        INTEGER NOT NULL,
  reply_guild_id    TEXT,
  reply_channel_id  TEXT,
  reply_message_id  TEXT
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS outbox (
  seq         INTEGER PRIMARY KEY,
  message_id  TEXT NOT NULL,
  body        TEXT NOT NULL,
  attempts    INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_daily (
  day                  TEXT PRIMARY KEY,
  jobs                 INTEGER NOT NULL DEFAULT 0,
  menu_jobs            INTEGER NOT NULL DEFAULT 0,
  health_replies       INTEGER NOT NULL DEFAULT 0,
  wai_neurons_est      REAL NOT NULL DEFAULT 0,
  openai_audio_seconds REAL NOT NULL DEFAULT 0,
  openai_summaries     INTEGER NOT NULL DEFAULT 0,
  failures             INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '1');
";

#[derive(Deserialize)]
struct ValueRow {
    value: String,
}

#[derive(Deserialize)]
struct CountRow {
    n: i64,
}

/// Runs the DDL unless `meta.schema_version` exists (a missing `meta` table reads as absent).
pub fn ensure_schema(sql: &SqlStorage) -> Result<bool> {
    let present = sql
        .exec("SELECT value FROM meta WHERE key = 'schema_version'", None)
        .and_then(|c| c.to_array::<ValueRow>())
        .map(|rows| !rows.is_empty())
        .unwrap_or(false);
    if present {
        return Ok(false);
    }
    sql.exec(DDL, None)?;
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// meta
// ---------------------------------------------------------------------------------------------

pub fn meta_get(sql: &SqlStorage, key: &str) -> Result<Option<String>> {
    let rows: Vec<ValueRow> = sql
        .exec("SELECT value FROM meta WHERE key = ?", vec![key.into()])?
        .to_array()?;
    Ok(rows.into_iter().next().map(|r| r.value))
}

pub fn meta_set(sql: &SqlStorage, key: &str, value: &str) -> Result<()> {
    sql.exec(
        "INSERT INTO meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        vec![key.into(), value.into()],
    )?;
    Ok(())
}

pub fn meta_get_i64(sql: &SqlStorage, key: &str) -> Option<i64> {
    meta_get(sql, key)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<i64>().ok())
}

// ---------------------------------------------------------------------------------------------
// gateway_state
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct StateRow {
    enabled: i64,
    mode: String,
    fatal_close_code: Option<i64>,
    session_id: Option<String>,
    resume_gateway_url: Option<String>,
    seq: Option<i64>,
    bot_user_id: Option<String>,
    bot_user_name: Option<String>,
    last_ready_at: Option<i64>,
    attempts_since_ready: i64,
    identify_tokens: f64,
    identify_tokens_at: i64,
    last_identify_at: i64,
}

/// The persisted gateway row and mode.
#[derive(Clone, Debug, Default)]
pub struct LoadedState {
    pub persisted: Persisted,
    pub mode: Option<Mode>,
}

pub fn load_state(sql: &SqlStorage) -> Result<LoadedState> {
    let rows: Vec<StateRow> = sql
        .exec(
            "SELECT enabled, mode, fatal_close_code, session_id, resume_gateway_url, seq, bot_user_id, \
             bot_user_name, last_ready_at, attempts_since_ready, identify_tokens, identify_tokens_at, \
             last_identify_at FROM gateway_state WHERE id = 1",
            None,
        )?
        .to_array()?;
    let Some(r) = rows.into_iter().next() else {
        return Ok(LoadedState::default());
    };
    Ok(LoadedState {
        persisted: Persisted {
            enabled: r.enabled != 0,
            fatal_close_code: r.fatal_close_code.and_then(|c| u16::try_from(c).ok()),
            session_id: r.session_id,
            resume_gateway_url: r.resume_gateway_url,
            seq: r.seq.and_then(|s| u64::try_from(s).ok()),
            bot_user_id: r.bot_user_id,
            bot_user_name: r.bot_user_name,
            last_ready_at: r.last_ready_at,
            attempts_since_ready: u32::try_from(r.attempts_since_ready).unwrap_or(0),
            bucket: IdentifyBucket {
                tokens: r.identify_tokens,
                tokens_at: r.identify_tokens_at,
                last_identify_at: r.last_identify_at,
            },
        },
        mode: Mode::parse(&r.mode),
    })
}

fn opt_u64(v: Option<u64>) -> SqlStorageValue {
    match v.and_then(|s| i64::try_from(s).ok()) {
        Some(s) => s.into(),
        None => SqlStorageValue::Null,
    }
}

fn opt_str(v: Option<&str>) -> SqlStorageValue {
    match v {
        Some(s) => s.into(),
        None => SqlStorageValue::Null,
    }
}

/// `PersistSession` (READY).
pub fn persist_session(sql: &SqlStorage, m: &Machine, now_ms: i64) -> Result<()> {
    let session = m.session();
    sql.exec(
        "UPDATE gateway_state SET session_id = ?, resume_gateway_url = ?, seq = ?, bot_user_id = ?, \
         bot_user_name = ?, last_ready_at = ?, updated_at = ? WHERE id = 1",
        vec![
            opt_str(session.map(|s| s.session_id.as_str())),
            opt_str(session.and_then(|s| s.resume_url.as_deref())),
            opt_u64(m.seq()),
            opt_str(m.bot_user_id()),
            opt_str(m.bot_user_name()),
            m.last_ready_at().into(),
            now_ms.into(),
        ],
    )?;
    Ok(())
}

/// `ClearSession` (op 9 false, 4007, 4009, admin stop).
pub fn clear_session(sql: &SqlStorage, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET session_id = NULL, resume_gateway_url = NULL, seq = NULL, updated_at = ? WHERE id = 1",
        vec![now_ms.into()],
    )?;
    Ok(())
}

pub fn persist_seq(sql: &SqlStorage, seq: Option<u64>, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET seq = ?, updated_at = ? WHERE id = 1",
        vec![opt_u64(seq), now_ms.into()],
    )?;
    Ok(())
}

pub fn persist_attempts(sql: &SqlStorage, attempts: u32, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET attempts_since_ready = ?, updated_at = ? WHERE id = 1",
        vec![i64::from(attempts).into(), now_ms.into()],
    )?;
    Ok(())
}

pub fn persist_bucket(sql: &SqlStorage, b: &IdentifyBucket, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET identify_tokens = ?, identify_tokens_at = ?, last_identify_at = ?, \
         updated_at = ? WHERE id = 1",
        vec![
            b.tokens.into(),
            b.tokens_at.into(),
            b.last_identify_at.into(),
            now_ms.into(),
        ],
    )?;
    Ok(())
}

/// `PersistEnabled`: the admin flag and the fatal code (cleared by a start).
pub fn persist_enabled(
    sql: &SqlStorage,
    enabled: bool,
    fatal: Option<u16>,
    now_ms: i64,
) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET enabled = ?, fatal_close_code = ?, updated_at = ? WHERE id = 1",
        vec![
            i64::from(enabled).into(),
            fatal.map(i64::from).into(),
            now_ms.into(),
        ],
    )?;
    Ok(())
}

pub fn set_fatal(sql: &SqlStorage, code: u16, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET fatal_close_code = ?, updated_at = ? WHERE id = 1",
        vec![i64::from(code).into(), now_ms.into()],
    )?;
    Ok(())
}

pub fn set_mode(sql: &SqlStorage, mode: Mode, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE gateway_state SET mode = ?, updated_at = ? WHERE id = 1",
        vec![mode.as_str().into(), now_ms.into()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// claims
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ClaimSqlRow {
    message_id: String,
    kind: String,
    origin: String,
    state: String,
    lease: String,
    next_index: i64,
    outcome_bits: i64,
    claimed_at: i64,
    updated_at: i64,
    reply_guild_id: Option<String>,
    reply_channel_id: Option<String>,
    reply_message_id: Option<String>,
}

impl ClaimSqlRow {
    fn into_row(self) -> Option<ClaimRow> {
        let kind = match self.kind.as_str() {
            "voice" => JobKind::Voice,
            "health" => JobKind::Health,
            _ => return None,
        };
        let origin = match self.origin.as_str() {
            "auto" => Origin::Auto,
            "menu" => Origin::Menu,
            _ => return None,
        };
        let reply = match (self.reply_channel_id, self.reply_message_id) {
            (Some(channel_id), Some(message_id)) => Some(ReplyRef {
                guild_id: self.reply_guild_id,
                channel_id,
                message_id,
            }),
            _ => None,
        };
        Some(ClaimRow {
            message_id: self.message_id,
            kind,
            origin,
            state: ClaimState::parse(&self.state)?,
            lease: self.lease,
            next_index: u32::try_from(self.next_index).unwrap_or(0),
            outcome_bits: u8::try_from(self.outcome_bits).unwrap_or(0),
            claimed_at: self.claimed_at,
            updated_at: self.updated_at,
            reply,
        })
    }
}

pub fn get_claim(sql: &SqlStorage, message_id: &str) -> Result<Option<ClaimRow>> {
    let rows: Vec<ClaimSqlRow> = sql
        .exec(
            "SELECT message_id, kind, origin, state, lease, next_index, outcome_bits, claimed_at, \
             updated_at, reply_guild_id, reply_channel_id, reply_message_id FROM claims WHERE message_id = ?",
            vec![message_id.into()],
        )?
        .to_array()?;
    Ok(rows.into_iter().next().and_then(ClaimSqlRow::into_row))
}

/// Inserts an automatic claim (`pending`, lease `auto`) unless any row exists; true when inserted.
pub fn insert_auto_claim(
    sql: &SqlStorage,
    message_id: &str,
    kind: JobKind,
    now_ms: i64,
) -> Result<bool> {
    #[derive(Deserialize)]
    struct Returned {
        #[allow(dead_code)]
        message_id: String,
    }
    let rows: Vec<Returned> = sql
        .exec(
            "INSERT INTO claims (message_id, kind, origin, state, lease, next_index, outcome_bits, \
             claimed_at, updated_at) VALUES (?, ?, 'auto', 'pending', 'auto', 0, 0, ?, ?) \
             ON CONFLICT(message_id) DO NOTHING RETURNING message_id",
            vec![
                message_id.into(),
                kind_str(kind).into(),
                now_ms.into(),
                now_ms.into(),
            ],
        )?
        .to_array()?;
    Ok(!rows.is_empty())
}

/// Writes the whole row (insert or replace by `message_id`).
pub fn upsert_claim(sql: &SqlStorage, row: &ClaimRow) -> Result<()> {
    let reply = row.reply.as_ref();
    sql.exec(
        "INSERT INTO claims (message_id, kind, origin, state, lease, next_index, outcome_bits, claimed_at, \
         updated_at, reply_guild_id, reply_channel_id, reply_message_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(message_id) DO UPDATE SET kind = excluded.kind, origin = excluded.origin, \
         state = excluded.state, lease = excluded.lease, next_index = excluded.next_index, \
         outcome_bits = excluded.outcome_bits, claimed_at = excluded.claimed_at, \
         updated_at = excluded.updated_at, reply_guild_id = excluded.reply_guild_id, \
         reply_channel_id = excluded.reply_channel_id, reply_message_id = excluded.reply_message_id",
        vec![
            row.message_id.as_str().into(),
            kind_str(row.kind).into(),
            origin_str(row.origin).into(),
            row.state.as_str().into(),
            row.lease.as_str().into(),
            i64::from(row.next_index).into(),
            i64::from(row.outcome_bits).into(),
            row.claimed_at.into(),
            row.updated_at.into(),
            opt_str(reply.and_then(|r| r.guild_id.as_deref())),
            opt_str(reply.map(|r| r.channel_id.as_str())),
            opt_str(reply.map(|r| r.message_id.as_str())),
        ],
    )?;
    Ok(())
}

/// `/progress` refresh of a live lease.
pub fn refresh_claim(sql: &SqlStorage, message_id: &str, lease: &str, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE claims SET claimed_at = ?, updated_at = ? WHERE message_id = ? AND lease = ?",
        vec![
            now_ms.into(),
            now_ms.into(),
            message_id.into(),
            lease.into(),
        ],
    )?;
    Ok(())
}

/// A dropped outbox row: its pending claim becomes `failed` (Transcrire can run it again).
pub fn fail_pending_claim(sql: &SqlStorage, message_id: &str, now_ms: i64) -> Result<()> {
    sql.exec(
        "UPDATE claims SET state = 'failed', updated_at = ? WHERE message_id = ? AND state = 'pending'",
        vec![now_ms.into(), message_id.into()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// outbox
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
pub struct OutboxRow {
    pub seq: i64,
    pub message_id: String,
    pub body: String,
    pub attempts: i64,
    pub created_at: i64,
}

pub fn outbox_insert(sql: &SqlStorage, message_id: &str, body: &str, now_ms: i64) -> Result<()> {
    sql.exec(
        "INSERT INTO outbox (message_id, body, attempts, created_at) VALUES (?, ?, 0, ?)",
        vec![message_id.into(), body.into(), now_ms.into()],
    )?;
    Ok(())
}

pub fn outbox_count(sql: &SqlStorage) -> Result<u32> {
    let rows: Vec<CountRow> = sql
        .exec("SELECT COUNT(*) AS n FROM outbox", None)?
        .to_array()?;
    Ok(rows
        .first()
        .map_or(0, |r| u32::try_from(r.n).unwrap_or(u32::MAX)))
}

/// Oldest rows first (at most `limit`).
pub fn outbox_oldest(sql: &SqlStorage, limit: usize) -> Result<Vec<OutboxRow>> {
    sql.exec(
        "SELECT seq, message_id, body, attempts, created_at FROM outbox ORDER BY seq LIMIT ?",
        vec![i64::try_from(limit).unwrap_or(100).into()],
    )?
    .to_array()
}

/// Deletes exactly the rows that were read (by `seq`, at most 100 per statement).
pub fn outbox_delete(sql: &SqlStorage, seqs: &[i64]) -> Result<()> {
    for chunk in seqs.chunks(100) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let values: Vec<SqlStorageValue> = chunk.iter().map(|&s| s.into()).collect();
        sql.exec(
            &format!("DELETE FROM outbox WHERE seq IN ({placeholders})"),
            values,
        )?;
    }
    Ok(())
}

pub fn outbox_bump_attempts(sql: &SqlStorage, seq: i64) -> Result<()> {
    sql.exec(
        "UPDATE outbox SET attempts = attempts + 1 WHERE seq = ?",
        vec![seq.into()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// usage_daily
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, serde::Serialize)]
pub struct UsageRow {
    pub day: String,
    pub jobs: i64,
    pub menu_jobs: i64,
    pub health_replies: i64,
    pub wai_neurons_est: f64,
    pub openai_audio_seconds: f64,
    pub openai_summaries: i64,
    pub failures: i64,
}

const USAGE_COLUMNS: &str = "day, jobs, menu_jobs, health_replies, wai_neurons_est, openai_audio_seconds, openai_summaries, failures";

fn to_u32(v: i64) -> u32 {
    u32::try_from(v.max(0)).unwrap_or(u32::MAX)
}

/// Today's row (zeros when absent).
pub fn load_usage(sql: &SqlStorage, day: &str) -> Result<UsageToday> {
    let rows: Vec<UsageRow> = sql
        .exec(
            &format!("SELECT {USAGE_COLUMNS} FROM usage_daily WHERE day = ?"),
            vec![day.into()],
        )?
        .to_array()?;
    let r = rows.into_iter().next().unwrap_or_else(|| UsageRow {
        day: day.to_owned(),
        ..UsageRow::default()
    });
    Ok(UsageToday {
        day: day.to_owned(),
        jobs: to_u32(r.jobs),
        menu_jobs: to_u32(r.menu_jobs),
        health_replies: to_u32(r.health_replies),
        wai_neurons_est: r.wai_neurons_est,
        openai_audio_seconds: r.openai_audio_seconds,
        openai_summaries: to_u32(r.openai_summaries),
        failures: to_u32(r.failures),
    })
}

/// The two latest rows (today and yesterday), for `/admin/status`.
pub fn latest_usage(sql: &SqlStorage) -> Result<Vec<UsageRow>> {
    sql.exec(
        &format!("SELECT {USAGE_COLUMNS} FROM usage_daily ORDER BY day DESC LIMIT 2"),
        None,
    )?
    .to_array()
}

/// Counter deltas added to a day's row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageDelta {
    pub jobs: u32,
    pub menu_jobs: u32,
    pub health_replies: u32,
    pub usage: Usage,
}

/// `INSERT … ON CONFLICT(day) DO UPDATE SET col = col + excluded.col` (one row written).
pub fn add_usage(sql: &SqlStorage, day: &str, d: &UsageDelta) -> Result<()> {
    sql.exec(
        &format!(
            "INSERT INTO usage_daily ({USAGE_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(day) DO UPDATE SET jobs = jobs + excluded.jobs, \
             menu_jobs = menu_jobs + excluded.menu_jobs, \
             health_replies = health_replies + excluded.health_replies, \
             wai_neurons_est = wai_neurons_est + excluded.wai_neurons_est, \
             openai_audio_seconds = openai_audio_seconds + excluded.openai_audio_seconds, \
             openai_summaries = openai_summaries + excluded.openai_summaries, \
             failures = failures + excluded.failures"
        ),
        vec![
            day.into(),
            i64::from(d.jobs).into(),
            i64::from(d.menu_jobs).into(),
            i64::from(d.health_replies).into(),
            d.usage.wai_neurons_est.into(),
            d.usage.openai_audio_seconds.into(),
            i64::from(d.usage.openai_summaries).into(),
            i64::from(d.usage.failures).into(),
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// purge
// ---------------------------------------------------------------------------------------------

/// Deletes claims last updated before `claims_before` and usage rows before `usage_before`;
/// returns the number of claims deleted.
pub fn purge(sql: &SqlStorage, claims_before: i64, usage_before: &str) -> Result<u64> {
    let cursor = sql.exec(
        "DELETE FROM claims WHERE updated_at < ?",
        vec![claims_before.into()],
    )?;
    let _ = cursor.to_array::<serde_json::Value>()?;
    let deleted = cursor.rows_written() as u64;
    sql.exec(
        "DELETE FROM usage_daily WHERE day < ?",
        vec![usage_before.into()],
    )?;
    Ok(deleted)
}
