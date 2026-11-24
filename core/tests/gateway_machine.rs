//! Gateway protocol state machine (§9.6 row `gateway::machine`).

use girls_core::config::DEFAULT_GATEWAY_URL;
use girls_core::gateway::machine::{
    backoff_ms, close_policy, heartbeat_payload, identify_payload, normalize_resume_url,
    resume_payload, ClosePolicy, GwAction, GwEvent, IdentifyBucket, Machine, MachineConfig,
    Persisted, Phase,
};
use girls_core::Level;

const RESUME_URL: &str = "wss://gateway-us-east1-c.discord.gg";
const INTERVAL: u64 = 41_250;
const HOUR: i64 = 3_600_000;
/// A realistic epoch time (2025-11-24T16:00:00Z): fresh identify buckets allow an IDENTIFY at once.
const T0: i64 = 1_764_000_000_000;

fn cfg() -> MachineConfig {
    MachineConfig {
        gateway_url: DEFAULT_GATEWAY_URL.to_owned(),
        kill_switch_on: true,
        primary: true,
        dev_overrides: false,
    }
}

fn enabled() -> Persisted {
    Persisted {
        enabled: true,
        ..Persisted::default()
    }
}

fn with_session() -> Persisted {
    Persisted {
        enabled: true,
        session_id: Some("sess-1".to_owned()),
        resume_gateway_url: Some(RESUME_URL.to_owned()),
        seq: Some(41),
        ..Persisted::default()
    }
}

fn ready(s: u64) -> GwEvent {
    GwEvent::Ready {
        s: Some(s),
        session_id: "sess-2".to_owned(),
        resume_url: RESUME_URL.to_owned(),
        user_id: "1200000000000000001".to_owned(),
        user_name: "GirlsBot".to_owned(),
    }
}

fn has(actions: &[GwAction], f: impl Fn(&GwAction) -> bool) -> bool {
    actions.iter().any(f)
}

fn connect_url(actions: &[GwAction]) -> Option<String> {
    actions.iter().find_map(|a| match a {
        GwAction::Connect { url } => Some(url.clone()),
        _ => None,
    })
}

fn logs(actions: &[GwAction]) -> Vec<(Level, String)> {
    actions
        .iter()
        .filter_map(|a| match a {
            GwAction::Log(l) => Some((l.level, l.text.clone())),
            _ => None,
        })
        .collect()
}

/// Drives a fresh connection up to HELLO; returns the HELLO actions.
fn connect_and_hello(m: &mut Machine, now: &mut i64, rand01: f64) -> Vec<GwAction> {
    let acts = m.on(GwEvent::Tick, *now, rand01);
    assert!(connect_url(&acts).is_some(), "{acts:?}");
    *now += 200;
    assert!(m.on(GwEvent::Connected, *now, rand01).is_empty());
    *now += 100;
    m.on(
        GwEvent::Hello {
            interval_ms: INTERVAL,
        },
        *now,
        rand01,
    )
}

fn ready_machine(now: &mut i64) -> Machine {
    let mut m = Machine::new(cfg(), enabled(), *now);
    let acts = connect_and_hello(&mut m, now, 0.5);
    assert!(has(&acts, |a| *a == GwAction::SendIdentify));
    *now += 500;
    m.on(ready(1), *now, 0.5);
    assert_eq!(m.phase(), Phase::Ready);
    m
}

#[test]
fn hello_without_session_identifies() {
    let mut now = T0;
    let mut m = Machine::new(cfg(), enabled(), now);
    assert_eq!(m.phase(), Phase::Disconnected { reconnect_at: now });
    let tick = m.on(GwEvent::Tick, now, 0.5);
    assert_eq!(connect_url(&tick).as_deref(), Some(DEFAULT_GATEWAY_URL));
    assert!(has(&tick, |a| *a == GwAction::PersistAttempts));
    assert!(logs(&tick).iter().any(|(l, t)| *l == Level::Info
        && t == "\u{1F50C} Gateway connecting to gateway.discord.gg (attempt 1)"));
    now += 300;
    m.on(GwEvent::Connected, now, 0.5);
    assert!(matches!(m.phase(), Phase::AwaitingHello { .. }));
    let hello = m.on(
        GwEvent::Hello {
            interval_ms: INTERVAL,
        },
        now,
        0.5,
    );
    assert_eq!(hello[0], GwAction::SendIdentify);
    assert!(has(&hello, |a| *a == GwAction::PersistIdentifyBucket));
    assert!(logs(&hello)
        .iter()
        .any(|(_, t)| t == "\u{1F194} Identifying (tokens left 9.0)"));
    assert!(matches!(m.phase(), Phase::Identifying { .. }));
    now += 400;
    let r = m.on(ready(1), now, 0.5);
    assert!(has(&r, |a| *a == GwAction::PersistSession));
    assert!(has(&r, |a| *a == GwAction::PersistAttempts));
    assert!(logs(&r).iter().any(|(l, t)| *l == Level::Info
        && t == "\u{2705} Logged in as GirlsBot (ID: 1200000000000000001)"));
    assert_eq!(m.phase(), Phase::Ready);
    assert_eq!(m.attempts(), 0);
    assert_eq!(m.bot_user_id(), Some("1200000000000000001"));
    assert!(m.has_resumable_session());
    assert!(m.is_healthy(now));
}

