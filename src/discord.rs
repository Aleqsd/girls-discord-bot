//! Discord REST client (design §7.4, PD §3): bot routes with `Authorization: Bot …`, interaction
//! webhook routes without it, the documented `User-Agent`, and the **shadow gate**: in shadow mode
//! every mutating call is a logged no-op and no request leaves the client (design §9.5).
//!
//! This is the only module that writes to Discord. The transport is a trait so the shadow gate can be
//! unit-tested natively.

use std::future::Future;

use girls_core::discord_errors::RateLimitHeaders;
use girls_core::outcome::{shadow_noop_log, PostResponse};
use girls_core::strings::DISCORD_USER_AGENT;

use crate::log;
use crate::net::{self, Budget, NetError};

/// Timeout of one Discord REST call.
pub const DISCORD_TIMEOUT_MS: u64 = 15_000;
/// Timeout of the typing check (W6).
pub const TYPING_TIMEOUT_MS: u64 = 5_000;

/// An outbound request as the client builds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiRequest {
    pub method: &'static str,
    pub url: String,
    /// `Some` on bot routes (`Bot <token>`).
    pub bot_auth: bool,
    pub body: Option<String>,
    pub timeout_ms: u64,
}

/// What came back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ApiResponse {
    pub status: u16,
    pub body: String,
    pub rate: RateLimitHeaders,
}

impl ApiResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The glue's view of the answer for the posting rules (P3).
    pub fn post_response(&self) -> PostResponse {
        if self.is_success() {
            PostResponse::ok(self.status)
        } else {
            girls_core::discord_errors::post_response(self.status, &self.body, &self.rate)
        }
    }

    /// Discord JSON error code of a failed call.
    pub fn error_code(&self) -> Option<u64> {
        girls_core::discord_errors::parse_error_body(self.status, &self.body).code
    }
}

/// Sends requests. The Workers implementation is [`FetchTransport`].
pub trait Transport {
    fn send(
        &self,
        req: ApiRequest,
        token: Option<&str>,
    ) -> impl Future<Output = Result<ApiResponse, NetError>>;
}

/// `fetch` through the shared subrequest budget.
#[derive(Clone, Debug, Default)]
pub struct FetchTransport {
    pub budget: Budget,
}

impl Transport for FetchTransport {
    async fn send(&self, req: ApiRequest, token: Option<&str>) -> Result<ApiResponse, NetError> {
        let auth = token.map(|t| format!("Bot {t}"));
        let mut headers: Vec<(&str, &str)> = vec![("User-Agent", DISCORD_USER_AGENT)];
        if req.bot_auth {
            match auth.as_deref() {
                Some(a) => headers.push(("Authorization", a)),
                None => return Err(NetError::Network("DISCORD_BOT_TOKEN is not set".to_owned())),
            }
        }
        if req.body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let resp = net::fetch(
            net::Req {
                method: req.method,
                url: &req.url,
                headers: &headers,
                body: req.body.as_deref().map(wasm_bindgen::JsValue::from_str),
                timeout_ms: req.timeout_ms,
            },
            &self.budget,
        )
        .await?;
        let status = resp.status();
        let rate = RateLimitHeaders::from_lookup(|name| resp.header(name));
        let body = resp.text().await.unwrap_or_default();
        Ok(ApiResponse { status, body, rate })
    }
}

/// The Discord client of one invocation.
pub struct Discord<T: Transport> {
    transport: T,
    api_base: String,
    token: Option<String>,
    shadow: bool,
}

/// Synthetic answer of a write skipped in shadow mode.
fn shadow_ok(what: &str) -> Result<ApiResponse, NetError> {
    log::debug(shadow_noop_log(what));
    Ok(ApiResponse {
        status: 204,
        body: String::new(),
        rate: RateLimitHeaders::default(),
    })
}

impl<T: Transport> Discord<T> {
    pub fn new(transport: T, api_base: &str, token: Option<String>, shadow: bool) -> Self {
        Self {
            transport,
            api_base: api_base.trim_end_matches('/').to_owned(),
            token,
            shadow,
        }
    }

    pub fn is_shadow(&self) -> bool {
        self.shadow
    }

    async fn call(
        &self,
        method: &'static str,
        path: &str,
        bot_auth: bool,
        body: Option<String>,
        timeout_ms: u64,
    ) -> Result<ApiResponse, NetError> {
        let req = ApiRequest {
            method,
            url: format!("{}{path}", self.api_base),
            bot_auth,
            body,
            timeout_ms,
        };
        self.transport.send(req, self.token.as_deref()).await
    }

