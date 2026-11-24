//! OpenAI fallbacks (design §8): the Responses summary body and its text extraction, transcription
//! field names, multipart framing for streamed uploads and transcription parsing.

use serde::{Deserialize, Serialize};

use crate::config::UploadMode;
use crate::gateway::model::{cow_or_empty, lenient_vec, opt_cow};
use crate::strings::SUMMARY_PROMPT;
use crate::text::py_strip;
use crate::whisper::SUMMARY_MAX_TOKENS;

/// API paths under `OPENAI_API_BASE`.
pub const TRANSCRIPTIONS_PATH: &str = "/audio/transcriptions";
pub const RESPONSES_PATH: &str = "/responses";
pub const MODELS_PATH: &str = "/models";
/// `Retry-After` values honoured in-invocation.
pub const MAX_RETRY_AFTER_MS: u64 = 5_000;
/// Buffered-upload fallback limit when the CDN length does not match.
pub const BUFFERED_UPLOAD_MAX_BYTES: u64 = 8 * 1_048_576;

/// How the audio reaches `/audio/transcriptions` (W9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPlan {
    /// The base64-mode `ArrayBuffer` already exists: FormData + Blob from it.
    FromBuffer,
    /// Pipe a fresh CDN body into a `FixedLengthStream` multipart body of this file length.
    Stream { file_len: u64 },
    /// Download into memory, then FormData + Blob (contingency mode, or a small file whose CDN
    /// length did not match `att.size`).
    Buffered,
    /// `Content-Length` above `MAX_AUDIO_BYTES`: S5 + S9.
    TooLarge,
    /// Length mismatch on a file above 8 MB: transient failure.
    LengthMismatch,
}

/// W9 upload decision. `content_length` is the CDN response's `Content-Length` (the streamed path's
/// length must equal `att.size`; a mismatch or a missing length falls back to the buffered upload
/// only when the file is at most 8 MB).
pub fn upload_plan(
    have_buffer: bool,
    mode: UploadMode,
    content_length: Option<u64>,
    att_size: u64,
    max_audio_bytes: u64,
) -> UploadPlan {
    if have_buffer {
        return UploadPlan::FromBuffer;
    }
    if content_length.is_some_and(|len| len > max_audio_bytes) {
        return UploadPlan::TooLarge;
    }
    match mode {
        UploadMode::Buffered => UploadPlan::Buffered,
        UploadMode::Stream if content_length == Some(att_size) => {
            UploadPlan::Stream { file_len: att_size }
        }
        UploadMode::Stream => {
            let small = att_size <= BUFFERED_UPLOAD_MAX_BYTES
                && content_length.is_none_or(|len| len <= BUFFERED_UPLOAD_MAX_BYTES);
            if small {
                UploadPlan::Buffered
            } else {
                UploadPlan::LengthMismatch
            }
        }
    }
}

#[derive(Serialize)]
struct InputMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct Reasoning {
    effort: &'static str,
}

#[derive(Serialize)]
struct TextOptions {
    verbosity: &'static str,
}

#[derive(Serialize)]
struct SummaryRequest<'a> {
    model: &'a str,
    input: [InputMessage<'a>; 2],
    max_output_tokens: u32,
    reasoning: Reasoning,
    text: TextOptions,
    store: bool,
}

/// `POST /responses` body: system prompt + stripped transcript, 80 output tokens, effort `none`,
/// low verbosity, `store: false` (B13).
pub fn summary_body(model: &str, transcript: &str) -> String {
    serde_json::to_string(&SummaryRequest {
        model,
        input: [
            InputMessage {
                role: "system",
                content: SUMMARY_PROMPT,
            },
            InputMessage {
                role: "user",
                content: transcript,
            },
        ],
        max_output_tokens: SUMMARY_MAX_TOKENS,
        reasoning: Reasoning { effort: "none" },
        text: TextOptions { verbosity: "low" },
        store: false,
    })
    .unwrap_or_default()
}