#[test]
fn hello_with_session_resumes_on_the_resume_url() {
    let mut now = T0;
    let mut m = Machine::new(cfg(), with_session(), now);
    let tick = m.on(GwEvent::Tick, now, 0.1);
    assert_eq!(
        connect_url(&tick).as_deref(),
        Some("wss://gateway-us-east1-c.discord.gg/?v=10&encoding=json")
    );
    now += 100;
    m.on(GwEvent::Connected, now, 0.1);
    let hello = m.on(
        GwEvent::Hello {
            interval_ms: INTERVAL,
        },
        now,
        0.1,
    );
    assert_eq!(
        hello,
        vec![GwAction::SendResume {
            session_id: "sess-1".to_owned(),
            seq: 41
        }]
    );
    assert!(matches!(m.phase(), Phase::Resuming { .. }));
    // No identify token is spent on a resume.
    assert_eq!(m.bucket().tokens, 10.0);
    let resumed = m.on(GwEvent::Resumed { s: Some(60) }, now + 300, 0.1);
    assert!(has(&resumed, |a| *a == GwAction::PersistSeq));
    assert!(logs(&resumed)
        .iter()
        .any(|(_, t)| t == "\u{1F501} Resumed gateway session"));
    assert_eq!(m.phase(), Phase::Ready);
    assert_eq!(m.seq(), Some(60));
}

#[test]
fn heartbeat_jitter_is_within_the_interval() {
    for rand01 in [0.0, 0.25, 0.5, 0.999_999_9, 1.0] {
        let mut now = T0;
        let mut m = Machine::new(cfg(), enabled(), now);
        connect_and_hello(&mut m, &mut now, rand01);
        // READY at the same instant: only the heartbeat and the watchdog remain.
        m.on(ready(1), now, rand01);
        let next = m.next_alarm(now, 0, 0).unwrap();
        let first_heartbeat = next - now;
        assert!(
            (0..INTERVAL as i64).contains(&first_heartbeat),
            "{rand01}: {first_heartbeat}"
        );
    }
}

#[test]
fn heartbeats_and_payloads() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    m.on(GwEvent::Dispatch { s: Some(7) }, now, 0.5);
    let at = m.next_alarm(now, 0, 0).unwrap();
    let acts = m.on(GwEvent::Tick, at, 0.5);
    assert!(has(&acts, |a| *a == GwAction::SendHeartbeat { seq: Some(7) }));
    m.on(GwEvent::HeartbeatAck, at + 80, 0.5);
    // Next heartbeat one interval later.
    let next = m.next_alarm(at + 80, 0, 0).unwrap();
    assert_eq!(next, at + INTERVAL as i64);
    assert_eq!(heartbeat_payload(Some(42)), r#"{"op":1,"d":42}"#);
    assert_eq!(heartbeat_payload(None), r#"{"op":1,"d":null}"#);
    assert_eq!(
        identify_payload("TOKEN"),
        r#"{"op":2,"d":{"token":"TOKEN","intents":37376,"properties":{"os":"linux","browser":"girls-discord-bot","device":"girls-discord-bot"}}}"#
    );
    assert_eq!(
        resume_payload("TOKEN", "sess", 1337),
        r#"{"op":6,"d":{"token":"TOKEN","session_id":"sess","seq":1337}}"#
    );
}

#[test]
fn zombie_connection_is_closed_and_resumed() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    let first = m.next_alarm(now, 0, 0).unwrap();
    let acts = m.on(GwEvent::Tick, first, 0.5);
    assert!(has(&acts, |a| matches!(a, GwAction::SendHeartbeat { .. })));
    // No ACK before the next heartbeat.
    let second = m.next_alarm(first, 0, 0).unwrap();
    let acts = m.on(GwEvent::Tick, second, 0.5);
    assert!(has(&acts, |a| *a == GwAction::Close { code: 4000 }));
    assert!(logs(&acts).iter().any(|(l, t)| *l == Level::Warn
        && t == "\u{1F493} Heartbeat ACK missing; zombie connection, reconnecting"));
    assert!(matches!(m.phase(), Phase::Disconnected { .. }));
    // The session is kept: the next connection resumes quickly.
    assert!(m.has_resumable_session());
    let Phase::Disconnected { reconnect_at } = m.phase() else {
        panic!()
    };
    assert!(reconnect_at - second <= 1_000);
}

