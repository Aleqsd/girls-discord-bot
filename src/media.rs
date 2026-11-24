//! Attachment fetches from Discord's CDN (F2 W4, W7, W8, W9): host allow-list, Range windows (the
//! head for the signature sniff, and the windows of the container probe), whole-body downloads kept
//! as a JS `ArrayBuffer` (bytes never enter wasm), open streams for stream mode, and the native
//! base64 cascade.

use std::cell::Cell;

use girls_core::config::Config;
use girls_core::container::{probe, Measured, Probe, Window, MAX_WINDOWS};
use girls_core::detect::{cdn_url_allowed, parse_url};
use girls_core::outcome::WorkFailure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::log;
use crate::net::{self, Budget, NetError, Resp};

/// Timeout of one Range request (the head window, the container probe's other windows).
pub const RANGE_TIMEOUT_MS: u64 = 10_000;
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

/// Reads at most `max` bytes of the body into wasm, then cancels the rest of the transfer. A body
/// that fails midway gives the bytes read so far.
async fn read_prefix(resp: &Resp, max: usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(max.min(65_536));
    if let Some(body) = resp.body() {
        let reader: web_sys::ReadableStreamDefaultReader = body.get_reader().unchecked_into();
        while out.len() < max {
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
            let bytes = js_sys::Uint8Array::new(&value);
            let room = u32::try_from(max - out.len()).unwrap_or(u32::MAX);
            out.extend(bytes.subarray(0, bytes.length().min(room)).to_vec());
        }
        let _ = reader.cancel();
    }
    resp.cancel();
    out
}

/// The first byte position of a `Content-Range: bytes first-last/total` header.
fn content_range_start(header: Option<&str>) -> Option<u64> {
    let rest = header?.trim().strip_prefix("bytes")?.trim_start();
    rest.split('-').next()?.trim().parse().ok()
}

/// `len` bytes at `offset` (`Range: bytes=offset-(offset+len-1)`), read into wasm: the head window
/// (W7 signature sniff, container probe) and the probe's other windows. `Ok(None)` when the CDN
/// cannot serve that range: a 416, another range than the one asked for, or a whole-body 200 for a
/// window that does not start the file (a 200 for the head is read up to `len` bytes, then
/// cancelled). CDN errors are the download's (`CdnStatus`, `CdnNetwork`).
pub async fn range(
    url: &str,
    offset: u64,
    len: u64,
    budget: &Budget,
) -> Result<Option<Vec<u8>>, WorkFailure> {
    if len == 0 {
        return Ok(Some(Vec::new()));
    }
    let header = format!("bytes={offset}-{}", offset.saturating_add(len - 1));
    let resp = match get(url, &[("Range", &header)], RANGE_TIMEOUT_MS, budget).await {
        Ok(r) => r,
        Err(WorkFailure::CdnStatus(416)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let usable = if resp.status() == 206 {
        content_range_start(resp.header("content-range").as_deref()) == Some(offset)
    } else {
        offset == 0
    };
    if !usable {
        resp.cancel();
        return Ok(None);
    }
    let max = usize::try_from(len).unwrap_or(usize::MAX);
    Ok(Some(read_prefix(&resp, max).await))
}

/// Where the container probe reads the file.
pub enum ProbeSource<'a> {
    /// The base64-mode download, still in JS memory: each window is copied out of it.
    Buffer(&'a js_sys::ArrayBuffer),
    /// Range requests to the CDN.
    Cdn(&'a str),
}

/// Bytes `offset..offset + len` of a JS `ArrayBuffer` (clipped to its length), copied into wasm.
fn buffer_window(data: &js_sys::ArrayBuffer, offset: u64, len: u64) -> Vec<u8> {
    let total = data.byte_length();
    let start = u32::try_from(offset).unwrap_or(u32::MAX).min(total);
    let end = u32::try_from(offset.saturating_add(len))
        .unwrap_or(u32::MAX)
        .min(total);
    js_sys::Uint8Array::new(data).subarray(start, end).to_vec()
}

/// W9: the duration the file's container states (`girls_core::container::probe`), for the OpenAI
/// cost. Reads the head window unless the caller already holds it, then each window the probe asks
/// for, at most `MAX_WINDOWS` in all (≤ 2 more Range requests). CDN failures are the download's
/// failures; a range the CDN cannot serve ends the probe without a duration.
pub async fn measure(
    source: ProbeSource<'_>,
    size: u64,
    head: Option<Vec<u8>>,
    budget: &Budget,
) -> Result<Option<Measured>, WorkFailure> {
    let mut held: Vec<(u64, Vec<u8>)> = Vec::with_capacity(MAX_WINDOWS);
    if let Some(head) = head {
        held.push((0, head));
    }
    loop {
        let next = {
            let windows: Vec<Window<'_>> = held
                .iter()
                .map(|(offset, bytes)| Window {
                    offset: *offset,
                    bytes,
                })
                .collect();
            probe(size, &windows)
        };
        let (offset, len) = match next {
            Probe::Done(measured) => return Ok(measured),
            Probe::Need { offset, len } => (offset, len),
        };
        if held.len() >= MAX_WINDOWS {
            return Ok(None);
        }
        let bytes = match &source {
            ProbeSource::Buffer(data) => Some(buffer_window(data, offset, len)),
            ProbeSource::Cdn(url) => range(url, offset, len, budget).await?,
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        held.push((offset, bytes));
    }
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
