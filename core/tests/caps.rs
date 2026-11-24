//! Abuse and cost caps (§9.6 row `caps`).

use girls_core::caps::{
    check_auto, check_health, civil_from_days, iso_utc, menu_cap_reached, openai_audio_available,
    spend_today, utc_day, AuthorCounts, AutoDecision, CapConfig, CapKind, ExpiringSet, HourlyGate,
    SpendLedger, SpendToday, UsageToday, FORBIDDEN_CHANNEL_MS, HEALTH_COOLDOWN_MS,
    LEDGER_COMPACT_AT,
};
use girls_core::jobs::{Ctx, Usage};

/// 2026-11-24T23:59:59.999Z
const LATE: i64 = 1_795_564_799_999;
const DAY: i64 = 86_400_000;

#[test]
fn defaults_match_the_design() {
    let c = CapConfig::default();
    assert_eq!(
        (
            c.daily_jobs,
            c.author_daily_jobs,
            c.menu_daily,
            c.health_daily,
            c.openai_daily_audio_minutes
        ),
        (500, 40, 100, 100, 60)
    );
}

#[test]
fn daily_jobs_cap_counts_attachments() {
    let c = CapConfig::default();
    assert_eq!(check_auto(&c, 0, 0, 1, false), AutoDecision::Allowed);
    assert_eq!(check_auto(&c, 499, 0, 1, false), AutoDecision::Allowed);
    assert_eq!(
        check_auto(&c, 500, 0, 1, false),
        AutoDecision::Capped(CapKind::DailyJobs)
    );
    // A message with 3 voice attachments counts 3.
    assert_eq!(
        check_auto(&c, 498, 0, 3, false),
        AutoDecision::Capped(CapKind::DailyJobs)
    );
    assert_eq!(check_auto(&c, 497, 0, 3, false), AutoDecision::Allowed);
    // 0 disables.
    let off = CapConfig { daily_jobs: 0, ..c };
    assert_eq!(
        check_auto(&off, 1_000_000, 0, 1, false),
        AutoDecision::Allowed
    );
}

#[test]
fn author_cap() {
    let c = CapConfig::default();
    assert_eq!(check_auto(&c, 10, 39, 1, false), AutoDecision::Allowed);
    assert_eq!(
        check_auto(&c, 10, 40, 1, false),
        AutoDecision::Capped(CapKind::AuthorDailyJobs)
    );
    let off = CapConfig {
        author_daily_jobs: 0,
        ..c
    };
    assert_eq!(check_auto(&off, 10, 400, 1, false), AutoDecision::Allowed);
}

#[test]
fn forbidden_channel_comes_first_and_expires() {
    let c = CapConfig::default();
    assert_eq!(
        check_auto(&c, 0, 0, 1, true),
        AutoDecision::ForbiddenChannel
    );
    let mut set = ExpiringSet::default();
    set.insert("ch", 1_000, FORBIDDEN_CHANNEL_MS);
    assert!(set.contains("ch", 1_000));
    assert!(set.contains("ch", 1_000 + FORBIDDEN_CHANNEL_MS - 1));
    assert!(!set.contains("ch", 1_000 + FORBIDDEN_CHANNEL_MS));
    assert!(!set.contains("other", 1_000));
    // Expired entries are pruned when the set grows.
    for i in 0..300 {
        set.insert(&format!("c{i}"), 10 * FORBIDDEN_CHANNEL_MS + i, 1);
    }
    assert!(set.len() < 300);
}

#[test]
fn menu_cap() {
    let c = CapConfig::default();
    assert!(!menu_cap_reached(&c, 99));
    assert!(menu_cap_reached(&c, 100));
    assert!(!menu_cap_reached(&CapConfig { menu_daily: 0, ..c }, 10_000));
}

#[test]
fn health_cap_and_cooldown() {
    let c = CapConfig::default();
    assert_eq!(check_health(&c, 0, false), Ok(()));
    assert_eq!(check_health(&c, 0, true), Err(CapKind::HealthCooldown));
    assert_eq!(check_health(&c, 100, false), Err(CapKind::HealthDaily));
    assert_eq!(
        check_health(
            &CapConfig {
                health_daily: 0,
                ..c
            },
            100,
            false
        ),
        Ok(())
    );
    // The cooldown is an expiring set keyed by channel: one reply per channel per 30 s.
    let mut cooldown = ExpiringSet::default();
    cooldown.insert("ch", 0, HEALTH_COOLDOWN_MS);
    assert!(cooldown.contains("ch", 29_999));
    assert!(!cooldown.contains("ch", 30_000));
    assert!(!cooldown.contains("other", 1));
}