#[test]
fn op1_heartbeats_immediately() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    m.on(GwEvent::Dispatch { s: Some(3) }, now, 0.5);
    assert_eq!(
        m.on(GwEvent::HeartbeatRequest, now + 10, 0.5),
        vec![GwAction::SendHeartbeat { seq: Some(3) }]
    );
}

#[test]
fn op7_and_op9_true_resume_after_backoff() {
    for ev in [
        GwEvent::Reconnect,
        GwEvent::InvalidSession { resumable: true },
    ] {
        let mut now = T0;
        let mut m = ready_machine(&mut now);
        let acts = m.on(ev.clone(), now, 0.0);
        assert!(
            has(&acts, |a| *a == GwAction::Close { code: 4000 }),
            "{ev:?}"
        );
        assert!(!has(&acts, |a| *a == GwAction::ClearSession));
        assert_eq!(m.phase(), Phase::Disconnected { reconnect_at: now });
        let tick = m.on(GwEvent::Tick, now, 0.0);
        assert_eq!(
            connect_url(&tick).as_deref(),
            Some("wss://gateway-us-east1-c.discord.gg/?v=10&encoding=json")
        );
    }
}

#[test]
fn op9_false_clears_the_session_and_identifies() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    let acts = m.on(GwEvent::InvalidSession { resumable: false }, now, 0.0);
    assert!(has(&acts, |a| *a == GwAction::ClearSession));
    assert!(has(&acts, |a| *a == GwAction::Close { code: 4000 }));
    assert!(!m.has_resumable_session());
    let Phase::Disconnected { reconnect_at } = m.phase() else {
        panic!()
    };
    let wait = reconnect_at - now;
    assert!((1_000..=5_000).contains(&wait), "{wait}");
    // Waits 1-5 s even with rand01 = 1.
    let mut m2 = ready_machine(&mut now);
    m2.on(GwEvent::InvalidSession { resumable: false }, now, 1.0);
    let Phase::Disconnected { reconnect_at } = m2.phase() else {
        panic!()
    };
    assert!((1_000..=5_000).contains(&(reconnect_at - now)));
    // The identify spacing (5.5 s since the last IDENTIFY) also applies.
    let tick = m.on(GwEvent::Tick, reconnect_at + 10_000, 0.0);
    assert_eq!(connect_url(&tick).as_deref(), Some(DEFAULT_GATEWAY_URL));
}

#[test]
fn close_codes() {
    assert_eq!(close_policy(Some(4004)), ClosePolicy::Fatal);
    for code in [4010, 4011, 4012, 4013, 4014] {
        assert_eq!(close_policy(Some(code)), ClosePolicy::Fatal);
    }
    assert_eq!(close_policy(Some(4007)), ClosePolicy::NewSession);
    assert_eq!(close_policy(Some(4009)), ClosePolicy::NewSession);
    for code in [
        Some(1000),
        Some(1001),
        Some(1006),
        Some(4000),
        Some(4001),
        Some(4002),
        Some(4003),
        Some(4005),
        Some(4008),
        None,
    ] {
        assert_eq!(close_policy(code), ClosePolicy::Resume, "{code:?}");
    }
}

