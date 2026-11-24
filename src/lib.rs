//! girls-discord-bot Worker: Discord voice-message transcription on Cloudflare Workers.
//!
//! Every decision lives in the pure `girls-core` crate; this crate only moves data between the
//! `worker` APIs and those functions. Entrypoints: `fetch` (interactions, `/healthz`, admin), `queue`
//! (the transcription consumer), `scheduled` (the cron watchdog) and the `Gateway` Durable Object.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

pub use girls_core;

pub mod consumer;
pub mod crypto;
pub mod discord;
pub mod env;
pub mod gateway_do;
pub mod gateway_sql;
pub mod http;
pub mod interactions;
pub mod log;
pub mod media;
pub mod net;
pub mod openai;
pub mod panic_abort;
pub mod time;
pub mod upload;
pub mod wai;

pub use gateway_do::Gateway;

use girls_core::caps::iso_utc;
use girls_core::config::alert_webhook_allowed;
use girls_core::health::{alert_sent_log, alert_since, alert_when_do_unreachable, KickAnswer};
use girls_core::payloads::alert;
use wasm_bindgen::JsValue;
use worker::{
    event, Context, Env, MessageBatch, Method, Request, Response, Result, ScheduleContext,
    ScheduledEvent,
};

/// Timeout of the cron's `/kick`.
const KICK_TIMEOUT_MS: u64 = 10_000;

#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    http::handle(req, env, ctx).await
}

#[event(queue)]
async fn queue(batch: MessageBatch<String>, env: Env, _ctx: Context) -> Result<()> {
    consumer::handle_batch(&batch, &env).await;
    Ok(())
}

#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    cron(&event, &env).await;
}

/// F8: `/kick` the gateway object (it re-arms its alarm when needed) and post the optional alert.
async fn cron(event: &ScheduledEvent, env: &Env) {
    let cfg = env::config(env);
    let webhook = env::secret(env, "ALERT_WEBHOOK_URL").filter(|url| {
        // A local webhook (tools/fake_apis.py) is accepted only with DEV_ALLOW_OVERRIDES.
        let ok =
            alert_webhook_allowed(url) || (cfg.dev_allow_overrides && media::dev_local_url(url));
        if !ok {
            log::error("\u{1F6D1} ALERT_WEBHOOK_URL is not a Discord webhook URL; ignored");
        }
        ok
    });
    let now = time::now_ms();
    let answer = gateway_do::call(env, Method::Post, "/kick", None, KICK_TIMEOUT_MS).await;
    let kick = match &answer {
        Ok((200, body)) => serde_json::from_str::<KickAnswer>(body).ok(),
        _ => None,
    };
    match kick {
        Some(k) => {
            if k.alert {
                let reason = k.reason.unwrap_or_else(|| format!("phase {}", k.phase));
                let since = alert_since(k.since.unwrap_or(now));
                if let Some(url) = &webhook {
                    post_alert(url, &reason, &since).await;
                } else {
                    log::warn(format!(
                        "\u{1F6D1} Gateway unhealthy ({reason}) since {since}; no ALERT_WEBHOOK_URL set"
                    ));
                }
            }
        }
        None => {
            let detail = match answer {
                Ok((status, _)) => format!("HTTP {status}"),
                Err(e) => e,
            };
            log::error(format!(
                "\u{1F6D1} Gateway object unreachable from the cron: {detail}"
            ));
            if alert_when_do_unreachable(event.schedule() as i64) {
                if let Some(url) = &webhook {
                    post_alert(url, "gateway object unreachable", &iso_utc(now)).await;
                }
            }
        }
    }
}

async fn post_alert(url: &str, reason: &str, since: &str) {
    let body = alert(reason, since);
    let headers = [("Content-Type", "application/json")];
    let sent = net::fetch(
        net::Req {
            method: "POST",
            url,
            headers: &headers,
            body: Some(JsValue::from_str(&body)),
            timeout_ms: 10_000,
        },
        &net::Budget::default(),
    )
    .await;
    match sent {
        Ok(r) if (200..300).contains(&r.status()) => log::info(alert_sent_log(reason)),
        Ok(r) => log::error(format!(
            "\u{1F6D1} Alert webhook answered HTTP {}",
            r.status()
        )),
        Err(e) => log::error(format!("\u{1F6D1} Alert webhook failed: {e}")),
    }
}
