//! Claims, leases and idempotency (§9.6 row `claims`): every row of design §6.2 and §6.3.

use girls_core::claims::{
    apply_complete, auto_claim_row, decide_auto_claim, decide_claim, decide_menu_claim,
    decide_progress, direct_lease, final_state, is_direct_copy_of, menu_claim_row, message_link,
    AutoClaim, ClaimResponse, ClaimResult, ClaimRow, ClaimState, CompleteRequest, MenuClaim, Phase,
    ProgressRequest, ProgressResult, ProgressWrite, CLAIM_STALE_MS, OUTCOME_FAILED,
    OUTCOME_PRIVATE, OUTCOME_PUBLIC,
};
use girls_core::jobs::{AttachmentJob, Job, JobKind, Mode, Origin, ReplyRef, Usage};

const NOW: i64 = 1_764_000_000_000;
const MSG: &str = "1310000000000000010";

fn reply() -> ReplyRef {
    ReplyRef {
        guild_id: Some("1100000000000000001".to_owned()),
        channel_id: "1300000000000000002".to_owned(),
        message_id: "1310000000000000999".to_owned(),
    }
}

fn row(state: ClaimState, lease: &str, claimed_at: i64) -> ClaimRow {
    ClaimRow {
        message_id: MSG.to_owned(),
        kind: JobKind::Voice,
        origin: Origin::Auto,
        state,
        lease: lease.to_owned(),
        next_index: 0,
        outcome_bits: 0,
        claimed_at,
        updated_at: claimed_at,
        reply: (state == ClaimState::Posted).then(reply),
    }
}

fn job(n_attachments: usize) -> Job {
    Job {
        kind: JobKind::Voice,
        origin: Origin::Auto,
        mode: Mode::Live,
        lease: "auto".to_owned(),
        unclaimed: false,
        message_id: MSG.to_owned(),
        channel_id: "1300000000000000002".to_owned(),
        guild_id: Some("1100000000000000001".to_owned()),
        author_id: "1000000000000000042".to_owned(),
        attachments: (0..n_attachments)
            .map(|i| AttachmentJob {
                id: format!("{i}"),
                filename: format!("a{i}.ogg"),
                content_type: Some("audio/ogg".to_owned()),
                size: 1000,
                url: format!("https://cdn.discordapp.com/{i}"),
                duration_secs: None,
                flags: 0,
                is_voice: false,
                octet_only: false,
            })
            .collect(),
        index: 0,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: None,
        created_at: NOW,
        usage: Usage::default(),
    }
}

fn complete(
    lease: &str,
    index: u32,
    is_final: bool,
    outcome: u8,
    continuation: Option<Job>,
) -> CompleteRequest {
    CompleteRequest {
        message_id: MSG.to_owned(),
        lease: lease.to_owned(),
        index,
        is_final,
        outcome,
        reply: (outcome & OUTCOME_PUBLIC != 0).then(reply),
        usage: Usage {
            wai_neurons_est: 9.5,
            openai_audio_seconds: 0.0,
            openai_summaries: 0,
            failures: u32::from(outcome & OUTCOME_FAILED != 0),
        },
        continuation,
        shadow: false,
        kind: JobKind::Voice,
        origin: Origin::Auto,
        forbidden_channel: None,
    }
}

#[test]
fn links() {
    assert_eq!(
        message_link(
            Some("1100000000000000001"),
            "1300000000000000002",
            "1310000000000000999"
        ),
        "https://discord.com/channels/1100000000000000001/1300000000000000002/1310000000000000999"
    );
    assert_eq!(
        message_link(None, "1300000000000000099", "1310000000000000998"),
        "https://discord.com/channels/@me/1300000000000000099/1310000000000000998"
    );
}

#[test]
fn automatic_rule() {
    assert_eq!(decide_auto_claim(None), AutoClaim::Claim);
    for state in [
        ClaimState::Pending,
        ClaimState::Posted,
        ClaimState::Private,
        ClaimState::Failed,
        ClaimState::Shadow,
    ] {
        assert_eq!(
            decide_auto_claim(Some(&row(state, "auto", NOW))),
            AutoClaim::Duplicate
        );
    }
    let r = auto_claim_row(&job(1), NOW);
    assert_eq!(
        (r.state, r.lease.as_str(), r.next_index, r.claimed_at),
        (ClaimState::Pending, "auto", 0, NOW)
    );
}

