//! Claims, leases and idempotency (design §6): the Gateway DO is the single writer of the `claims`
//! table; these functions decide, the DO glue only runs the SQL.

use serde::{Deserialize, Serialize};

use crate::jobs::{Job, JobKind, Origin, ReplyRef, Usage};

/// A pending claim with no progress for this long may be taken over by Transcrire.
pub const CLAIM_STALE_MS: i64 = 15 * 60_000;

/// Per-attachment outcome bits (OR-ed into `outcome_bits`).
pub const OUTCOME_PUBLIC: u8 = 1;
pub const OUTCOME_PRIVATE: u8 = 2;
pub const OUTCOME_FAILED: u8 = 4;

/// `https://discord.com/channels/{guild_id or @me}/{channel_id}/{message_id}`.
pub fn message_link(guild_id: Option<&str>, channel_id: &str, message_id: &str) -> String {
    format!(
        "https://discord.com/channels/{}/{channel_id}/{message_id}",
        guild_id.unwrap_or("@me")
    )
}

/// `claims.state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaimState {
    Pending,
    Posted,
    Private,
    Failed,
    Shadow,
}

impl ClaimState {
    pub fn as_str(self) -> &'static str {
        match self {
            ClaimState::Pending => "pending",
            ClaimState::Posted => "posted",
            ClaimState::Private => "private",
            ClaimState::Failed => "failed",
            ClaimState::Shadow => "shadow",
        }
    }

    pub fn parse(s: &str) -> Option<ClaimState> {
        match s {
            "pending" => Some(ClaimState::Pending),
            "posted" => Some(ClaimState::Posted),
            "private" => Some(ClaimState::Private),
            "failed" => Some(ClaimState::Failed),
            "shadow" => Some(ClaimState::Shadow),
            _ => None,
        }
    }

    /// Every state but `pending` is final.
    pub fn is_final(self) -> bool {
        self != ClaimState::Pending
    }
}

/// `claims.kind` as stored.
pub fn kind_str(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Voice => "voice",
        JobKind::Health => "health",
    }
}

/// `claims.origin` as stored.
pub fn origin_str(origin: Origin) -> &'static str {
    match origin {
        Origin::Auto => "auto",
        Origin::Menu => "menu",
    }
}

/// One `claims` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimRow {
    pub message_id: String,
    pub kind: JobKind,
    pub origin: Origin,
    pub state: ClaimState,
    pub lease: String,
    pub next_index: u32,
    pub outcome_bits: u8,
    pub claimed_at: i64,
    pub updated_at: i64,
    pub reply: Option<ReplyRef>,
}

impl ClaimRow {
    /// Link to the first public reply, when one was recorded.
    pub fn link(&self) -> Option<String> {
        self.reply.as_ref().map(ReplyRef::link)
    }

    /// `pending` and refreshed within the last 15 minutes (exactly 15 minutes old is still fresh).
    pub fn is_fresh_pending(&self, now_ms: i64) -> bool {
        self.state == ClaimState::Pending && self.claimed_at >= now_ms - CLAIM_STALE_MS
    }
}

/// Aggregate state of a finished job: `posted` if any public transcript, else `private` if any
/// private one, else `failed`; `shadow` for shadow jobs.
pub fn final_state(outcome_bits: u8, shadow: bool) -> ClaimState {
    if shadow {
        ClaimState::Shadow
    } else if outcome_bits & OUTCOME_PUBLIC != 0 {
        ClaimState::Posted
    } else if outcome_bits & OUTCOME_PRIVATE != 0 {
        ClaimState::Private
    } else {
        ClaimState::Failed
    }
}

// ---------------------------------------------------------------------------------------------
// Automatic rule (§6.1)
// ---------------------------------------------------------------------------------------------

/// Automatic claim: insert only if no row exists, whatever its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoClaim {
    Claim,
    Duplicate,
}