#[test]
fn fatal_close_disables_until_start() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    let acts = m.on(
        GwEvent::Closed {
            code: Some(4014),
            reason: "Disallowed intent(s).".to_owned(),
        },
        now,
        0.5,
    );
    assert!(has(&acts, |a| *a == GwAction::SetFatal { code: 4014 }));
    assert!(logs(&acts).iter().any(|(l, t)| *l == Level::Error
        && t == "\u{1F6D1} Fatal gateway close 4014; gateway disabled until /admin/gateway/start"));
    assert!(logs(&acts)
        .iter()
        .any(|(l, t)| *l == Level::Warn
            && t == "\u{1F512} Gateway closed 4014 Disallowed intent(s)."));
    assert_eq!(m.phase(), Phase::Fatal { code: 4014 });
    assert_eq!(m.next_alarm(now, 0, 0), None);
    assert!(m
        .on(GwEvent::Tick, now + HOUR, 0.5)
        .iter()
        .all(|a| !matches!(a, GwAction::Connect { .. })));
    // A reset object keeps the fatal state.
    let persisted = Persisted {
        fatal_close_code: Some(4014),
        ..enabled()
    };
    let m2 = Machine::new(cfg(), persisted, now);
    assert_eq!(m2.phase(), Phase::Fatal { code: 4014 });
    // Admin start clears it.
    let acts = m.on(GwEvent::Start, now, 0.5);
    assert!(has(&acts, |a| *a == GwAction::PersistEnabled));
    assert_eq!(m.fatal_close_code(), None);
    assert_eq!(m.phase(), Phase::Disconnected { reconnect_at: now });
}

#[test]
fn identify_clearing_closes() {
    for code in [4007, 4009] {
        let mut now = T0;
        let mut m = ready_machine(&mut now);
        let acts = m.on(
            GwEvent::Closed {
                code: Some(code),
                reason: String::new(),
            },
            now,
            0.0,
        );
        assert!(has(&acts, |a| *a == GwAction::ClearSession), "{code}");
        assert!(!m.has_resumable_session());
        let tick = m.on(GwEvent::Tick, now + 10_000, 0.0);
        assert_eq!(connect_url(&tick).as_deref(), Some(DEFAULT_GATEWAY_URL));
    }
}

#[test]
fn abnormal_closure_resumes() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    m.on(GwEvent::Dispatch { s: Some(99) }, now, 0.0);
    let acts = m.on(
        GwEvent::Closed {
            code: Some(1006),
            reason: String::new(),
        },
        now,
        0.0,
    );
    assert!(!has(&acts, |a| *a == GwAction::ClearSession));
    assert!(m.has_resumable_session());
    let mut t = now;
    let hello = connect_and_hello(&mut m, &mut t, 0.0);
    assert_eq!(
        hello,
        vec![GwAction::SendResume {
            session_id: "sess-2".to_owned(),
            seq: 99
        }]
    );
    // A close without a code (socket error) also resumes.
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    m.on(
        GwEvent::Closed {
            code: None,
            reason: "error".to_owned(),
        },
        now,
        0.0,
    );
    assert!(m.has_resumable_session());
}

#[test]
fn backoff_sequence_and_cap() {
    let expected = [
        0, 0, 0, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000, 300_000, 300_000,
    ];
    for (n, want) in expected.iter().enumerate() {
        assert_eq!(backoff_ms(n as u32, 0.0), *want, "n={n}");
        assert_eq!(backoff_ms(n as u32, 0.999), want + 999, "n={n}");
    }
    assert_eq!(backoff_ms(u32::MAX, 0.0), 300_000);
    assert_eq!(backoff_ms(5, f64::NAN), 16_000);
}

#[test]
fn bucket_refill_and_spacing() {
    let mut b = IdentifyBucket::default();
    let mut now = 1_000_000_000;
    b.refill(now);
    assert_eq!(b.tokens, 10.0);
    for _ in 0..10 {
        assert!(b.available(now));
        b.take(now);
        assert!(!b.available(now + 5_499));
        now += 5_500;
        b.refill(now);
    }
    assert!(b.tokens < 1.0);
    assert!(!b.available(now));
    let at = b.next_available_at(now);
    assert!(at > now && at <= now + 600_000);
    b.refill(at);
    assert!(b.available(at));
    // Capacity is capped at 10.
    let mut b = IdentifyBucket {
        tokens: 3.0,
        tokens_at: 0,
        last_identify_at: 0,
    };
    b.refill(100 * 600_000);
    assert_eq!(b.tokens, 10.0);
    // Spacing alone.
    let b = IdentifyBucket {
        tokens: 5.0,
        tokens_at: 10_000,
        last_identify_at: 10_000,
    };
    assert_eq!(b.next_available_at(12_000), 15_500);
}

