//! Outbound HTTP shared by the Discord client, the CDN fetches, OpenAI and the alert webhook: one
//! `fetch` with a timeout that also covers the body, an early-cancel controller, and the
//! per-invocation external subrequest budget (design F2: 48 external calls per consumer invocation).

use std::cell::Cell;
use std::rc::Rc;

use girls_core::outcome::EXTERNAL_SUBREQUEST_BUDGET;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::time;

/// External subrequests used by this invocation (shared by every client of the invocation).
#[derive(Clone, Debug)]
pub struct Budget {
    used: Rc<Cell<u32>>,
    limit: u32,
}

impl Default for Budget {
    fn default() -> Self {
        Self::new(EXTERNAL_SUBREQUEST_BUDGET)
    }
}

impl Budget {
    pub fn new(limit: u32) -> Self {
        Self {
            used: Rc::new(Cell::new(0)),
            limit,
        }
    }

    /// Counts one external call; false when the budget is spent (the call must not be made).
    pub fn take(&self) -> bool {
        let used = self.used.get();
        if used >= self.limit {
            return false;
        }
        self.used.set(used + 1);
        true
    }

    pub fn used(&self) -> u32 {
        self.used.get()
    }
}

/// Why a fetch produced no response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// The per-invocation subrequest budget is spent.
    Budget,
    /// The timeout fired (headers or body).
    Timeout,
    /// Network error, DNS, TLS, reset, or a JS exception.
    Network(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Budget => f.write_str("subrequest budget exhausted"),
            NetError::Timeout => f.write_str("timed out"),
            NetError::Network(e) => write!(f, "network error: {e}"),
        }
    }
}

/// One outbound request.
pub struct Req<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    /// A string, `ArrayBuffer`, `FormData` or `ReadableStream`.
    pub body: Option<JsValue>,
    /// Covers the response headers **and** the body.
    pub timeout_ms: u64,
}

/// A response whose body can still be read or cancelled.
pub struct Resp {
    pub raw: web_sys::Response,
    controller: web_sys::AbortController,
    timeout: web_sys::AbortSignal,
}

impl Resp {
    pub fn status(&self) -> u16 {
        self.raw.status()
    }

    /// Header value (case-insensitive name).
    pub fn header(&self, name: &str) -> Option<String> {
        self.raw.headers().get(name).ok().flatten()
    }

    /// `Content-Length`, when present and numeric.
    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    /// Reads the whole body as text (lossy UTF-8).
    pub async fn text(&self) -> Result<String, NetError> {
        let promise = self
            .raw
            .text()
            .map_err(|e| NetError::Network(js_error_message(&e)))?;
        match JsFuture::from(promise).await {
            Ok(v) => Ok(v.as_string().unwrap_or_default()),
            Err(e) => Err(self.classify(&e)),
        }
    }

    /// Reads the whole body as an `ArrayBuffer` (the bytes stay in JS memory).
    pub async fn array_buffer(&self) -> Result<js_sys::ArrayBuffer, NetError> {
        let promise = self
            .raw
            .array_buffer()
            .map_err(|e| NetError::Network(js_error_message(&e)))?;
        match JsFuture::from(promise).await {
            Ok(v) => v
                .dyn_into::<js_sys::ArrayBuffer>()
                .map_err(|_| NetError::Network("body is not an ArrayBuffer".to_owned())),
            Err(e) => Err(self.classify(&e)),
        }
    }

    /// The body stream (`None` for an empty body).
    pub fn body(&self) -> Option<web_sys::ReadableStream> {
        self.raw.body()
    }

    /// Stops the transfer (the rest of the body is not downloaded).
    pub fn cancel(&self) {
        self.controller.abort();
    }

    fn classify(&self, e: &JsValue) -> NetError {
        if self.timeout.aborted() {
            NetError::Timeout
        } else {
            NetError::Network(js_error_message(e))
        }
    }
}

/// Sends `req`. The external budget is taken first; the timeout covers the body too.
pub async fn fetch(req: Req<'_>, budget: &Budget) -> Result<Resp, NetError> {
    if !budget.take() {
        return Err(NetError::Budget);
    }
    let controller =
        web_sys::AbortController::new().map_err(|e| NetError::Network(js_error_message(&e)))?;
    let timeout = time::timeout_signal(req.timeout_ms);
    let signals = js_sys::Array::of2(&controller.signal(), &timeout);
    let signal = web_sys::AbortSignal::any(&signals);

    let headers = web_sys::Headers::new().map_err(|e| NetError::Network(js_error_message(&e)))?;
    for (name, value) in req.headers {
        headers
            .set(name, value)
            .map_err(|e| NetError::Network(js_error_message(&e)))?;
    }
    let init = web_sys::RequestInit::new();
    init.set_method(req.method);
    init.set_headers(&headers);
    if let Some(body) = &req.body {
        init.set_body(body);
    }
    init.set_signal(Some(&signal));

    let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    let promise = global.fetch_with_str_and_init(req.url, &init);
    match JsFuture::from(promise).await {
        Ok(v) => match v.dyn_into::<web_sys::Response>() {
            Ok(raw) => Ok(Resp {
                raw,
                controller,
                timeout,
            }),
            Err(_) => Err(NetError::Network(
                "fetch did not return a Response".to_owned(),
            )),
        },
        Err(e) if timeout.aborted() => {
            let _ = e;
            Err(NetError::Timeout)
        }
        Err(e) => Err(NetError::Network(js_error_message(&e))),
    }
}

/// The message of a JS exception (or its string form). Never includes request data.
pub fn js_error_message(e: &JsValue) -> String {
    if let Some(err) = e.dyn_ref::<js_sys::Error>() {
        return String::from(err.message());
    }
    if let Some(s) = e.as_string() {
        return s;
    }
    js_sys::JSON::stringify(e)
        .ok()
        .and_then(|s| s.as_string())
        .unwrap_or_else(|| "unknown error".to_owned())
}