pub fn decide_auto_claim(existing: Option<&ClaimRow>) -> AutoClaim {
    if existing.is_some() {
        AutoClaim::Duplicate
    } else {
        AutoClaim::Claim
    }
}

/// The row an automatic claim inserts (`lease = 'auto'`, `state = 'pending'`).
pub fn auto_claim_row(job: &Job, now_ms: i64) -> ClaimRow {
    ClaimRow {
        message_id: job.message_id.clone(),
        kind: job.kind,
        origin: Origin::Auto,
        state: ClaimState::Pending,
        lease: job.lease.clone(),
        next_index: 0,
        outcome_bits: 0,
        claimed_at: now_ms,
        updated_at: now_ms,
        reply: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Menu rule (§6.2)
// ---------------------------------------------------------------------------------------------

/// Answer of the menu claim rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuClaim {
    /// Claimed with a new lease (the interaction ID): insert or take over.
    Claimed,
    /// Already posted publicly: N2 with the link.
    Done { link: String },
    /// A job is running: N3.
    InProgress,
    /// `MENU_DAILY_CAP` reached: N8 (checked last, so N2 and N3 never count).
    Capped,
}

/// `decide_menu_claim(existing, now)` of §6.2.
pub fn decide_menu_claim(
    existing: Option<&ClaimRow>,
    now_ms: i64,
    menu_cap_reached: bool,
) -> MenuClaim {
    let claimable = match existing {
        None => true,
        Some(row) if row.kind == JobKind::Health => true,
        Some(row) => match row.state {
            ClaimState::Failed | ClaimState::Private | ClaimState::Shadow => true,
            ClaimState::Pending => {
                if row.is_fresh_pending(now_ms) {
                    return MenuClaim::InProgress;
                }
                true
            }
            ClaimState::Posted => match row.link() {
                Some(link) => return MenuClaim::Done { link },
                // A posted row always records its first reply; without one, run again.
                None => true,
            },
        },
    };
    if claimable && menu_cap_reached {
        MenuClaim::Capped
    } else {
        MenuClaim::Claimed
    }
}

/// Suffix of the lease of a Transcrire job sent straight to the queue after `/claim` timed out (F5
/// step 5). The Worker cannot cancel that `/claim`: when the DO still processes it, its job owns the
/// interaction's lease and the direct copy stands down at `/progress` instead of running twice.
pub const DIRECT_LEASE_SUFFIX: &str = ":direct";

/// Lease of the direct copy of a menu job whose lease is `interaction_lease`.
pub fn direct_lease(interaction_lease: &str) -> String {
    format!("{interaction_lease}{DIRECT_LEASE_SUFFIX}")
}

/// True when `direct` is the direct-copy lease of the same interaction as `interaction_lease`.
pub fn is_direct_copy_of(direct: &str, interaction_lease: &str) -> bool {
    direct
        .strip_suffix(DIRECT_LEASE_SUFFIX)
        .is_some_and(|base| base == interaction_lease)
}

/// `/claim` for the menu job of lease `lease`: the §6.2 rule, except that a row already claimed by
/// this interaction's direct copy (the Worker gave up waiting for this very `/claim`) is never
/// claimed a second time; it answers like a running or finished job.
pub fn decide_claim(
    existing: Option<&ClaimRow>,
    lease: &str,
    now_ms: i64,
    menu_cap_reached: bool,
) -> MenuClaim {
    match existing {
        Some(row) if is_direct_copy_of(&row.lease, lease) => match row.link() {
            Some(link) if row.state == ClaimState::Posted => MenuClaim::Done { link },
            _ => MenuClaim::InProgress,
        },
        _ => decide_menu_claim(existing, now_ms, menu_cap_reached),
    }
}

/// The row a menu claim (or a late claim) upserts: new lease, `pending`, progress reset.
pub fn menu_claim_row(message_id: &str, lease: &str, now_ms: i64) -> ClaimRow {
    ClaimRow {
        message_id: message_id.to_owned(),
        kind: JobKind::Voice,
        origin: Origin::Menu,
        state: ClaimState::Pending,
        lease: lease.to_owned(),
        next_index: 0,
        outcome_bits: 0,
        claimed_at: now_ms,
        updated_at: now_ms,
        reply: None,
    }
}

// ---------------------------------------------------------------------------------------------
// /progress (§6.3)
// ---------------------------------------------------------------------------------------------

/// Phase reported by `/progress`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Work,
    Post,
}