#[derive(Clone, Copy, Debug)]
enum Loop {
    Reconnect,
    InvalidResumable,
    InvalidNew,
}

/// Simulates a server that answers every RESUME / IDENTIFY with the given opcode, for `hours`.
/// Returns connects per hour and identifies in the first 24 h.
fn storm(kind: Loop, rand_seed: u64, hours: i64) -> (Vec<u32>, u32) {
    let mut rng = rand_seed;
    let mut rand = move || {
        rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut now: i64 = T0;
    let mut m = Machine::new(cfg(), with_session(), now);
    let mut per_hour = vec![0u32; hours as usize];
    let mut identifies_24h = 0u32;
    while now < T0 + hours * HOUR {
        let at = m
            .next_alarm(now, 0, 0)
            .expect("enabled gateway always has an alarm");
        assert!(at - now <= 60_000, "watchdog cap");
        now = at.max(now);
        let acts = m.on(GwEvent::Tick, now, rand());
        if connect_url(&acts).is_none() {
            continue;
        }
        if let Some(slot) = per_hour.get_mut(((now - T0) / HOUR) as usize) {
            *slot += 1;
        }
        now += 250;
        m.on(GwEvent::Connected, now, rand());
        now += 100;
        let hello = m.on(
            GwEvent::Hello {
                interval_ms: INTERVAL,
            },
            now,
            rand(),
        );
        if hello.contains(&GwAction::SendIdentify) && now < T0 + 24 * HOUR {
            identifies_24h += 1;
        }
        if !hello
            .iter()
            .any(|a| matches!(a, GwAction::SendIdentify | GwAction::SendResume { .. }))
        {
            continue; // budget empty: closed at HELLO
        }
        now += 300;
        let ev = match kind {
            Loop::Reconnect => GwEvent::Reconnect,
            Loop::InvalidResumable => GwEvent::InvalidSession { resumable: true },
            Loop::InvalidNew => GwEvent::InvalidSession { resumable: false },
        };
        let acts = m.on(ev, now, rand());
        assert!(acts.contains(&GwAction::Close { code: 4000 }));
    }
    (per_hour, identifies_24h)
}

#[test]
fn reconnect_storms_are_bounded() {
    for kind in [Loop::Reconnect, Loop::InvalidResumable, Loop::InvalidNew] {
        for seed in [1, 7, 42, 0xDEAD_BEEF] {
            let (per_hour, identifies) = storm(kind, seed, 30);
            assert!(
                per_hour[0] <= 25,
                "{kind:?} seed {seed}: first hour {}",
                per_hour[0]
            );
            for (h, n) in per_hour.iter().enumerate().skip(1) {
                assert!(*n <= 13, "{kind:?} seed {seed}: hour {h} had {n} connects");
            }
            assert!(
                identifies <= 154,
                "{kind:?} seed {seed}: {identifies} identifies"
            );
            assert!(
                per_hour.iter().all(|n| *n >= 1),
                "{kind:?} keeps trying every hour"
            );
        }
    }
}

#[test]
fn identify_storm_uses_the_bucket() {
    let (_per_hour, identifies) = storm(Loop::InvalidNew, 3, 24);
    // 10 tokens + one per 10 minutes over 24 h.
    assert!(identifies >= 100, "{identifies}");
    assert!(identifies <= 154, "{identifies}");
}

#[test]
fn empty_bucket_waits_for_a_token() {
    let mut now = T0;
    let p = Persisted {
        bucket: IdentifyBucket {
            tokens: 0.5,
            tokens_at: T0,
            last_identify_at: 0,
        },
        ..enabled()
    };
    let mut m = Machine::new(cfg(), p, now);
    let acts = m.on(GwEvent::Tick, now, 0.0);
    assert!(connect_url(&acts).is_none());
    assert!(logs(&acts)
        .iter()
        .any(|(l, t)| *l == Level::Warn
            && t == "\u{23F3} Identify budget empty; next identify in 300s"));
    assert_eq!(
        m.phase(),
        Phase::Disconnected {
            reconnect_at: T0 + 300_000
        }
    );
    // The waiting log is not repeated at each watchdog tick.
    now += 60_000;
    let acts = m.on(GwEvent::Tick, now, 0.0);
    assert!(logs(&acts).is_empty());
    let acts = m.on(GwEvent::Tick, T0 + 300_000, 0.0);
    assert!(connect_url(&acts).is_some());
}

#[test]
fn next_alarm_watchdog_and_outbox() {
    let mut now = T0;
    let m = ready_machine(&mut now);
    let next = m.next_alarm(now, 0, 0).unwrap();
    assert!(next - now < INTERVAL as i64);
    // Disconnected with a long backoff: never more than 60 s away.
    let mut p = with_session();
    p.attempts_since_ready = 12;
    let mut m = Machine::new(cfg(), p, T0);
    let mut t = T0;
    let acts = m.on(GwEvent::Tick, t, 0.0);
    assert!(connect_url(&acts).is_some());
    t += 100;
    m.on(GwEvent::ConnectFailed, t, 0.0);
    let Phase::Disconnected { reconnect_at } = m.phase() else {
        panic!()
    };
    assert_eq!(reconnect_at - t, 300_000);
    assert_eq!(m.next_alarm(t, 0, 0), Some(t + 60_000));
    // Pending outbox rows bring the alarm forward (but not before their retry time).
    assert_eq!(m.next_alarm(t, 3, t + 5_000), Some(t + 5_000));
    assert_eq!(m.next_alarm(t, 3, 0), Some(t));
}

#[test]
fn no_alarm_when_disabled_and_outbox_empty() {
    let m = Machine::new(cfg(), Persisted::default(), 0);
    assert_eq!(m.phase(), Phase::Disabled);
    assert_eq!(m.next_alarm(0, 0, 0), None);
    assert_eq!(m.next_alarm(0, 2, 10_000), Some(10_000));
    // Kill switch off or not the primary object: no connection, no watchdog.
    let mut off = cfg();
    off.kill_switch_on = false;
    let mut m = Machine::new(off, enabled(), 0);
    assert_eq!(m.next_alarm(0, 0, 0), None);
    assert!(connect_url(&m.on(GwEvent::Tick, 0, 0.0)).is_none());
    let mut not_primary = cfg();
    not_primary.primary = false;
    let mut m = Machine::new(not_primary, enabled(), 0);
    assert_eq!(m.next_alarm(0, 0, 0), None);
    assert!(connect_url(&m.on(GwEvent::Tick, 0, 0.0)).is_none());
    assert!(!m.needs_connection());
}

#[test]
fn deadlines() {
    // AwaitingHello: 20 s.
    let mut now = T0;
    let mut m = Machine::new(cfg(), enabled(), now);
    m.on(GwEvent::Tick, now, 0.0);
    now += 100;
    m.on(GwEvent::Connected, now, 0.0);
    assert_eq!(m.next_alarm(now, 0, 0), Some(now + 20_000));
    assert!(m.on(GwEvent::Tick, now + 19_999, 0.0).is_empty());
    let acts = m.on(GwEvent::Tick, now + 20_000, 0.0);
    assert!(has(&acts, |a| *a == GwAction::Close { code: 4000 }));
    assert!(matches!(m.phase(), Phase::Disconnected { .. }));

    // Identifying: 30 s without READY.
    let mut now = T0;
    let mut m = Machine::new(cfg(), enabled(), now);
    connect_and_hello(&mut m, &mut now, 0.0);
    assert!(matches!(m.phase(), Phase::Identifying { .. }));
    let acts = m.on(GwEvent::Tick, now + 30_000, 0.0);
    assert!(has(&acts, |a| *a == GwAction::Close { code: 4000 }));

    // Resuming: 30 s without RESUMED.
    let mut now = T0;
    let mut m = Machine::new(cfg(), with_session(), now);
    connect_and_hello(&mut m, &mut now, 0.99);
    assert!(matches!(m.phase(), Phase::Resuming { .. }));
    let acts = m.on(GwEvent::Tick, now + 30_000, 0.99);
    assert!(has(&acts, |a| *a == GwAction::Close { code: 4000 }));

    // A lost connect result.
    let mut m = Machine::new(cfg(), enabled(), T0);
    m.on(GwEvent::Tick, T0, 0.0);
    assert!(matches!(m.phase(), Phase::Connecting { .. }));
    m.on(GwEvent::Tick, T0 + 15_000, 0.0);
    assert!(matches!(m.phase(), Phase::Disconnected { .. }));
}

#[test]
fn seq_is_persisted_at_most_once_a_minute() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    m.on(GwEvent::Dispatch { s: Some(5) }, now, 0.5);
    let acts = m.on(GwEvent::Tick, now + 1_000, 0.5);
    assert!(!has(&acts, |a| *a == GwAction::PersistSeq));
    let acts = m.on(GwEvent::Tick, now + 60_000, 0.5);
    assert!(has(&acts, |a| *a == GwAction::PersistSeq));
    let acts = m.on(GwEvent::Tick, now + 130_000, 0.5);
    assert!(
        !has(&acts, |a| *a == GwAction::PersistSeq),
        "unchanged seq is not rewritten"
    );
}

