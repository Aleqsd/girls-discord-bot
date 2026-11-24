//! Health surfaces (§9.6 row `health`).

use girls_core::health::*;

#[test]
fn healthz_like_aiohttp() {
    let get = healthz_response("GET", "/healthz");
    assert_eq!(get.status, 200);
    assert_eq!(get.content_type, "application/json; charset=utf-8");
    assert_eq!(get.body, r#"{"status": "ok"}"#);
    assert_eq!(get.body.len(), 16);
    assert_eq!(get.allow, None);

    let head = healthz_response("HEAD", "/healthz");
    assert_eq!(
        (head.status, head.content_type, head.body),
        (200, "application/json; charset=utf-8", "")
    );

    let post = healthz_response("POST", "/healthz");
    assert_eq!(post.status, 405);
    assert_eq!(post.allow, Some("GET,HEAD"));
    assert_eq!(post.content_type, "text/plain; charset=utf-8");
    assert_eq!(post.body, "405: Method Not Allowed");
    assert_eq!(healthz_response("PUT", "/healthz").status, 405);

    for path in ["/health", "/healthz/", "/", "/HEALTHZ"] {
        let r = healthz_response("GET", path);
        assert_eq!(
            (r.status, r.content_type, r.body),
            (404, "text/plain; charset=utf-8", "404: Not Found"),
            "{path}"
        );
    }
}

#[test]
fn gateway_health_predicate() {
    let now = 1_000_000;
    assert!(gateway_healthy(
        true,
        true,
        Some(now - 1_000),
        Some(41_250),
        now
    ));
    assert!(gateway_healthy(
        true,
        true,
        Some(now - 82_499),
        Some(41_250),
        now
    ));
    assert!(!gateway_healthy(
        true,
        true,
        Some(now - 82_500),
        Some(41_250),
        now
    ));
    assert!(!gateway_healthy(false, true, Some(now), Some(41_250), now));
    assert!(!gateway_healthy(true, false, Some(now), Some(41_250), now));
    assert!(!gateway_healthy(true, true, None, Some(41_250), now));
    assert!(!gateway_healthy(true, true, Some(now), None, now));
}

fn kick(enabled: bool, healthy: bool, fatal: Option<u16>, now: i64) -> KickInput {
    KickInput {
        enabled,
        healthy,
        fatal_close_code: fatal,
        phase: if healthy { "ready" } else { "disconnected" }.to_owned(),
        since_hint: None,
        now_ms: now,
    }
}

const KICK: i64 = 15 * 60_000;

#[test]
fn alert_after_two_unhealthy_kicks() {
    let mut s = AlertState::default();
    let d1 = decide_kick(&s, &kick(true, false, None, 0));
    assert!(!d1.alert);
    s = d1.state;
    let d2 = decide_kick(&s, &kick(true, false, None, KICK));
    assert!(d2.alert);
    assert_eq!(d2.reason.as_deref(), Some("phase disconnected"));
    assert_eq!(d2.since_ms, Some(0));
    s = d2.state;
    // Not again within 6 h; again exactly 6 h after the first alert.
    let mut t = 2 * KICK;
    while t <= ALERT_BACKOFF_MS + KICK {
        let d = decide_kick(&s, &kick(true, false, None, t));
        assert_eq!(d.alert, t >= KICK + ALERT_BACKOFF_MS, "t={t}");
        s = d.state;
        t += KICK;
    }
    // Recovery resets the streak.
    let d = decide_kick(&s, &kick(true, true, None, t));
    assert!(!d.alert);
    assert_eq!(d.state.unhealthy_kicks, 0);
    assert_eq!(d.state.unhealthy_since, None);
}

#[test]
fn fatal_close_alerts_at_once() {
    let d = decide_kick(&AlertState::default(), &kick(true, false, Some(4004), 0));
    assert!(d.alert);
    assert_eq!(d.reason.as_deref(), Some("fatal close 4004"));
    // Backed off for 6 h.
    let d2 = decide_kick(&d.state, &kick(true, false, Some(4004), KICK));
    assert!(!d2.alert);
    let d3 = decide_kick(&d2.state, &kick(true, false, Some(4004), ALERT_BACKOFF_MS));
    assert!(d3.alert);
}

#[test]
fn admin_stop_never_alerts() {
    let mut s = AlertState::default();
    for i in 0..10 {
        let d = decide_kick(&s, &kick(false, false, None, i * KICK));
        assert!(!d.alert);
        s = d.state;
    }
    let d = decide_kick(&s, &kick(false, false, Some(4014), 11 * KICK));
    assert!(!d.alert);
}

#[test]
fn unreachable_do_alerts_hourly() {
    assert!(alert_when_do_unreachable(1_795_478_400_000));
    assert!(!alert_when_do_unreachable(1_795_478_400_000 + KICK));
    assert!(alert_when_do_unreachable(1_795_478_400_000 + 4 * KICK));
    assert_eq!(alert_since(1_795_478_400_000), "2026-11-24T00:00:00Z");
    assert_eq!(
        alert_sent_log("phase disconnected"),
        "\u{1F4E3} Gateway alert sent (phase disconnected)"
    );
}

#[test]
fn admin_bearer_auth() {
    assert_eq!(admin_auth(Some("Bearer s3cret"), None), AdminAuth::Disabled);
    assert_eq!(admin_auth(Some("Bearer "), Some("")), AdminAuth::Disabled);
    assert_eq!(
        admin_auth(Some("Bearer s3cret"), Some("s3cret")),
        AdminAuth::Authorized
    );
    assert_eq!(
        admin_auth(Some("Bearer s3creT"), Some("s3cret")),
        AdminAuth::Unauthorized
    );
    assert_eq!(
        admin_auth(Some("Bearer s3cret2"), Some("s3cret")),
        AdminAuth::Unauthorized
    );
    assert_eq!(
        admin_auth(Some("bearer s3cret"), Some("s3cret")),
        AdminAuth::Unauthorized
    );
    assert_eq!(
        admin_auth(Some("s3cret"), Some("s3cret")),
        AdminAuth::Unauthorized
    );
    assert_eq!(admin_auth(None, Some("s3cret")), AdminAuth::Unauthorized);
    assert!(constant_time_eq(b"", b""));
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));
}

#[test]
fn healthcheck_reflects_shadow_mode() {
    // S2 only for a healthy, live gateway; shadow mode posts nothing, so /healthcheck answers N7.
    assert!(healthcheck_healthy(true, true));
    assert!(!healthcheck_healthy(true, false));
    assert!(!healthcheck_healthy(false, true));
    assert!(!healthcheck_healthy(false, false));
}