    /// `POST /channels/{id}/messages` with a prepared §7.4 body.
    pub async fn create_message(
        &self,
        channel_id: &str,
        body: String,
    ) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok(&format!("message in channel {channel_id}"));
        }
        self.call(
            "POST",
            &format!("/channels/{channel_id}/messages"),
            true,
            Some(body),
            DISCORD_TIMEOUT_MS,
        )
        .await
    }

    /// `POST /channels/{id}/typing` (5 s timeout).
    pub async fn typing(&self, channel_id: &str) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok(&format!("typing in channel {channel_id}"));
        }
        self.call(
            "POST",
            &format!("/channels/{channel_id}/typing"),
            true,
            None,
            TYPING_TIMEOUT_MS,
        )
        .await
    }

    /// `PATCH /webhooks/{app}/{token}/messages/@original` (no bot auth).
    pub async fn edit_original(
        &self,
        application_id: &str,
        interaction_token: &str,
        body: String,
    ) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok("interaction response edit");
        }
        self.call(
            "PATCH",
            &format!("/webhooks/{application_id}/{interaction_token}/messages/@original"),
            false,
            Some(body),
            DISCORD_TIMEOUT_MS,
        )
        .await
    }

    /// `POST /webhooks/{app}/{token}` follow-up (no bot auth).
    pub async fn followup(
        &self,
        application_id: &str,
        interaction_token: &str,
        body: String,
    ) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok("interaction follow-up");
        }
        self.call(
            "POST",
            &format!("/webhooks/{application_id}/{interaction_token}"),
            false,
            Some(body),
            DISCORD_TIMEOUT_MS,
        )
        .await
    }

    /// `GET /applications/@me` (read-only).
    pub async fn get_application(&self) -> Result<ApiResponse, NetError> {
        self.call("GET", "/applications/@me", true, None, DISCORD_TIMEOUT_MS)
            .await
    }

    /// `PUT /applications/{id}/commands` (global bulk overwrite).
    pub async fn put_commands(
        &self,
        application_id: &str,
        body: String,
    ) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok("command registration");
        }
        self.call(
            "PUT",
            &format!("/applications/{application_id}/commands"),
            true,
            Some(body),
            DISCORD_TIMEOUT_MS,
        )
        .await
    }

    /// `PATCH /applications/@me`.
    pub async fn patch_application(&self, body: String) -> Result<ApiResponse, NetError> {
        if self.shadow {
            return shadow_ok("application update");
        }
        self.call(
            "PATCH",
            "/applications/@me",
            true,
            Some(body),
            DISCORD_TIMEOUT_MS,
        )
        .await
    }
}

/// The message ID and channel ID of a created message (`None` for a skipped or odd answer).
pub fn created_message_ids(body: &str) -> Option<(String, String)> {
    #[derive(serde::Deserialize)]
    struct Created {
        id: String,
        channel_id: String,
    }
    let c: Created = serde_json::from_str(body).ok()?;
    (!c.id.is_empty()).then_some((c.id, c.channel_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::pin::pin;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    /// Records every request that reaches the transport.
    #[derive(Clone, Default)]
    struct Recorder {
        sent: Rc<RefCell<Vec<ApiRequest>>>,
    }

    impl Transport for Recorder {
        async fn send(
            &self,
            req: ApiRequest,
            _token: Option<&str>,
        ) -> Result<ApiResponse, NetError> {
            self.sent.borrow_mut().push(req);
            Ok(ApiResponse {
                status: 200,
                body: r#"{"id":"1","channel_id":"2"}"#.to_owned(),
                rate: RateLimitHeaders::default(),
            })
        }
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }

    #[test]
    fn shadow_mode_sends_nothing() {
        let recorder = Recorder::default();
        let client = Discord::new(
            recorder.clone(),
            "https://discord.com/api/v10",
            Some("t".to_owned()),
            true,
        );
        let results = vec![
            block_on(client.create_message("1", "{}".to_owned())),
            block_on(client.typing("1")),
            block_on(client.edit_original("app", "tok", "{}".to_owned())),
            block_on(client.followup("app", "tok", "{}".to_owned())),
            block_on(client.put_commands("app", "[]".to_owned())),
            block_on(client.patch_application("{}".to_owned())),
        ];
        assert!(
            recorder.sent.borrow().is_empty(),
            "a request left the client in shadow mode"
        );
        for r in results {
            let r = r.unwrap();
            assert!(r.is_success());
            assert_eq!(created_message_ids(&r.body), None);
        }
    }

    #[test]
    fn live_mode_builds_the_documented_routes() {
        let recorder = Recorder::default();
        let client = Discord::new(
            recorder.clone(),
            "https://discord.com/api/v10/",
            Some("t".to_owned()),
            false,
        );
        let r = block_on(client.create_message("123", "{\"content\":\"x\"}".to_owned())).unwrap();
        assert_eq!(
            created_message_ids(&r.body),
            Some(("1".to_owned(), "2".to_owned()))
        );
        block_on(client.typing("123")).unwrap();
        block_on(client.edit_original("app", "tok", "{}".to_owned())).unwrap();
        block_on(client.followup("app", "tok", "{}".to_owned())).unwrap();
        let sent = recorder.sent.borrow();
        let routes: Vec<(&str, &str, bool)> = sent
            .iter()
            .map(|r| (r.method, r.url.as_str(), r.bot_auth))
            .collect();
        assert_eq!(
            routes,
            vec![
                (
                    "POST",
                    "https://discord.com/api/v10/channels/123/messages",
                    true
                ),
                (
                    "POST",
                    "https://discord.com/api/v10/channels/123/typing",
                    true
                ),
                (
                    "PATCH",
                    "https://discord.com/api/v10/webhooks/app/tok/messages/@original",
                    false
                ),
                (
                    "POST",
                    "https://discord.com/api/v10/webhooks/app/tok",
                    false
                ),
            ]
        );
        assert_eq!(
            sent.first().and_then(|r| r.body.clone()).as_deref(),
            Some("{\"content\":\"x\"}")
        );
        assert_eq!(sent.get(1).and_then(|r| r.body.clone()), None);
    }
}
