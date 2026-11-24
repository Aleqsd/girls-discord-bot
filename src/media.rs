//! Attachment fetches from Discord's CDN (F2 W4, W7, W8): host allow-list, the 16-byte signature
//! sniff, whole-body downloads kept as a JS `ArrayBuffer` (bytes never enter wasm), open streams for
//! stream mode, and the native base64 cascade.

use std::cell::Cell;

use girls_core::config::Config;
use girls_core::detect::{cdn_url_allowed, parse_url, sniff_audio, SNIFF_BYTES};
use girls_core::outcome::WorkFailure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::log;
use crate::net::{self, Budget, NetError, Resp};

/// Signature sniff timeout.
pub const SNIFF_TIMEOUT_MS: u64 = 10_000;
/// Whole-body download timeout (base64 mode, buffered uploads).
pub const DOWNLOAD_TIMEOUT_MS: u64 = 30_000;

/// The CDN allow-list (§7.2). With `DEV_ALLOW_OVERRIDES`, local `http://127.0.0.1` and
/// `http://localhost` URLs are accepted too, so `tools/fake_apis.py` can serve attachments.
pub fn url_allowed(cfg: &Config, url: &str) -> bool {
    cdn_url_allowed(url) || (cfg.dev_allow_overrides && dev_local_url(url))
}

/// `http://127.0.0.1…` or `http://localhost…` without userinfo (local fakes; dev overrides only).
pub fn dev_local_url(url: &str) -> bool {
    parse_url(url).is_some_and(|p| {
        p.scheme.eq_ignore_ascii_case("http")
            && p.userinfo.is_none()
            && matches!(p.host, "127.0.0.1" | "localhost")
    })
}

fn net_failure(e: &NetError) -> WorkFailure {
    match e {
        NetError::Timeout | NetError::Network(_) | NetError::Budget => WorkFailure::CdnNetwork,
    }
}

async fn get(
    url: &str,
    extra: &[(&str, &str)],
    timeout_ms: u64,
    budget: &Budget,
) -> Result<Resp, WorkFailure> {
    let mut headers: Vec<(&str, &str)> = vec![("Accept-Encoding", "identity")];
    headers.extend_from_slice(extra);
    let resp = net::fetch(
        net::Req {
            method: "GET",
            url,
            headers: &headers,
            body: None,
            timeout_ms,
        },
        budget,
    )
    .await
    .map_err(|e| net_failure(&e))?;
    let status = resp.status();
    if !(200..300).contains(&status) {
        resp.cancel();
        return Err(WorkFailure::CdnStatus(status));
    }
    Ok(resp)
}

/// W7: the first 16 bytes (`Range: bytes=0-15`); true when they look like audio or video. When the
/// range is ignored, the body is cancelled after the first bytes.
pub async fn sniff(url: &str, budget: &Budget) -> Result<bool, WorkFailure> {
    let resp = get(url, &[("Range", "bytes=0-15")], SNIFF_TIMEOUT_MS, budget).await?;
    let mut head: Vec<u8> = Vec::with_capacity(SNIFF_BYTES);
    if let Some(body) = resp.body() {
        let reader: web_sys::ReadableStreamDefaultReader = body.get_reader().unchecked_into();
        while head.len() < SNIFF_BYTES {
            let chunk = match JsFuture::from(reader.read()).await {
                Ok(c) => c,
                Err(_) => break,
            };
            let done = js_sys::Reflect::get(&chunk, &"done".into())
                .ok()
                .and_then(|d| d.as_bool())
                .unwrap_or(true);
            if done {
                break;
            }
            let Ok(value) = js_sys::Reflect::get(&chunk, &"value".into()) else {
                break;
            };
            let bytes = js_sys::Uint8Array::new(&value).to_vec();
            let room = SNIFF_BYTES - head.len();
            head.extend(bytes.into_iter().take(room));
        }
        let _ = reader.cancel();
    }
    resp.cancel();
    Ok(sniff_audio(&head))
}

/// A downloaded body, kept in JS memory.
pub struct Buffer {
    pub data: js_sys::ArrayBuffer,
    pub len: u64,
}

/// Whole-body download (base64 mode or a buffered upload): `Content-Length` or the body length above
/// `max_bytes` is `TooLarge` (S5 + S9).
pub async fn download(url: &str, max_bytes: u64, budget: &Budget) -> Result<Buffer, WorkFailure> {
    let resp = get(url, &[], DOWNLOAD_TIMEOUT_MS, budget).await?;
    if resp.content_length().is_some_and(|len| len > max_bytes) {
        resp.cancel();
        return Err(WorkFailure::TooLarge);
    }
    let data = resp.array_buffer().await.map_err(|e| net_failure(&e))?;
    let len = u64::from(data.byte_length());
    if len > max_bytes {
        return Err(WorkFailure::TooLarge);
    }
    Ok(Buffer { data, len })
}

/// An open CDN response for streaming (Whisper stream input, streamed OpenAI upload); the caller
/// checks `content_length` against `MAX_AUDIO_BYTES` before using the body.
pub async fn open(url: &str, timeout_ms: u64, budget: &Budget) -> Result<Resp, WorkFailure> {
    get(url, &[], timeout_ms, budget).await
}

thread_local! {
    static BASE64_PATH_LOGGED: Cell<bool> = const { Cell::new(false) };
}

fn note_path(path: &str) {
    if !BASE64_PATH_LOGGED.with(|l| l.replace(true)) {
        log::info(format!("\u{1F524} base64 encoder in this isolate: {path}"));
    }
}

fn call_method(target: &JsValue, name: &str, args: &[&JsValue]) -> Option<JsValue> {
    let f = js_sys::Reflect::get(target, &name.into())
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()?;
    match args {
        [] => f.call0(target).ok(),
        [a] => f.call1(target, a).ok(),
        _ => None,
    }
}

/// Base64 of a JS `ArrayBuffer` as a **JS string**: neither the bytes nor the encoded text enter
/// wasm memory when the runtime encodes natively (`Uint8Array.prototype.toBase64`, else
/// `Buffer.from(ab).toString("base64")`); the result goes straight into the Whisper input. Only the
/// last resort copies the bytes into wasm and encodes them with the `base64` crate. The path taken is
/// logged once per isolate.
pub fn base64_of(data: &js_sys::ArrayBuffer) -> JsValue {
    let bytes = js_sys::Uint8Array::new(data);
    if let Some(s) = call_method(&bytes, "toBase64", &[]).filter(JsValue::is_string) {
        note_path("Uint8Array.prototype.toBase64");
        return s;
    }
    let global = js_sys::global();
    if let Ok(buffer_ctor) = js_sys::Reflect::get(&global, &"Buffer".into()) {
        if !buffer_ctor.is_undefined() {
            let buf = call_method(&buffer_ctor, "from", &[data.as_ref()]);
            if let Some(s) = buf
                .and_then(|b| call_method(&b, "toString", &[&"base64".into()]))
                .filter(JsValue::is_string)
            {
                note_path("Buffer.from(...).toString(\"base64\")");
                return s;
            }
        }
    }
    use base64::Engine as _;
    note_path("wasm copy + base64 crate");
    JsValue::from_str(&base64::engine::general_purpose::STANDARD.encode(bytes.to_vec()))
}