#[derive(Deserialize)]
struct ContentPart<'a> {
    #[serde(rename = "type", borrow, default, deserialize_with = "cow_or_empty")]
    kind: std::borrow::Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    text: Option<std::borrow::Cow<'a, str>>,
}

#[derive(Deserialize)]
struct OutputItem<'a> {
    #[serde(rename = "type", borrow, default, deserialize_with = "cow_or_empty")]
    kind: std::borrow::Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    content: Vec<ContentPart<'a>>,
}

#[derive(Deserialize)]
struct ResponsesBody<'a> {
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    output: Vec<OutputItem<'a>>,
}

/// The SDK's `output_text` over raw REST: the concatenation (no separator) of every `output_text`
/// part of every `message` item; refusals and reasoning items are ignored. `None` when empty. An
/// `incomplete` response that carries text still counts (parity with `output_text`).
pub fn responses_output_text(json: &str) -> Option<String> {
    let body: ResponsesBody<'_> = serde_json::from_str(json).ok()?;
    let mut text = String::new();
    for item in body.output.iter().filter(|i| i.kind == "message") {
        for part in item.content.iter().filter(|p| p.kind == "output_text") {
            if let Some(t) = &part.text {
                text.push_str(t);
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

/// Locale field name: `languages[]` for `gpt-transcribe` and newer models; the singular `language`
/// for `whisper-1` and the `gpt-4o*` transcription models.
pub fn transcription_language_field(model: &str) -> &'static str {
    if model == "whisper-1" || model.starts_with("gpt-4o") {
        "language"
    } else {
        "languages[]"
    }
}

/// Filename inside the multipart header: `"` → `%22`, CR and LF removed.
pub fn escape_multipart_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '"' => out.push_str("%22"),
            '\r' | '\n' => {}
            c => out.push(c),
        }
    }
    out
}

fn field(out: &mut String, boundary: &str, name: &str, value: &str) {
    out.push_str("--");
    out.push_str(boundary);
    out.push_str("\r\nContent-Disposition: form-data; name=\"");
    out.push_str(name);
    out.push_str("\"\r\n\r\n");
    out.push_str(value);
    out.push_str("\r\n");
}

/// Multipart prefix of a streamed upload: `model`, the locale field when set, then the `file` part
/// header; the file bytes follow it.
pub fn multipart_prefix(
    boundary: &str,
    model: &str,
    locale: Option<&str>,
    filename: &str,
    mime: &str,
) -> String {
    let mut out = String::with_capacity(256 + filename.len());
    field(&mut out, boundary, "model", model);
    if let Some(locale) = locale {
        field(
            &mut out,
            boundary,
            transcription_language_field(model),
            locale,
        );
    }
    out.push_str("--");
    out.push_str(boundary);
    out.push_str("\r\nContent-Disposition: form-data; name=\"file\"; filename=\"");
    out.push_str(&escape_multipart_filename(filename));
    out.push_str("\"\r\nContent-Type: ");
    out.push_str(mime);
    out.push_str("\r\n\r\n");
    out
}

/// Multipart suffix: closes the file part and the body.
pub fn multipart_suffix(boundary: &str) -> String {
    format!("\r\n--{boundary}--\r\n")
}

/// `Content-Type` header of the streamed upload.
pub fn multipart_content_type(boundary: &str) -> String {
    format!("multipart/form-data; boundary={boundary}")
}

/// Boundary from 128 random bits supplied by the glue (`----girls` + 32 hex characters).
pub fn multipart_boundary(random: u128) -> String {
    format!("----girls{random:032x}")
}

/// Exact body length of a streamed upload (`FixedLengthStream` length).
pub fn multipart_len(prefix: &str, file_len: u64, suffix: &str) -> u64 {
    prefix.len() as u64 + file_len + suffix.len() as u64
}

/// Transcription result after `py_strip`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptionText {
    Text(String),
    /// Missing, empty or whitespace-only text (S11, B10).
    Empty,
}