#[test]
fn stop_closes_with_1000_and_disables() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    let acts = m.on(GwEvent::Stop, now, 0.5);
    assert!(has(&acts, |a| *a == GwAction::Close { code: 1000 }));
    assert!(has(&acts, |a| *a == GwAction::ClearSession));
    assert!(has(&acts, |a| *a == GwAction::PersistEnabled));
    assert_eq!(m.phase(), Phase::Disabled);
    assert_eq!(m.next_alarm(now, 0, 0), None);
    assert!(!m.is_healthy(now));
    // A connect that completes after the stop is closed at once.
    let mut m = Machine::new(cfg(), enabled(), T0);
    m.on(GwEvent::Tick, T0, 0.0);
    m.on(GwEvent::Stop, T0 + 10, 0.0);
    assert_eq!(
        m.on(GwEvent::Connected, T0 + 20, 0.0),
        vec![GwAction::Close { code: 1000 }]
    );
}

#[test]
fn stale_events_are_ignored() {
    let mut m = Machine::new(cfg(), enabled(), 0);
    assert!(m
        .on(
            GwEvent::Closed {
                code: Some(4000),
                reason: String::new()
            },
            0,
            0.0
        )
        .is_empty());
    assert!(m
        .on(
            GwEvent::Hello {
                interval_ms: INTERVAL
            },
            0,
            0.0
        )
        .is_empty());
    assert!(m.on(GwEvent::Reconnect, 0, 0.0).is_empty());
    assert!(m.on(GwEvent::HeartbeatRequest, 0, 0.0).is_empty());
}