/// `POST /progress` body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressRequest {
    pub message_id: String,
    pub lease: String,
    pub index: u32,
    pub phase: Phase,
    #[serde(default)]
    pub unclaimed: bool,
}

/// `/progress` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressResult {
    Ok,
    Superseded,
    Done,
    Skip,
    Capped,
}

/// `POST /progress` response body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressResponse {
    pub result: ProgressResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// What `/progress` writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressWrite {
    None,
    /// `UPDATE claims SET claimed_at = now, updated_at = now WHERE message_id = ? AND lease = ?`.
    Refresh,
    /// Upsert the claim with this job's lease (late claim of an unclaimed menu job, or a lost row).
    Claim(ClaimRow),
}

/// `/progress` decision: answer plus write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressDecision {
    pub response: ProgressResponse,
    pub write: ProgressWrite,
}

fn progress(
    result: ProgressResult,
    link: Option<String>,
    write: ProgressWrite,
) -> ProgressDecision {
    ProgressDecision {
        response: ProgressResponse { result, link },
        write,
    }
}

/// The §6.3 `/progress` table.
pub fn decide_progress(
    existing: Option<&ClaimRow>,
    req: &ProgressRequest,
    now_ms: i64,
    menu_cap_reached: bool,
) -> ProgressDecision {
    match existing {
        Some(row) if row.lease == req.lease => {
            if row.state.is_final() {
                progress(ProgressResult::Done, row.link(), ProgressWrite::None)
            } else if req.index < row.next_index {
                progress(ProgressResult::Skip, None, ProgressWrite::None)
            } else {
                progress(ProgressResult::Ok, None, ProgressWrite::Refresh)
            }
        }
        // The DO also processed the `/claim` this direct copy replaced: that job answers the same
        // interaction, so the copy stops silently (no N3 over that job's `@original`). A dead claim
        // (pending, stale) is still taken over below.
        Some(row)
            if req.unclaimed
                && is_direct_copy_of(&req.lease, &row.lease)
                && (row.state != ClaimState::Pending || row.is_fresh_pending(now_ms)) =>
        {
            progress(ProgressResult::Skip, None, ProgressWrite::None)
        }
        _ if req.unclaimed => match decide_menu_claim(existing, now_ms, menu_cap_reached) {
            MenuClaim::Claimed => progress(
                ProgressResult::Ok,
                None,
                ProgressWrite::Claim(menu_claim_row(&req.message_id, &req.lease, now_ms)),
            ),
            MenuClaim::Done { link } => {
                progress(ProgressResult::Done, Some(link), ProgressWrite::None)
            }
            MenuClaim::InProgress => {
                progress(ProgressResult::Superseded, None, ProgressWrite::None)
            }
            MenuClaim::Capped => progress(ProgressResult::Capped, None, ProgressWrite::None),
        },
        Some(_) => progress(ProgressResult::Superseded, None, ProgressWrite::None),
        // A claimed job whose row is gone (purged): re-create it rather than lose the work.
        None => {
            let mut row = menu_claim_row(&req.message_id, &req.lease, now_ms);
            if req.lease == "auto" {
                row.origin = Origin::Auto;
            }
            progress(ProgressResult::Ok, None, ProgressWrite::Claim(row))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// /complete (§6.3)
// ---------------------------------------------------------------------------------------------

/// `POST /complete` body (also the payload of a deferred `complete` queue message).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompleteRequest {
    pub message_id: String,
    pub lease: String,
    pub index: u32,
    /// Last attachment, or a terminal failure that skips the rest: the claim gets its final state.
    #[serde(rename = "final")]
    pub is_final: bool,
    /// Outcome bits of this attachment.
    pub outcome: u8,
    #[serde(default)]
    pub reply: Option<ReplyRef>,
    #[serde(default)]
    pub usage: Usage,
    /// Job for the next attachment, inserted into the outbox in the same turn.
    #[serde(default)]
    pub continuation: Option<Job>,
    #[serde(default)]
    pub shadow: bool,
    pub kind: JobKind,
    pub origin: Origin,
    /// Channel that refused the typing check (403/404, W6): the DO skips it for one hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forbidden_channel: Option<String>,
}

/// `POST /complete` response body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteResponse {
    /// False when the lease no longer matched (or the call was a duplicate): only usage was added.
    pub applied: bool,
}

/// Effect of `/complete`.
#[derive(Clone, Debug, PartialEq)]
pub struct CompleteEffect {
    /// Row to upsert (`None`: lease mismatch or duplicate, nothing changes).
    pub claim: Option<ClaimRow>,
    /// Insert `req.continuation` into the outbox in the same turn.
    pub insert_continuation: bool,
    /// Add `req.usage` to today's usage (false only for duplicates, already counted).
    pub add_usage: bool,
}

/// Lease compare-and-set of §6.3 (an upsert when no row exists).
pub fn apply_complete(
    existing: Option<&ClaimRow>,
    req: &CompleteRequest,
    now_ms: i64,
) -> CompleteEffect {
    let base = match existing {
        Some(row) if row.lease != req.lease => {
            // Stale job: its spend is real, nothing else changes.
            return CompleteEffect {
                claim: None,
                insert_continuation: false,
                add_usage: true,
            };
        }
        Some(row) if row.state.is_final() || req.index < row.next_index => {
            // Duplicate delivery of an attachment already completed.
            return CompleteEffect {
                claim: None,
                insert_continuation: false,
                add_usage: false,
            };
        }
        Some(row) => row.clone(),
        None => ClaimRow {
            message_id: req.message_id.clone(),
            kind: req.kind,
            origin: req.origin,
            state: ClaimState::Pending,
            lease: req.lease.clone(),
            next_index: 0,
            outcome_bits: 0,
            claimed_at: now_ms,
            updated_at: now_ms,
            reply: None,
        },
    };
    let has_continuation = req.continuation.is_some() && !req.is_final;
    let mut row = base;
    row.next_index = req.index.saturating_add(1);
    row.outcome_bits |= req.outcome;
    if row.reply.is_none() {
        row.reply = req.reply.clone();
    }
    row.state = if has_continuation {
        ClaimState::Pending
    } else {
        final_state(row.outcome_bits, req.shadow)
    };
    row.claimed_at = now_ms;
    row.updated_at = now_ms;
    CompleteEffect {
        claim: Some(row),
        insert_continuation: has_continuation,
        add_usage: true,
    }
}

// ---------------------------------------------------------------------------------------------
// /claim (menu)
// ---------------------------------------------------------------------------------------------

/// `POST /claim` body: the menu job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub job: Job,
}

/// `/claim` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimResult {
    Claimed,
    Done,
    InProgress,
    Capped,
}

/// `POST /claim` response body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub result: ClaimResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl From<MenuClaim> for ClaimResponse {
    fn from(c: MenuClaim) -> Self {
        match c {
            MenuClaim::Claimed => ClaimResponse {
                result: ClaimResult::Claimed,
                link: None,
            },
            MenuClaim::Done { link } => ClaimResponse {
                result: ClaimResult::Done,
                link: Some(link),
            },
            MenuClaim::InProgress => ClaimResponse {
                result: ClaimResult::InProgress,
                link: None,
            },
            MenuClaim::Capped => ClaimResponse {
                result: ClaimResult::Capped,
                link: None,
            },
        }
    }
}
