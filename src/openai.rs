//! OpenAI fallbacks (design §8, F2 W9/W11): `gpt-transcribe` transcription (FormData from a buffer, or
//! a streamed multipart body piped from the CDN), the `gpt-6-luna` Responses summary, and the admin
//! key check. Every call carries its own timeout; one in-invocation retry on 408/409/429/5xx/network.

use futures_util::future::join;
use girls_core::config::UploadMode;
use girls_core::openai::{
    parse_transcription_reply, responses_output_text, retry_after_ms, summary_body,
    transcription_failed_log, upload_plan, TranscriptionReply, UploadPlan, MODELS_PATH,
    RESPONSES_PATH, TRANSCRIPTIONS_PATH,
};
use girls_core::outcome::{openai_retryable, WorkFailure};
use girls_core::whisper::LUNA_TIMEOUT_MS;
use wasm_bindgen::JsValue;

use crate::log;
use crate::media;
use crate::net::{self, Budget, NetError, Resp};
use crate::time;
use crate::upload::{form_from_buffer, StreamedBody};

/// Wait before the in-invocation retry when no usable `Retry-After` is given.
const RETRY_WAIT_MS: u64 = 1_000;

/// Where the first transcription attempt gets its audio.
pub enum Source {
    /// The base64-mode download, still in JS memory.
    Buffer(js_sys::ArrayBuffer),
    /// An already open CDN response (its body is piped or buffered).
    Open(Resp),
}

/// What one transcription needs.
pub struct TranscribeInput<'a> {
    pub url: &'a str,
    pub filename: &'a str,
    pub mime: &'a str,
    pub model: &'a str,
    pub locale: Option<&'a str>,
    pub att_size: u64,
    pub max_audio_bytes: u64,
    pub mode: UploadMode,
    pub timeout_ms: u64,
}

enum AttemptError {
    Status {
        status: u16,
        retry_after: Option<String>,
    },
    /// Nothing complete reached OpenAI (local error, budget, a failed upload body): not billed.
    Network(String),
    /// The whole request was sent but no HTTP status came back (timeout, network error), or a 2xx
    /// body could not be read: OpenAI may have processed and billed it.
    Unsettled(String),
    Work(WorkFailure),
}

/// The result of one transcription (with its in-invocation retry).
pub struct TranscribeOutcome {
    pub result: Result<TranscriptionReply, WorkFailure>,
    /// Attempts OpenAI may have billed without the bot getting an answer (see
    /// `AttemptError::Unsettled`); the caller charges the estimate for each.
    pub unsettled_attempts: u32,
}

/// A failed fetch whose request body was complete: unsettled unless it was never sent.
fn sent_fetch_error(e: NetError) -> AttemptError {
    match e {
        NetError::Budget => AttemptError::Network(e.to_string()),
        NetError::Timeout | NetError::Network(_) => AttemptError::Unsettled(e.to_string()),
    }
}

enum Prepared {
    Form(web_sys::FormData),
    Stream {
        body: StreamedBody,
        file: web_sys::ReadableStream,
        _cdn: Resp,
    },
}

/// The OpenAI client of one invocation.
pub struct OpenAi {
    base: String,
    key: String,
    budget: Budget,
}