/// A `/audio/transcriptions` answer.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptionReply {
    pub text: TranscriptionText,
    /// The audio duration OpenAI billed, when it reports duration-based usage
    /// (`"usage":{"type":"duration","seconds":…}`); token-based usage carries none.
    pub billed_seconds: Option<f64>,
    /// The `usage` object as compact JSON (keys sorted, at most [`USAGE_LOG_MAX_CHARS`] characters),
    /// for the usage-shape log: `gpt-transcribe`'s shape is not documented.
    pub usage: Option<String>,
}

/// Longest `usage` rendering kept for the log.
pub const USAGE_LOG_MAX_CHARS: usize = 300;

/// `🧾 OpenAI transcription usage: {json}` or `🧾 OpenAI transcription answer carries no usage`
/// (INFO, at most hourly per shape, see [`usage_log_key`]). Only a `{"type":"duration",…}` usage
/// lets the audio-minutes cap count the billed duration; any other shape leaves it with the estimate.
pub fn usage_log(usage: Option<&str>) -> String {
    match usage {
        Some(u) => format!("\u{1F9FE} OpenAI transcription usage: {u}"),
        None => "\u{1F9FE} OpenAI transcription answer carries no usage".to_owned(),
    }
}

/// Hourly log-gate key of a usage shape (`openai-usage:duration`, `…:tokens`, `…:none`,
/// `…:other`): a change of shape is logged at once instead of waiting for the hour to pass.
pub fn usage_log_key(usage: Option<&str>) -> String {
    let kind = match usage {
        None => "none".to_owned(),
        Some(u) => serde_json::from_str::<serde_json::Value>(u)
            .ok()
            .and_then(|v| v.get("type")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| "other".to_owned()),
    };
    format!("openai-usage:{kind}")
}

fn usage_json(usage: Option<&serde_json::Value>) -> Option<String> {
    let json = serde_json::to_string(usage?).ok()?;
    Some(match json.char_indices().nth(USAGE_LOG_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", json.get(..cut).unwrap_or_default()),
        None => json,
    })
}

#[derive(Deserialize)]
struct TranscriptionBody<'a> {
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    text: Option<std::borrow::Cow<'a, str>>,
    /// Kept loose: a usage shape the bot does not know never fails the transcript.
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

fn billed_seconds(usage: Option<&serde_json::Value>) -> Option<f64> {
    let usage = usage?.as_object()?;
    match usage.get("type").and_then(serde_json::Value::as_str) {
        None | Some("duration") => {}
        Some(_) => return None,
    }
    let seconds = usage.get("seconds")?.as_f64()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

/// Parses `{"text": …, "usage": …}` from `/audio/transcriptions`.
pub fn parse_transcription_reply(json: &str) -> Result<TranscriptionReply, String> {
    let body: TranscriptionBody<'_> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let text = match body.text.as_deref().map(py_strip) {
        Some(t) if !t.is_empty() => TranscriptionText::Text(t.to_owned()),
        _ => TranscriptionText::Empty,
    };
    Ok(TranscriptionReply {
        text,
        billed_seconds: billed_seconds(body.usage.as_ref()),
        usage: usage_json(body.usage.as_ref()),
    })
}

/// Parses the text of a `/audio/transcriptions` answer.
pub fn parse_transcription(json: &str) -> Result<TranscriptionText, String> {
    parse_transcription_reply(json).map(|r| r.text)
}

/// A `Retry-After` header honoured in-invocation (≤ 5 s), in ms.
pub fn retry_after_ms(header: Option<&str>) -> Option<u64> {
    let secs = header?.trim().parse::<f64>().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let ms = (secs * 1000.0).ceil() as u64;
    (ms <= MAX_RETRY_AFTER_MS).then_some(ms)
}

/// `❌ Transcription failed for {filename}: {status or error}`.
pub fn transcription_failed_log(filename: &str, what: &str) -> String {
    format!("\u{274C} Transcription failed for {filename}: {what}")
}

/// `❌ Summary generation failed ({provider}): {status}`.
pub fn summary_failed_log(provider: &str, what: &str) -> String {
    format!("\u{274C} Summary generation failed ({provider}): {what}")
}
