//! Worker `fetch` router (design §1.2): `/interactions`, the static `/healthz` (aiohttp parity), and
//! the Bearer-protected `/admin/*` routes. Every other path answers the exact Python 404 body.

use girls_core::config::{message_content_intent, Config};
use girls_core::health::{
    admin_auth, healthz_response, method_not_allowed, not_found, AdminAuth, StaticResponse,
};
use girls_core::strings::COMMANDS_JSON;
use serde::{Deserialize, Serialize};
use worker::{Context, Env, Headers, Method, Request, Response, Result};

use crate::discord::{Discord, FetchTransport};
use crate::env;
use crate::gateway_do;
use crate::interactions;
use crate::log;
use crate::net::Budget;
use crate::openai::OpenAi;

/// Timeout of the admin calls to the Gateway object.
const ADMIN_DO_TIMEOUT_MS: u64 = 10_000;
/// Largest admin request body read.
const ADMIN_BODY_MAX: usize = 1_024;

/// Builds a response from a fixed answer (body omitted for HEAD by the caller's choice of body).
pub fn static_response(r: StaticResponse) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", r.content_type)?;
    if let Some(allow) = r.allow {
        headers.set("Allow", allow)?;
    }
    Ok(Response::from_bytes(r.body.as_bytes().to_vec())?
        .with_status(r.status)
        .with_headers(headers))
}

/// A JSON response.
pub fn json(status: u16, body: String) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/json")?;
    Ok(Response::from_bytes(body.into_bytes())?
        .with_status(status)
        .with_headers(headers))
}

fn text(status: u16, body: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "text/plain; charset=utf-8")?;
    Ok(Response::from_bytes(body.as_bytes().to_vec())?
        .with_status(status)
        .with_headers(headers))
}

/// Worker `fetch`.
pub async fn handle(req: Request, env: Env, ctx: Context) -> Result<Response> {
    let cfg = env::config(&env);
    let path = req.path();
    // The raw method: worker's `Method` maps unknown verbs to GET.
    let method = req.inner().method();
    if path == "/interactions" {
        if method == "POST" {
            return interactions::handle(req, &env, &cfg, &ctx).await;
        }
        return static_response(method_not_allowed("POST"));
    }
    if path == "/admin" || path.starts_with("/admin/") {
        return admin(req, &env, &cfg, &method, &path).await;
    }
    static_response(healthz_response(&method, &path))
}

// ---------------------------------------------------------------------------------------------
// Admin routes (F9)
// ---------------------------------------------------------------------------------------------

async fn admin(
    req: Request,
    env: &Env,
    cfg: &Config,
    method: &str,
    path: &str,
) -> Result<Response> {
    let token = env::secret(env, "ADMIN_TOKEN");
    let authorization = req.headers().get("Authorization").ok().flatten();
    match admin_auth(authorization.as_deref(), token.as_deref()) {
        AdminAuth::Disabled => return static_response(not_found()),
        AdminAuth::Unauthorized => return text(401, "401: Unauthorized"),
        AdminAuth::Authorized => {}
    }
    let route = match path {
        "/admin/status" => ("GET", Route::Status),
        "/admin/gateway/start" => ("POST", Route::Start),
        "/admin/gateway/stop" => ("POST", Route::Stop),
        "/admin/gateway/mode" => ("POST", Route::Mode),
        "/admin/discord/app" => ("GET", Route::DiscordApp),
        "/admin/discord/commands" => ("PUT", Route::Commands),
        "/admin/discord/interactions-endpoint" => ("PUT", Route::InteractionsEndpoint),
        "/admin/openai/check" => ("GET", Route::OpenAiCheck),
        _ => return static_response(not_found()),
    };
    let (expected, route) = route;
    if method != expected {
        return static_response(method_not_allowed(expected));
    }
    match route {
        Route::Status => forward(env, Method::Get, "/status", None).await,
        Route::Start => forward(env, Method::Post, "/start", None).await,
        Route::Stop => forward(env, Method::Post, "/stop", None).await,
        Route::Mode => {
            let mut req = req;
            let body = req.text().await.unwrap_or_default();
            if body.len() > ADMIN_BODY_MAX {
                return text(413, "413: Payload Too Large");
            }
            forward(env, Method::Post, "/mode", Some(body)).await
        }
        Route::DiscordApp => discord_app(env, cfg).await,
        Route::Commands => register_commands(env, cfg).await,
        Route::InteractionsEndpoint => interactions_endpoint(env, cfg, &req).await,
        Route::OpenAiCheck => openai_check(env, cfg).await,
    }
}

enum Route {
    Status,
    Start,
    Stop,
    Mode,
    DiscordApp,
    Commands,
    InteractionsEndpoint,
    OpenAiCheck,
}