#[test]
fn menu_rule_rows() {
    // none → claimed
    assert_eq!(decide_menu_claim(None, NOW, false), MenuClaim::Claimed);
    // kind health → claimed
    let mut health = row(ClaimState::Pending, "auto", NOW);
    health.kind = JobKind::Health;
    assert_eq!(
        decide_menu_claim(Some(&health), NOW, false),
        MenuClaim::Claimed
    );
    // failed, private, shadow → claimed
    for state in [ClaimState::Failed, ClaimState::Private, ClaimState::Shadow] {
        assert_eq!(
            decide_menu_claim(Some(&row(state, "auto", NOW)), NOW, false),
            MenuClaim::Claimed
        );
    }
    // pending, fresh → in_progress
    assert_eq!(
        decide_menu_claim(
            Some(&row(ClaimState::Pending, "auto", NOW - 60_000)),
            NOW,
            false
        ),
        MenuClaim::InProgress
    );
    // pending, stale → claimed (takeover)
    assert_eq!(
        decide_menu_claim(
            Some(&row(ClaimState::Pending, "auto", NOW - CLAIM_STALE_MS - 1)),
            NOW,
            false
        ),
        MenuClaim::Claimed
    );
    // posted → done with the link
    assert_eq!(
        decide_menu_claim(Some(&row(ClaimState::Posted, "auto", NOW)), NOW, false),
        MenuClaim::Done {
            link: reply().link()
        }
    );
}

#[test]
fn staleness_boundary_is_15_minutes() {
    let exactly = row(ClaimState::Pending, "auto", NOW - CLAIM_STALE_MS);
    assert_eq!(
        decide_menu_claim(Some(&exactly), NOW, false),
        MenuClaim::InProgress
    );
    let older = row(ClaimState::Pending, "auto", NOW - CLAIM_STALE_MS - 1);
    assert_eq!(
        decide_menu_claim(Some(&older), NOW, false),
        MenuClaim::Claimed
    );
    assert_eq!(CLAIM_STALE_MS, 900_000);
}

#[test]
fn menu_cap_is_checked_last() {
    assert_eq!(decide_menu_claim(None, NOW, true), MenuClaim::Capped);
    assert_eq!(
        decide_menu_claim(Some(&row(ClaimState::Failed, "auto", NOW)), NOW, true),
        MenuClaim::Capped
    );
    assert_eq!(
        decide_menu_claim(
            Some(&row(ClaimState::Pending, "auto", NOW - CLAIM_STALE_MS - 1)),
            NOW,
            true
        ),
        MenuClaim::Capped
    );
    // N2 and N3 never count against the cap.
    assert!(matches!(
        decide_menu_claim(Some(&row(ClaimState::Posted, "auto", NOW)), NOW, true),
        MenuClaim::Done { .. }
    ));
    assert_eq!(
        decide_menu_claim(Some(&row(ClaimState::Pending, "auto", NOW)), NOW, true),
        MenuClaim::InProgress
    );
}

#[test]
fn menu_claim_row_resets_progress() {
    let r = menu_claim_row(MSG, "1310000000000000220", NOW);
    assert_eq!(r.origin, Origin::Menu);
    assert_eq!(r.state, ClaimState::Pending);
    assert_eq!(r.lease, "1310000000000000220");
    assert_eq!((r.next_index, r.outcome_bits), (0, 0));
    assert_eq!(r.reply, None);
    let resp: ClaimResponse = MenuClaim::Done {
        link: "L".to_owned(),
    }
    .into();
    assert_eq!(
        resp,
        ClaimResponse {
            result: ClaimResult::Done,
            link: Some("L".to_owned())
        }
    );
    assert_eq!(
        serde_json::to_string(&resp).unwrap(),
        r#"{"result":"done","link":"L"}"#
    );
    let resp: ClaimResponse = MenuClaim::InProgress.into();
    assert_eq!(
        serde_json::to_string(&resp).unwrap(),
        r#"{"result":"in_progress"}"#
    );
}

fn progress(lease: &str, index: u32, unclaimed: bool) -> ProgressRequest {
    ProgressRequest {
        message_id: MSG.to_owned(),
        lease: lease.to_owned(),
        index,
        phase: Phase::Work,
        unclaimed,
    }
}