#[test]
fn foreign_resume_url_is_not_used() {
    let mut now = T0;
    let mut m = Machine::new(cfg(), enabled(), now);
    connect_and_hello(&mut m, &mut now, 0.5);
    let acts = m.on(
        GwEvent::Ready {
            s: Some(1),
            session_id: "s".to_owned(),
            resume_url: "wss://evil.example".to_owned(),
            user_id: "1".to_owned(),
            user_name: "b".to_owned(),
        },
        now,
        0.5,
    );
    assert!(logs(&acts).iter().any(|(l, _)| *l == Level::Error));
    assert!(!m.has_resumable_session());
    m.on(
        GwEvent::Closed {
            code: Some(1006),
            reason: String::new(),
        },
        now,
        0.0,
    );
    let tick = m.on(GwEvent::Tick, now + 10_000, 0.0);
    assert_eq!(connect_url(&tick).as_deref(), Some(DEFAULT_GATEWAY_URL));
}

#[test]
fn resume_url_normalisation() {
    assert_eq!(
        normalize_resume_url("wss://gateway-us-east1-c.discord.gg"),
        "wss://gateway-us-east1-c.discord.gg/?v=10&encoding=json"
    );
    assert_eq!(
        normalize_resume_url("wss://gateway-us-east1-b.discord.gg/"),
        "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json"
    );
    assert_eq!(
        normalize_resume_url("wss://g.discord.gg/?v=9"),
        "wss://g.discord.gg/?v=10&encoding=json"
    );
}

#[test]
fn health_needs_a_recent_ack() {
    let mut now = T0;
    let mut m = ready_machine(&mut now);
    assert!(m.is_healthy(now));
    assert!(m.is_healthy(now + 2 * INTERVAL as i64 - 1));
    assert!(!m.is_healthy(now + 2 * INTERVAL as i64));
    m.on(GwEvent::HeartbeatAck, now + 50_000, 0.5);
    assert!(m.is_healthy(now + 100_000));
    let status = m.status(now + 100_000);
    assert_eq!(status.phase, "ready");
    assert!(status.healthy);
}
