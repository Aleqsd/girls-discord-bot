//! `POST /interactions` (design F4–F6): header checks before the body, a streamed 1 MiB cap,
//! Ed25519 verification over `timestamp ‖ raw body` before any parsing, then PING, `/healthcheck`
//! (inline, reflects the gateway) and the `Transcrire` message command (claim → deferred answer).

use futures_util::StreamExt;
use girls_core::claims::{direct_lease, ClaimRequest, ClaimResponse};
use girls_core::config::Config;
use girls_core::health::HealthAnswer;
use girls_core::hex::{hex_decode_array, signed_message};
use girls_core::interaction::{
    check_signature_headers, claim_response, content_length_too_large, ephemeral_response,
    healthcheck_response, no_audio_response, parse_interaction, transcrire_log, transcrire_plan,
    unknown_command_response, InteractionKind, TranscrirePlan, DEFERRED_EPHEMERAL, MAX_BODY_BYTES,
    PONG,
};
use girls_core::jobs::{wrap_work, Ctx, Job};
use girls_core::outcome::CLAIM_STORE_UNAVAILABLE_LOG;
use girls_core::strings::S6_GENERIC_ERROR;
use worker::{Context, Env, MessageBuilder, Method, QueueContentType, Request, Response, Result};

use crate::crypto;
use crate::gateway_do;
use crate::http::{json, static_response};
use crate::log;
use crate::time::now_ms;

/// `/healthcheck` asks the gateway object, raced against 1 s (N7 on timeout).
const HEALTH_TIMEOUT_MS: u64 = 1_000;
/// Transcrire claims are raced against 1.5 s (direct enqueue on timeout).
const CLAIM_TIMEOUT_MS: u64 = 1_500;

fn unauthorized() -> Result<Response> {
    static_response(girls_core::health::StaticResponse {
        status: 401,
        content_type: "text/plain; charset=utf-8",
        body: "invalid request signature",
        allow: None,
    })
}

fn too_large() -> Result<Response> {
    static_response(girls_core::health::StaticResponse {
        status: 413,
        content_type: "text/plain; charset=utf-8",
        body: "413: Payload Too Large",
        allow: None,
    })
}

fn bad_request() -> Result<Response> {
    static_response(girls_core::health::StaticResponse {
        status: 400,
        content_type: "text/plain; charset=utf-8",
        body: "400: Bad Request",
        allow: None,
    })
}

/// Reads the body as a stream with a byte counter (chunked bodies carry no length); `None` above
/// `MAX_BODY_BYTES`.
async fn read_capped(req: &mut Request) -> Result<Option<Vec<u8>>> {
    let max = usize::try_from(MAX_BODY_BYTES).unwrap_or(usize::MAX);
    let Ok(mut stream) = req.stream() else {
        return Ok(Some(Vec::new()));
    };
    let mut body = Vec::with_capacity(4096);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len().saturating_add(chunk.len()) > max {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// `POST /interactions`.
pub async fn handle(mut req: Request, env: &Env, cfg: &Config, _ctx: &Context) -> Result<Response> {
    // F6: header checks before the body is read.
    let signature = req.headers().get("X-Signature-Ed25519")?;
    let timestamp = req.headers().get("X-Signature-Timestamp")?;
    let Some(signature) = check_signature_headers(signature.as_deref(), timestamp.as_deref())
    else {
        return unauthorized();
    };
    let timestamp = timestamp.unwrap_or_default();
    if content_length_too_large(req.headers().get("Content-Length")?.as_deref()) {
        return too_large();
    }
    let Some(body) = read_capped(&mut req).await? else {
        return too_large();
    };
    let Some(public_key) = hex_decode_array::<32>(&cfg.public_key) else {
        log::error(
            "\u{1F6D1} DISCORD_PUBLIC_KEY is missing or invalid; every interaction is refused",
        );
        return unauthorized();
    };
    let valid = crypto::verify_ed25519(&public_key, &signature, &signed_message(&timestamp, &body))
        .await
        .unwrap_or(false);
    if !valid {
        return unauthorized();
    }
    let Ok(text) = std::str::from_utf8(&body) else {
        return bad_request();
    };
    let Ok(interaction) = parse_interaction(text) else {
        return bad_request();
    };
    match interaction.route() {
        InteractionKind::Ping => json(200, PONG.to_owned()),
        InteractionKind::Healthcheck => {
            let healthy = gateway_do::call(env, Method::Get, "/health", None, HEALTH_TIMEOUT_MS)
                .await
                .ok()
                .filter(|(status, _)| *status == 200)
                .and_then(|(_, body)| serde_json::from_str::<HealthAnswer>(&body).ok())
                .map(|a| a.healthy);
            json(200, healthcheck_response(healthy))
        }
        InteractionKind::Transcrire => {
            match transcrire_plan(&interaction, cfg.max_audio_bytes, now_ms()) {
                TranscrirePlan::NoAudio => json(200, no_audio_response()),
                TranscrirePlan::AllOversized { content } => json(200, ephemeral_response(&content)),
                TranscrirePlan::Claim { job } => {
                    log::info(transcrire_log(&interaction.id, &job.message_id));
                    claim(env, *job).await
                }
            }
        }
        InteractionKind::Unknown => json(200, unknown_command_response()),
    }
}

/// F5 step 5: DO `/claim`; when the store does not answer in time, enqueue directly (`unclaimed`).
///
/// The timed-out `/claim` cannot be cancelled and may still be processed: the direct copy gets its
/// own lease (`{interaction id}:direct`), so whichever of the two claims second stands down instead
/// of both running (`decide_progress`, `decide_claim`).
async fn claim(env: &Env, job: Job) -> Result<Response> {
    let body = serde_json::to_string(&ClaimRequest { job: job.clone() }).unwrap_or_default();
    let answer = gateway_do::call(env, Method::Post, "/claim", Some(body), CLAIM_TIMEOUT_MS)
        .await
        .ok()
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, body)| serde_json::from_str::<ClaimResponse>(&body).ok());
    if let Some(answer) = answer {
        return json(200, claim_response(&answer));
    }
    let mut job = job;
    job.unclaimed = true;
    job.lease = direct_lease(&job.lease);
    // No DO snapshot: the consumer counts all of its isolate's spend of the day against the caps.
    let ctx = Ctx::default();
    let message = MessageBuilder::new(wrap_work(&ctx, &job.to_json()))
        .content_type(QueueContentType::Text)
        .build();
    let sent = match env.queue("JOBS") {
        Ok(queue) => queue.send(message).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match sent {
        Ok(()) => {
            log::warn(CLAIM_STORE_UNAVAILABLE_LOG);
            json(200, DEFERRED_EPHEMERAL.to_owned())
        }
        Err(e) => {
            log::error(format!(
                "\u{1F4A5} Transcrire for message {} could not be queued: {e}",
                job.message_id
            ));
            json(200, ephemeral_response(S6_GENERIC_ERROR))
        }
    }
}
