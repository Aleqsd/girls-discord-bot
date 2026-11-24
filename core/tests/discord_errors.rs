//! Discord error classification and pacing (§9.6 row `discord_errors`).

use girls_core::discord_errors::*;
use girls_core::outcome::{classify_post, PostBudget, PostStep};

fn none() -> RateLimitHeaders {
    RateLimitHeaders::default()
}

#[test]
fn json_429() {
    let body = r#"{"message":"You are being rate limited.","retry_after":64.57,"global":false}"#;
    assert_eq!(
        classify_discord(429, body, &none()),
        DiscordFailure::RateLimited {
            retry_after_s: 64.57
        }
    );
    // Falls back to the Retry-After header when the body has no retry_after.
    let headers = RateLimitHeaders {
        retry_after_s: Some(3.0),
        ..none()
    };
    assert_eq!(
        classify_discord(
            429,
            r#"{"message":"You are being rate limited.","code":0}"#,
            &headers
        ),
        DiscordFailure::RateLimited { retry_after_s: 3.0 }
    );
}

#[test]
fn non_json_429_backs_off_60_s() {
    assert_eq!(
        classify_discord(429, "error code: 1015", &none()),
        DiscordFailure::RateLimitedNoJson
    );
    assert_eq!(NON_JSON_429_BACKOFF_S, 60.0);
    let r = post_response(429, "error code: 1015", &none());
    let step = classify_post(
        &r,
        &PostBudget {
            now_ms: 0,
            deadline_ms: 120_000,
            waits_used: 0,
            retry_used: false,
        },
    );
    assert_eq!(step, PostStep::Defer { delay_s: 60 });
}

#[test]
fn terminal_codes() {
    for (status, code) in [
        (403, 50001),
        (403, 50013),
        (400, 160002),
        (404, 10008),
        (400, 50035),
        (404, 10003),
    ] {
        let body = format!(r#"{{"message":"x","code":{code}}}"#);
        assert_eq!(
            classify_discord(status, &body, &none()),
            DiscordFailure::Terminal {
                status,
                code: Some(code)
            },
            "{status} {code}"
        );
    }
    // A 4xx without a JSON body is terminal too.
    assert_eq!(
        classify_discord(403, "<html>", &none()),
        DiscordFailure::Terminal {
            status: 403,
            code: None
        }
    );
    assert!(is_forbidden_channel(403, Some(50013)));
    assert!(is_forbidden_channel(403, None));
    assert!(is_forbidden_channel(404, Some(10003)));
    assert!(!is_forbidden_channel(404, Some(10008)));
}

#[test]
fn transient_and_token() {
    for status in [500, 502, 503, 504] {
        assert_eq!(
            classify_discord(status, "", &none()),
            DiscordFailure::Transient { status }
        );
    }
    assert_eq!(
        classify_discord(401, r#"{"message":"401: Unauthorized","code":0}"#, &none()),
        DiscordFailure::TokenRejected
    );
}

#[test]
fn interaction_webhook_codes() {
    assert_eq!(
        classify_discord(
            404,
            r#"{"message":"Unknown interaction","code":10062}"#,
            &none()
        ),
        DiscordFailure::UnknownInteraction
    );
    assert_eq!(
        classify_discord(
            401,
            r#"{"message":"Invalid Webhook Token","code":50027}"#,
            &none()
        ),
        DiscordFailure::TokenRejected
    );
    assert_eq!(
        classify_discord(
            404,
            r#"{"message":"Invalid Webhook Token","code":50027}"#,
            &none()
        ),
        DiscordFailure::InvalidWebhookToken
    );
}

#[test]
fn pacing_from_headers() {
    let lookup = |name: &str| -> Option<String> {
        match name {
            "x-ratelimit-remaining" => Some("0".to_owned()),
            "x-ratelimit-reset-after" => Some("1.234".to_owned()),
            "x-ratelimit-scope" => Some("user".to_owned()),
            "x-ratelimit-global" => Some("false".to_owned()),
            _ => None,
        }
    };
    let h = RateLimitHeaders::from_lookup(lookup);
    assert_eq!(h.remaining, Some(0));
    assert_eq!(h.reset_after_s, Some(1.234));
    assert_eq!(h.scope.as_deref(), Some("user"));
    assert!(!h.global);
    assert_eq!(pacing_delay_ms(&h), Some(1_234));
    assert_eq!(
        pacing_delay_ms(&RateLimitHeaders {
            remaining: Some(3),
            ..h.clone()
        }),
        None
    );
    assert_eq!(pacing_delay_ms(&none()), None);
    assert_eq!(
        pacing_delay_ms(&RateLimitHeaders {
            remaining: Some(0),
            reset_after_s: Some(-1.0),
            ..none()
        }),
        None
    );
}

#[test]
fn error_body_parsing() {
    assert_eq!(
        parse_error_body(
            400,
            r#"{"code":50035,"errors":{},"message":"Invalid Form Body"}"#
        ),
        DiscordError {
            status: 400,
            code: Some(50035),
            retry_after_s: None,
            json: true
        }
    );
    assert_eq!(
        parse_error_body(400, r#"{"code":"50035"}"#).code,
        Some(50035)
    );
    assert!(!parse_error_body(502, "Bad Gateway").json);
    let r = post_response(
        429,
        r#"{"retry_after":2.5,"global":false,"message":"x"}"#,
        &none(),
    );
    assert_eq!(
        (r.status, r.retry_after_s, r.json),
        (Some(429), Some(2.5), true)
    );
}
