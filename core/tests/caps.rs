//! Abuse and cost caps (§9.6 row `caps`).

use girls_core::caps::{
    check_auto, check_health, civil_from_days, iso_utc, menu_cap_reached, openai_audio_available,
    utc_day, AuthorCounts, AutoDecision, CapConfig, CapKind, ExpiringSet, HourlyGate, UsageToday,
    FORBIDDEN_CHANNEL_MS, HEALTH_COOLDOWN_MS,
};
use girls_core::jobs::Usage;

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