#[test]
fn progress_rows() {
    // unclaimed and no row → ok (late claim with this lease)
    let d = decide_progress(None, &progress("iid", 0, true), NOW, false);
    assert_eq!(d.response.result, ProgressResult::Ok);
    match d.write {
        ProgressWrite::Claim(r) => {
            assert_eq!(r.lease, "iid");
            assert_eq!(r.origin, Origin::Menu);
        }
        other => panic!("{other:?}"),
    }
    // unclaimed and a row the menu rule takes over → ok (late claim)
    for existing in [
        row(ClaimState::Failed, "auto", NOW),
        row(ClaimState::Pending, "auto", NOW - CLAIM_STALE_MS - 1),
        row(ClaimState::Shadow, "auto", NOW),
    ] {
        let d = decide_progress(Some(&existing), &progress("iid", 0, true), NOW, false);
        assert_eq!(d.response.result, ProgressResult::Ok);
        assert!(matches!(d.write, ProgressWrite::Claim(_)));
    }
    // ... or capped when the menu cap is reached
    let d = decide_progress(None, &progress("iid", 0, true), NOW, true);
    assert_eq!(
        (d.response.result, d.write),
        (ProgressResult::Capped, ProgressWrite::None)
    );
    // unclaimed and the menu rule says done / in_progress → done / superseded
    let d = decide_progress(
        Some(&row(ClaimState::Posted, "auto", NOW)),
        &progress("iid", 0, true),
        NOW,
        false,
    );
    assert_eq!(d.response.result, ProgressResult::Done);
    assert_eq!(d.response.link, Some(reply().link()));
    let d = decide_progress(
        Some(&row(ClaimState::Pending, "auto", NOW)),
        &progress("iid", 0, true),
        NOW,
        false,
    );
    assert_eq!(d.response.result, ProgressResult::Superseded);
    // row lease ≠ job lease → superseded
    let d = decide_progress(
        Some(&row(ClaimState::Pending, "other", NOW)),
        &progress("auto", 0, false),
        NOW,
        false,
    );
    assert_eq!(
        (d.response.result, d.write),
        (ProgressResult::Superseded, ProgressWrite::None)
    );
    // final state with the same lease → done
    for state in [
        ClaimState::Posted,
        ClaimState::Private,
        ClaimState::Failed,
        ClaimState::Shadow,
    ] {
        let d = decide_progress(
            Some(&row(state, "auto", NOW)),
            &progress("auto", 0, false),
            NOW,
            false,
        );
        assert_eq!(d.response.result, ProgressResult::Done, "{state:?}");
    }
    // index < next_index → skip
    let mut r = row(ClaimState::Pending, "auto", NOW);
    r.next_index = 2;
    let d = decide_progress(Some(&r), &progress("auto", 1, false), NOW, false);
    assert_eq!(d.response.result, ProgressResult::Skip);
    // otherwise → ok, refresh claimed_at
    let d = decide_progress(Some(&r), &progress("auto", 2, false), NOW, false);
    assert_eq!(
        (d.response.result, d.write),
        (ProgressResult::Ok, ProgressWrite::Refresh)
    );
    // An unclaimed job that already holds the claim keeps going (its post-phase /progress).
    let mine = row(ClaimState::Pending, "iid", NOW);
    let d = decide_progress(Some(&mine), &progress("iid", 0, true), NOW, false);
    assert_eq!(
        (d.response.result, d.write),
        (ProgressResult::Ok, ProgressWrite::Refresh)
    );
    // A claimed job whose row is gone re-creates it.
    let d = decide_progress(None, &progress("auto", 0, false), NOW, false);
    assert_eq!(d.response.result, ProgressResult::Ok);
    assert!(
        matches!(d.write, ProgressWrite::Claim(ref r) if r.origin == Origin::Auto && r.lease == "auto")
    );
    assert_eq!(
        serde_json::to_string(&d.response).unwrap(),
        r#"{"result":"ok"}"#
    );
}

#[test]
fn aggregate_state_from_outcome_bits() {
    assert_eq!(final_state(OUTCOME_PUBLIC, false), ClaimState::Posted);
    assert_eq!(
        final_state(OUTCOME_PUBLIC | OUTCOME_FAILED, false),
        ClaimState::Posted
    );
    assert_eq!(
        final_state(OUTCOME_PRIVATE | OUTCOME_FAILED, false),
        ClaimState::Private
    );
    assert_eq!(
        final_state(OUTCOME_PUBLIC | OUTCOME_PRIVATE, false),
        ClaimState::Posted
    );
    assert_eq!(final_state(OUTCOME_FAILED, false), ClaimState::Failed);
    assert_eq!(final_state(0, false), ClaimState::Failed);
    assert_eq!(final_state(OUTCOME_PUBLIC, true), ClaimState::Shadow);
}