impl OpenAi {
    pub fn new(base: &str, key: String, budget: Budget) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            key,
            budget,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// W9: transcription with one in-invocation retry when the work-phase deadline allows it.
    /// An `Empty` text is S5 + S11 for the caller.
    pub async fn transcribe(
        &self,
        input: &TranscribeInput<'_>,
        first: Option<Source>,
        buffer: Option<&js_sys::ArrayBuffer>,
        deadline_ms: i64,
    ) -> TranscribeOutcome {
        let mut source = first;
        let mut attempt = 0u32;
        let mut unsettled_attempts = 0u32;
        loop {
            attempt += 1;
            let src = source
                .take()
                .or_else(|| buffer.map(|b| Source::Buffer(b.clone())));
            let err = match self.transcribe_once(input, src).await {
                Ok(reply) => {
                    return TranscribeOutcome {
                        result: Ok(reply),
                        unsettled_attempts,
                    }
                }
                Err(e) => e,
            };
            let (retryable, wait_ms, failure, what) = match &err {
                AttemptError::Work(f) => (false, 0, *f, format!("{f:?}")),
                AttemptError::Network(e) => {
                    (true, RETRY_WAIT_MS, WorkFailure::OpenAiNetwork, e.clone())
                }
                AttemptError::Unsettled(e) => {
                    unsettled_attempts += 1;
                    (true, RETRY_WAIT_MS, WorkFailure::OpenAiNetwork, e.clone())
                }
                AttemptError::Status {
                    status,
                    retry_after,
                } => {
                    let wait = match retry_after.as_deref() {
                        None => Some(RETRY_WAIT_MS),
                        Some(h) => retry_after_ms(Some(h)),
                    };
                    (
                        openai_retryable(*status) && wait.is_some(),
                        wait.unwrap_or(0),
                        WorkFailure::OpenAiStatus(*status),
                        format!("HTTP {status}"),
                    )
                }
            };
            let fits = time::now_ms()
                .saturating_add(i64::try_from(wait_ms + input.timeout_ms).unwrap_or(i64::MAX))
                < deadline_ms;
            if attempt == 1 && retryable && fits {
                time::sleep_ms(wait_ms).await;
                continue;
            }
            if !matches!(err, AttemptError::Work(_)) {
                log::error(transcription_failed_log(input.filename, &what));
            }
            return TranscribeOutcome {
                result: Err(failure),
                unsettled_attempts,
            };
        }
    }

    async fn prepare(
        &self,
        input: &TranscribeInput<'_>,
        source: Option<Source>,
    ) -> Result<Prepared, AttemptError> {
        let resp = match source {
            Some(Source::Buffer(data)) => {
                return form_from_buffer(
                    &data,
                    input.filename,
                    input.mime,
                    input.model,
                    input.locale,
                )
                .map(Prepared::Form)
                .map_err(|e| AttemptError::Network(net::js_error_message(&e)));
            }
            Some(Source::Open(resp)) => resp,
            None => media::open(input.url, input.timeout_ms, &self.budget)
                .await
                .map_err(AttemptError::Work)?,
        };
        match upload_plan(
            false,
            input.mode,
            resp.content_length(),
            input.att_size,
            input.max_audio_bytes,
        ) {
            UploadPlan::TooLarge => {
                resp.cancel();
                Err(AttemptError::Work(WorkFailure::TooLarge))
            }
            UploadPlan::LengthMismatch => {
                resp.cancel();
                Err(AttemptError::Work(WorkFailure::CdnNetwork))
            }
            UploadPlan::Stream { file_len } => {
                let Some(file) = resp.body() else {
                    return Err(AttemptError::Work(WorkFailure::CdnNetwork));
                };
                let body = StreamedBody::new(
                    input.model,
                    input.locale,
                    input.filename,
                    input.mime,
                    file_len,
                )
                .map_err(|e| AttemptError::Network(net::js_error_message(&e)))?;
                Ok(Prepared::Stream {
                    body,
                    file,
                    _cdn: resp,
                })
            }
            UploadPlan::Buffered | UploadPlan::FromBuffer => {
                let data = resp
                    .array_buffer()
                    .await
                    .map_err(|_| AttemptError::Work(WorkFailure::CdnNetwork))?;
                if u64::from(data.byte_length()) > input.max_audio_bytes {
                    return Err(AttemptError::Work(WorkFailure::TooLarge));
                }
                form_from_buffer(&data, input.filename, input.mime, input.model, input.locale)
                    .map(Prepared::Form)
                    .map_err(|e| AttemptError::Network(net::js_error_message(&e)))
            }
        }
    }