/// Forwards to the Gateway object; its status is kept (`/status`: 200 healthy, 503 otherwise).
async fn forward(env: &Env, method: Method, path: &str, body: Option<String>) -> Result<Response> {
    match gateway_do::call(env, method, path, body, ADMIN_DO_TIMEOUT_MS).await {
        Ok((status, body)) => json(status, body),
        Err(e) => {
            log::error(format!(
                "\u{1F6D1} Gateway object unreachable ({path}): {e}"
            ));
            json(502, "{\"error\":\"gateway object unreachable\"}".to_owned())
        }
    }
}

fn admin_discord(env: &Env, cfg: &Config) -> Discord<FetchTransport> {
    Discord::new(
        FetchTransport {
            budget: Budget::default(),
        },
        &cfg.discord_api_base,
        env::secret(env, "DISCORD_BOT_TOKEN"),
        false,
    )
}

#[derive(Deserialize)]
struct AppInfo {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    verify_key: Option<String>,
    #[serde(default)]
    flags: Option<u64>,
    #[serde(default)]
    interactions_endpoint_url: Option<String>,
    #[serde(default)]
    integration_types_config: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct AppSummary {
    id: Option<String>,
    verify_key: Option<String>,
    flags: Option<u64>,
    message_content_intent: bool,
    interactions_endpoint_url: Option<String>,
    integration_types_config: Option<serde_json::Value>,
}

/// `GET /admin/discord/app`: what Discord knows about the application (public values only).
async fn discord_app(env: &Env, cfg: &Config) -> Result<Response> {
    match admin_discord(env, cfg).get_application().await {
        Ok(r) if r.is_success() => {
            let Ok(app) = serde_json::from_str::<AppInfo>(&r.body) else {
                return json(
                    502,
                    "{\"error\":\"unexpected application body\"}".to_owned(),
                );
            };
            let summary = AppSummary {
                message_content_intent: message_content_intent(app.flags.unwrap_or(0)),
                id: app.id,
                verify_key: app.verify_key,
                flags: app.flags,
                interactions_endpoint_url: app.interactions_endpoint_url,
                integration_types_config: app.integration_types_config,
            };
            json(200, serde_json::to_string(&summary).unwrap_or_default())
        }
        Ok(r) => json(r.status, format!("{{\"discord_status\":{}}}", r.status)),
        Err(e) => json(
            502,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

/// `PUT /admin/discord/commands`: global bulk overwrite with both commands (§7.5).
async fn register_commands(env: &Env, cfg: &Config) -> Result<Response> {
    if cfg.application_id.is_empty() {
        return json(
            500,
            "{\"error\":\"DISCORD_APPLICATION_ID is not set\"}".to_owned(),
        );
    }
    match admin_discord(env, cfg)
        .put_commands(&cfg.application_id, COMMANDS_JSON.to_owned())
        .await
    {
        Ok(r) => {
            log::info(format!(
                "\u{1F4DD} Command registration answered HTTP {}",
                r.status
            ));
            json(r.status, r.body)
        }
        Err(e) => json(
            502,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

/// `PUT /admin/discord/interactions-endpoint`: points Discord at `https://<this host>/interactions`
/// (Discord validates it with PINGs this Worker answers).
async fn interactions_endpoint(env: &Env, cfg: &Config, req: &Request) -> Result<Response> {
    let host = req
        .url()
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host.is_empty() {
        return json(
            400,
            "{\"error\":\"cannot determine the Worker host\"}".to_owned(),
        );
    }
    let endpoint = format!("https://{host}/interactions");
    let body = serde_json::json!({ "interactions_endpoint_url": endpoint }).to_string();
    match admin_discord(env, cfg).patch_application(body).await {
        Ok(r) => {
            let url = serde_json::from_str::<AppInfo>(&r.body)
                .ok()
                .and_then(|a| a.interactions_endpoint_url);
            log::info(format!(
                "\u{1F517} Interactions endpoint update answered HTTP {}",
                r.status
            ));
            json(
                r.status,
                serde_json::json!({ "discord_status": r.status, "interactions_endpoint_url": url })
                    .to_string(),
            )
        }
        Err(e) => json(
            502,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

/// `GET /admin/openai/check`: only the status of `GET /models` with the key.
async fn openai_check(env: &Env, cfg: &Config) -> Result<Response> {
    let Some(key) = env::secret(env, "OPENAI_API_KEY") else {
        return json(500, "{\"error\":\"OPENAI_API_KEY is not set\"}".to_owned());
    };
    match OpenAi::new(&cfg.openai_api_base, key, Budget::default())
        .check()
        .await
    {
        Ok(status) => json(200, format!("{{\"status\":{status}}}")),
        Err(e) => json(502, serde_json::json!({ "error": e }).to_string()),
    }
}