#[test]
fn complete_chain_over_three_attachments() {
    let j = job(3);
    let mut current = row(ClaimState::Pending, "auto", NOW - 1_000);
    // Attachment 0 posted publicly; continuation for attachment 1.
    let cont = j.continuation(Some(reply()), false);
    let e = apply_complete(
        Some(&current),
        &complete("auto", 0, false, OUTCOME_PUBLIC, cont),
        NOW,
    );
    assert!(e.insert_continuation && e.add_usage);
    current = e.claim.unwrap();
    assert_eq!(
        (current.state, current.next_index, current.outcome_bits),
        (ClaimState::Pending, 1, OUTCOME_PUBLIC)
    );
    assert_eq!(current.reply, Some(reply()));
    assert_eq!(current.claimed_at, NOW);
    // Attachment 1 failed.
    let cont = j
        .continuation(None, false)
        .and_then(|c| c.continuation(None, false));
    let e = apply_complete(
        Some(&current),
        &complete("auto", 1, false, OUTCOME_FAILED, cont),
        NOW + 1,
    );
    current = e.claim.unwrap();
    assert_eq!(current.next_index, 2);
    // The first reply is kept (COALESCE).
    let mut last = complete("auto", 2, true, OUTCOME_PUBLIC, None);
    last.reply = Some(ReplyRef {
        message_id: "other".to_owned(),
        ..reply()
    });
    let e = apply_complete(Some(&current), &last, NOW + 2);
    assert!(!e.insert_continuation);
    current = e.claim.unwrap();
    assert_eq!(current.state, ClaimState::Posted);
    assert_eq!(current.outcome_bits, OUTCOME_PUBLIC | OUTCOME_FAILED);
    assert_eq!(current.reply, Some(reply()));
}

#[test]
fn complete_is_a_lease_compare_and_set() {
    // A stale job's late /complete changes nothing but usage.
    let taken_over = row(ClaimState::Pending, "1310000000000000220", NOW);
    let e = apply_complete(
        Some(&taken_over),
        &complete("auto", 0, true, OUTCOME_PUBLIC, Some(job(2))),
        NOW,
    );
    assert_eq!(e.claim, None);
    assert!(!e.insert_continuation);
    assert!(e.add_usage);
    // A duplicate (already completed index, or a final row) changes nothing at all.
    let mut done = row(ClaimState::Pending, "auto", NOW);
    done.next_index = 1;
    let e = apply_complete(
        Some(&done),
        &complete("auto", 0, false, OUTCOME_PUBLIC, Some(job(2))),
        NOW,
    );
    assert_eq!(
        (e.claim, e.insert_continuation, e.add_usage),
        (None, false, false)
    );
    let finished = row(ClaimState::Failed, "auto", NOW);
    let e = apply_complete(
        Some(&finished),
        &complete("auto", 0, true, OUTCOME_FAILED, None),
        NOW,
    );
    assert_eq!((e.claim, e.add_usage), (None, false));
}

#[test]
fn complete_upserts_a_missing_row() {
    let mut req = complete("1310000000000000220", 0, true, OUTCOME_PRIVATE, None);
    req.origin = Origin::Menu;
    let e = apply_complete(None, &req, NOW);
    let r = e.claim.unwrap();
    assert_eq!(
        (r.origin, r.state, r.lease.as_str(), r.next_index),
        (Origin::Menu, ClaimState::Private, "1310000000000000220", 1)
    );
    // Shadow jobs end in `shadow`.
    let mut shadow = complete("auto", 0, true, OUTCOME_PUBLIC, None);
    shadow.shadow = true;
    let e = apply_complete(Some(&row(ClaimState::Pending, "auto", NOW)), &shadow, NOW);
    assert_eq!(e.claim.unwrap().state, ClaimState::Shadow);
}