    async fn transcribe_once(
        &self,
        input: &TranscribeInput<'_>,
        source: Option<Source>,
    ) -> Result<TranscriptionReply, AttemptError> {
        let prepared = self.prepare(input, source).await?;
        let auth = format!("Bearer {}", self.key);
        let url = self.url(TRANSCRIPTIONS_PATH);
        let result = match prepared {
            Prepared::Form(form) => {
                let headers = [("Authorization", auth.as_str())];
                net::fetch(
                    net::Req {
                        method: "POST",
                        url: &url,
                        headers: &headers,
                        body: Some(form.into()),
                        timeout_ms: input.timeout_ms,
                    },
                    &self.budget,
                )
                .await
                .map_err(sent_fetch_error)
            }
            Prepared::Stream { body, file, _cdn } => {
                let content_type = body.content_type.clone();
                let headers = [
                    ("Authorization", auth.as_str()),
                    ("Content-Type", content_type.as_str()),
                ];
                // The fetch is polled first, so it consumes the readable side while `feed` writes.
                let upload = net::fetch(
                    net::Req {
                        method: "POST",
                        url: &url,
                        headers: &headers,
                        body: Some(JsValue::from(body.readable.clone())),
                        timeout_ms: input.timeout_ms,
                    },
                    &self.budget,
                );
                let feed = async {
                    let fed = body.feed(file).await;
                    if fed.is_err() {
                        body.abort();
                    }
                    fed
                };
                let (resp, fed) = join(upload, feed).await;
                match (resp, fed) {
                    (Ok(r), Ok(())) => Ok(r),
                    // An incomplete multipart body is never transcribed.
                    (Ok(r), Err(e)) => {
                        r.cancel();
                        Err(AttemptError::Network(format!(
                            "upload body failed: {}",
                            net::js_error_message(&e)
                        )))
                    }
                    (Err(e), Ok(())) => Err(sent_fetch_error(e)),
                    (Err(e), Err(_)) => Err(AttemptError::Network(e.to_string())),
                }
            }
        };
        let resp = result?;
        let status = resp.status();
        if !(200..300).contains(&status) {
            let retry_after = resp.header("retry-after");
            resp.cancel();
            return Err(AttemptError::Status {
                status,
                retry_after,
            });
        }
        // From here OpenAI has transcribed (and billed) the file.
        let text = resp
            .text()
            .await
            .map_err(|e| AttemptError::Unsettled(e.to_string()))?;
        parse_transcription_reply(&text)
            .map_err(|e| AttemptError::Unsettled(format!("invalid JSON: {e}")))
    }

    /// W11 fallback: one Responses call plus one retry on 408/409/429/5xx/network (20 s each).
    /// `Err` carries a short reason for the logs.
    pub async fn summarize(&self, model: &str, transcript: &str) -> Result<String, String> {
        let auth = format!("Bearer {}", self.key);
        let headers = [
            ("Authorization", auth.as_str()),
            ("Content-Type", "application/json"),
        ];
        let body = summary_body(model, transcript);
        let url = self.url(RESPONSES_PATH);
        let mut last = String::new();
        for attempt in 1..=2u32 {
            let resp = net::fetch(
                net::Req {
                    method: "POST",
                    url: &url,
                    headers: &headers,
                    body: Some(JsValue::from_str(&body)),
                    timeout_ms: LUNA_TIMEOUT_MS,
                },
                &self.budget,
            )
            .await;
            match resp {
                Ok(r) if (200..300).contains(&r.status()) => {
                    let text = r.text().await.map_err(|e| e.to_string())?;
                    return responses_output_text(&text)
                        .ok_or_else(|| "response did not contain any text".to_owned());
                }
                Ok(r) => {
                    let status = r.status();
                    r.cancel();
                    last = format!("HTTP {status}");
                    if !openai_retryable(status) {
                        return Err(last);
                    }
                }
                Err(e) => last = e.to_string(),
            }
            if attempt == 1 {
                time::sleep_ms(RETRY_WAIT_MS).await;
            }
        }
        Err(last)
    }

    /// `GET /models`: only the status code is returned (admin key check).
    pub async fn check(&self) -> Result<u16, String> {
        let auth = format!("Bearer {}", self.key);
        let headers = [("Authorization", auth.as_str())];
        let url = self.url(MODELS_PATH);
        let resp = net::fetch(
            net::Req {
                method: "GET",
                url: &url,
                headers: &headers,
                body: None,
                timeout_ms: 15_000,
            },
            &self.budget,
        )
        .await
        .map_err(|e| e.to_string())?;
        let status = resp.status();
        resp.cancel();
        Ok(status)
    }
}