#[test]
fn openai_minutes_cap() {
    assert!(openai_audio_available(60, 0.0, 0.0, 60.0));
    assert!(openai_audio_available(60, 3_000.0, 500.0, 100.0));
    assert!(!openai_audio_available(60, 3_000.0, 500.0, 100.1));
    assert!(!openai_audio_available(60, 3_600.0, 0.0, 1.0));
    assert!(openai_audio_available(0, 1e9, 1e9, 1e9));
}

#[test]
fn day_rollover() {
    let mut usage = UsageToday::new(LATE);
    assert_eq!(usage.day, "2026-11-24");
    usage.jobs = 500;
    usage.add_usage(&Usage {
        wai_neurons_est: 12.5,
        openai_audio_seconds: 30.0,
        openai_summaries: 1,
        failures: 2,
    });
    assert!(!usage.roll(LATE - 1_000));
    assert_eq!(usage.jobs, 500);
    assert!(usage.roll(LATE + 1));
    assert_eq!(usage.day, "2026-11-25");
    assert_eq!(
        (usage.jobs, usage.openai_summaries, usage.failures),
        (0, 0, 0)
    );
    assert_eq!(usage.wai_neurons_est, 0.0);

    let mut authors = AuthorCounts::default();
    authors.add("a", 3, LATE);
    authors.add("a", 2, LATE);
    assert_eq!(authors.get("a", LATE), 5);
    assert_eq!(authors.get("b", LATE), 0);
    assert_eq!(authors.get("a", LATE + 1), 0);
}

#[test]
fn hourly_gate() {
    let mut gate = HourlyGate::default();
    assert!(gate.allow("DAILY_JOBS_CAP", 0));
    assert!(!gate.allow("DAILY_JOBS_CAP", 3_599_999));
    assert!(gate.allow("AUTHOR_DAILY_JOBS_CAP", 1));
    assert!(gate.allow("DAILY_JOBS_CAP", 3_600_000));
}

#[test]
fn utc_calendar() {
    assert_eq!(utc_day(0), "1970-01-01");
    assert_eq!(utc_day(LATE), "2026-11-24");
    assert_eq!(utc_day(LATE + 1), "2026-11-25");
    assert_eq!(utc_day(951_782_400_000), "2000-02-29");
    assert_eq!(utc_day(-1), "1969-12-31");
    assert_eq!(iso_utc(LATE), "2026-11-24T23:59:59Z");
    assert_eq!(iso_utc(1_764_000_000_000), "2025-11-24T16:00:00Z");
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    // Every day of four years maps to a strictly increasing date string.
    let mut prev = String::new();
    for d in 0..(4 * 366) {
        let s = utc_day(1_700_000_000_000 + d * DAY);
        assert!(s > prev);
        prev = s;
    }
}

/// 2026-11-24T12:00:00Z
const NOON: i64 = 1_795_521_600_000;

fn ctx(openai_seconds: f64, neurons: f64, flushed_at: i64) -> Ctx {
    Ctx {
        neurons_today_est: neurons,
        openai_audio_seconds_today: openai_seconds,
        flushed_at,
    }
}

#[test]
fn spend_the_do_already_counted_is_not_added_twice() {
    // The isolate transcribed X = 1,000 s and its /complete reached the DO before the next flush:
    // the next job's ctx already holds X, so X counts once.
    let mut ledger = SpendLedger::default();
    ledger.add("m1/0/auto", NOON, 1_000.0, 50.0);
    ledger.confirm("m1/0/auto", NOON + 2_000);
    let seen = spend_today(&ctx(1_000.0, 50.0, NOON + 5_000), &ledger, NOON + 6_000);
    assert_eq!(
        seen,
        SpendToday {
            openai_seconds: 1_000.0,
            neurons: 50.0
        }
    );
    // A ctx taken before that /complete does not hold X: the ledger adds it.
    let seen = spend_today(&ctx(0.0, 0.0, NOON + 1_000), &ledger, NOON + 6_000);
    assert_eq!(seen.openai_seconds, 1_000.0);
    // A spend still in flight (reservation, unreported) always counts.
    let id = ledger.add("m2/0/auto", NOON + 7_000, 300.0, 0.0);
    let seen = spend_today(&ctx(1_000.0, 50.0, NOON + 5_000), &ledger, NOON + 8_000);
    assert_eq!(seen.openai_seconds, 1_300.0);
    // Settling the reservation at the billed value.
    ledger.set(id, 280.0, 0.0);
    let seen = spend_today(&ctx(1_000.0, 50.0, NOON + 5_000), &ledger, NOON + 8_000);
    assert_eq!(seen.openai_seconds, 1_280.0);
}