#[test]
fn final_ignores_a_continuation() {
    let e = apply_complete(
        Some(&row(ClaimState::Pending, "auto", NOW)),
        &complete("auto", 0, true, OUTCOME_FAILED, Some(job(2))),
        NOW,
    );
    assert!(!e.insert_continuation);
    assert_eq!(e.claim.unwrap().state, ClaimState::Failed);
}

#[test]
fn complete_request_json_round_trip() {
    let req = complete(
        "auto",
        0,
        false,
        OUTCOME_PUBLIC,
        job(2).continuation(Some(reply()), true),
    );
    let json = serde_json::to_string(&req).unwrap();
    assert!(json.contains("\"final\":false"));
    let back: CompleteRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(back, req);
    let cont = back.continuation.unwrap();
    assert_eq!(cont.index, 1);
    assert!(cont.original_used);
    assert_eq!(cont.first_reply, Some(reply()));
}

#[test]
fn direct_copy_lease() {
    assert_eq!(
        direct_lease("9200000000000000001"),
        "9200000000000000001:direct"
    );
    assert!(is_direct_copy_of(
        "9200000000000000001:direct",
        "9200000000000000001"
    ));
    assert!(!is_direct_copy_of(
        "9200000000000000001",
        "9200000000000000001"
    ));
    assert!(!is_direct_copy_of(
        "9200000000000000002:direct",
        "9200000000000000001"
    ));
    assert!(!is_direct_copy_of(":direct", "auto"));
}

/// `/claim` timed out at the Worker but the DO still processed it: its job (lease `iid`) and the
/// direct copy (lease `iid:direct`) must not both run.
#[test]
fn late_claim_and_direct_copy_run_once() {
    let direct = direct_lease("iid");
    // The DO processed `/claim` first: the copy stands down silently (no N3 over that job's answer),
    // whether the claimed job is still running or already finished.
    for state in [
        ClaimState::Pending,
        ClaimState::Posted,
        ClaimState::Private,
        ClaimState::Failed,
    ] {
        let d = decide_progress(
            Some(&row(state, "iid", NOW)),
            &progress(&direct, 0, true),
            NOW,
            false,
        );
        assert_eq!(
            (d.response.result, d.write),
            (ProgressResult::Skip, ProgressWrite::None),
            "{state:?}"
        );
    }
    // ... unless that claim is dead (pending for more than 15 min): the copy takes over.
    let d = decide_progress(
        Some(&row(ClaimState::Pending, "iid", NOW - CLAIM_STALE_MS - 1)),
        &progress(&direct, 0, true),
        NOW,
        false,
    );
    assert_eq!(d.response.result, ProgressResult::Ok);
    match d.write {
        ProgressWrite::Claim(r) => assert_eq!(r.lease, direct),
        other => panic!("{other:?}"),
    }
    // Another interaction's running job still answers N3 (superseded).
    let d = decide_progress(
        Some(&row(ClaimState::Pending, "other", NOW)),
        &progress(&direct, 0, true),
        NOW,
        false,
    );
    assert_eq!(d.response.result, ProgressResult::Superseded);
    // No row: the copy claims late under its own lease; its redelivery matches that row.
    let d = decide_progress(None, &progress(&direct, 0, true), NOW, false);
    let ProgressWrite::Claim(late) = d.write else {
        panic!("{:?}", d.write)
    };
    assert_eq!(late.lease, direct);
    let d = decide_progress(Some(&late), &progress(&direct, 0, true), NOW + 5, false);
    assert_eq!(
        (d.response.result, d.write),
        (ProgressResult::Ok, ProgressWrite::Refresh)
    );
    // The `/claim` that arrives after the copy claimed never inserts a second job.
    assert_eq!(
        decide_claim(Some(&late), "iid", NOW + 10, false),
        MenuClaim::InProgress
    );
    let mut done = late.clone();
    done.state = ClaimState::Posted;
    done.reply = Some(reply());
    assert_eq!(
        decide_claim(Some(&done), "iid", NOW + 10, false),
        MenuClaim::Done {
            link: reply().link()
        }
    );
    // Other rows follow the §6.2 rule unchanged.
    assert_eq!(decide_claim(None, "iid", NOW, false), MenuClaim::Claimed);
    assert_eq!(decide_claim(None, "iid", NOW, true), MenuClaim::Capped);
    assert_eq!(
        decide_claim(
            Some(&row(ClaimState::Pending, "auto", NOW)),
            "iid",
            NOW,
            false
        ),
        MenuClaim::InProgress
    );
}
