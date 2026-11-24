//! Workers AI (design §8, §9.4): Whisper through the raw binding (its `audio` is a base64 string or a
//! `{body: ReadableStream, contentType}` object, which a typed serde input cannot carry), Gemma through
//! the typed `Ai::run`.

use girls_core::whisper::{gemma_request, whisper_options, GemmaResponse, WaiWhisperOut};
use serde::Serialize;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::Env;

use crate::net::js_error_message;
use crate::time;

/// What Whisper receives as `audio`.
pub enum WhisperAudio {
    /// Base64 of the file bytes, as a JS string (it never enters wasm memory).
    Base64(JsValue),
    /// The CDN body stream.
    Stream {
        body: web_sys::ReadableStream,
        content_type: String,
    },
}

/// Calls Whisper; `Err` carries the error text (classified by `classify_wai_error`).
pub async fn whisper(
    env: &Env,
    model: &str,
    audio: WhisperAudio,
    locale: Option<&str>,
    timeout_ms: u64,
) -> Result<WaiWhisperOut, String> {
    let ai = js_sys::Reflect::get(env, &"AI".into()).map_err(|e| js_error_message(&e))?;
    if ai.is_undefined() || ai.is_null() {
        return Err("Workers AI binding AI is not configured".to_owned());
    }
    let run = js_sys::Reflect::get(&ai, &"run".into())
        .map_err(|e| js_error_message(&e))?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "AI.run is not a function".to_owned())?;
    let input = whisper_options(locale)
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(|e| e.to_string())?;
    let audio_value: JsValue = match audio {
        WhisperAudio::Base64(s) => s,
        WhisperAudio::Stream { body, content_type } => {
            let obj = js_sys::Object::new();
            js_sys::Reflect::set(&obj, &"body".into(), &body).map_err(|e| js_error_message(&e))?;
            js_sys::Reflect::set(&obj, &"contentType".into(), &content_type.into())
                .map_err(|e| js_error_message(&e))?;
            obj.into()
        }
    };
    js_sys::Reflect::set(&input, &"audio".into(), &audio_value)
        .map_err(|e| js_error_message(&e))?;
    let promise = run
        .call2(&ai, &JsValue::from_str(model), &input)
        .map_err(|e| js_error_message(&e))?
        .dyn_into::<js_sys::Promise>()
        .map_err(|_| "AI.run did not return a promise".to_owned())?;
    match time::with_timeout(timeout_ms, JsFuture::from(promise)).await {
        None => Err(format!(
            "Workers AI timed out after {} s",
            timeout_ms / 1000
        )),
        Some(Err(e)) => Err(js_error_message(&e)),
        Some(Ok(out)) => {
            serde_wasm_bindgen::from_value::<WaiWhisperOut>(out).map_err(|e| e.to_string())
        }
    }
}

/// Gemma summary request (thinking off, 80 tokens); `Err` carries the error text.
pub async fn gemma(
    env: &Env,
    model: &str,
    transcript: &str,
    timeout_ms: u64,
) -> Result<GemmaResponse, String> {
    let ai = env.ai("AI").map_err(|e| e.to_string())?;
    let call = ai.run::<_, GemmaResponse>(model, gemma_request(transcript));
    match time::with_timeout(timeout_ms, call).await {
        None => Err(format!(
            "Workers AI timed out after {} s",
            timeout_ms / 1000
        )),
        Some(Err(e)) => Err(e.to_string()),
        Some(Ok(resp)) => Ok(resp),
    }
}