#[test]
fn three_long_voice_notes_fit_the_default_cap() {
    // Parity check of the review: 3 × 1,000 s via OpenAI one after another, cap 60 min.
    let mut ledger = SpendLedger::default();
    let mut do_total = 0.0;
    for (i, t) in [NOON, NOON + 60_000, NOON + 120_000]
        .into_iter()
        .enumerate()
    {
        let job_ctx = ctx(do_total, 0.0, t - 1_000);
        let seen = spend_today(&job_ctx, &ledger, t);
        assert!(
            openai_audio_available(60, seen.openai_seconds, 0.0, 1_000.0),
            "note {i}: {seen:?}"
        );
        let key = format!("m{i}/0/auto");
        ledger.add(&key, t + 10_000, 1_000.0, 0.0);
        ledger.confirm(&key, t + 20_000);
        do_total += 1_000.0;
    }
    // A fourth one would pass 3,600 s.
    let seen = spend_today(&ctx(do_total, 0.0, NOON + 179_000), &ledger, NOON + 180_000);
    assert_eq!(seen.openai_seconds, 3_000.0);
    assert!(!openai_audio_available(
        60,
        seen.openai_seconds,
        0.0,
        1_000.0
    ));
}

#[test]
fn hand_offs_count_until_the_queue_message_is_visible() {
    let mut ledger = SpendLedger::default();
    ledger.add("m/0/auto", NOON, 120.0, 0.0);
    // Deferred /complete visible 30 s later: a ctx taken before then cannot contain it.
    ledger.hand_off("m/0/auto", NOON + 30_000);
    assert_eq!(
        ledger.unknown_to(NOON + 10_000, NOON + 40_000),
        (120.0, 0.0)
    );
    assert_eq!(ledger.unknown_to(NOON + 31_000, NOON + 40_000), (0.0, 0.0));
    // The run confirmed later in this isolate: the exact time wins.
    ledger.confirm("m/0/auto", NOON + 50_000);
    assert_eq!(
        ledger.unknown_to(NOON + 31_000, NOON + 60_000),
        (120.0, 0.0)
    );
    assert_eq!(ledger.unknown_to(NOON + 50_000, NOON + 60_000), (0.0, 0.0));
    // A hand-off never moves an entry that was already reported.
    ledger.hand_off("m/0/auto", NOON + 90_000);
    assert_eq!(ledger.unknown_to(NOON + 50_000, NOON + 95_000), (0.0, 0.0));
    // A ctx without DO snapshot (direct Transcrire enqueue) counts everything of today.
    assert_eq!(
        spend_today(&Ctx::default(), &ledger, NOON + 95_000).openai_seconds,
        120.0
    );
}

#[test]
fn ledger_and_ctx_reset_at_midnight() {
    let mut ledger = SpendLedger::default();
    ledger.add("m/0/auto", NOON, 500.0, 40.0);
    let tomorrow = NOON + DAY;
    assert_eq!(ledger.unknown_to(0, tomorrow), (0.0, 0.0));
    // Yesterday's ctx totals do not count either.
    let seen = spend_today(&ctx(3_000.0, 900.0, NOON), &ledger, tomorrow);
    assert_eq!(seen, SpendToday::default());
    ledger.add("n/0/auto", tomorrow, 10.0, 1.0);
    assert_eq!(ledger.len(), 1);
}

#[test]
fn ledger_compaction_keeps_the_totals() {
    let mut ledger = SpendLedger::default();
    let start = NOON - 3 * 3_600_000;
    let n = 3 * LEDGER_COMPACT_AT;
    let mut reported_until = 0;
    for i in 0..n {
        let t = start + (i as i64) * 30_000;
        let key = format!("m{i}/0/auto");
        ledger.add(&key, t, 10.0, 1.0);
        if i % 3 != 0 {
            ledger.confirm(&key, t + 5_000);
            reported_until = t + 5_000;
        }
    }
    assert!(ledger.len() < n, "{}", ledger.len());
    let now = start + (n as i64) * 30_000;
    // Nothing reported yet for a ctx taken at the start of the day: every entry counts.
    let (s, nn) = ledger.unknown_to(0, now);
    assert!((s - 10.0 * n as f64).abs() < 1e-6 && (nn - n as f64).abs() < 1e-6);
    // After the last report only the unreported third counts.
    let (s, _) = ledger.unknown_to(reported_until, now);
    assert!((s - 10.0 * (n / 3) as f64).abs() < 1e-6, "{s}");
}
