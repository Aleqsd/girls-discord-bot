//! Workers AI (design §8, F2 W8–W11): Whisper and Gemma request shapes, result interpretation, error
//! classes, timeouts, neuron estimates and provider routing.

use serde::{Deserialize, Serialize};

use crate::caps::day_index;
use crate::outcome::WaiMiss;
use crate::strings::SUMMARY_PROMPT;
use crate::text::py_strip;

/// Whisper large-v3-turbo price.
pub const WHISPER_NEURONS_PER_MINUTE: f64 = 46.63;
/// Gemma 4 26B A4B prices.
pub const GEMMA_NEURONS_PER_M_INPUT: f64 = 9_091.0;
pub const GEMMA_NEURONS_PER_M_OUTPUT: f64 = 27_273.0;
/// Summary output cap (tokens), both providers.
pub const SUMMARY_MAX_TOKENS: u32 = 80;
/// Gemma once, 15 s; luna 20 s per attempt.
pub const GEMMA_TIMEOUT_MS: u64 = 15_000;
pub const LUNA_TIMEOUT_MS: u64 = 20_000;
/// Prompt tokens of the summary request besides the transcript, and output tokens assumed.
pub const SUMMARY_PROMPT_TOKENS: f64 = 75.0;
pub const SUMMARY_OUTPUT_TOKENS_ESTIMATE: f64 = 45.0;
/// French speech: ≈ 900 characters and ≈ 250 tokens per minute.
pub const CHARS_PER_TOKEN: f64 = 3.6;

/// Whisper input options (the glue adds `audio`: a base64 string or `{body, contentType}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WhisperOptions<'a> {
    pub task: &'static str,
    pub vad_filter: bool,
    pub condition_on_previous_text: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<&'a str>,
}

/// `task: transcribe`, VAD on, `condition_on_previous_text: false`, the validated locale, no prompt.
pub fn whisper_options(locale: Option<&str>) -> WhisperOptions<'_> {
    WhisperOptions {
        task: "transcribe",
        vad_filter: true,
        condition_on_previous_text: false,
        language: locale,
    }
}

/// `transcription_info` of a Whisper result.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct TranscriptionInfo {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub duration_after_vad: Option<f64>,
}

/// The Whisper output fields the bot reads.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct WaiWhisperOut {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub transcription_info: Option<TranscriptionInfo>,
}

/// Interpreted Whisper result.
#[derive(Clone, Debug, PartialEq)]
pub enum WaiResult {
    /// Non-empty text after `py_strip` (the leading space Whisper adds is removed).
    Text(String),
    /// No text: logged with the audio duration, then OpenAI before S11.
    Empty { duration: Option<f64> },
}

pub fn interpret_wai(out: &WaiWhisperOut) -> WaiResult {
    match out.text.as_deref().map(py_strip) {
        Some(t) if !t.is_empty() => WaiResult::Text(t.to_owned()),
        _ => WaiResult::Empty {
            duration: out.transcription_info.as_ref().and_then(|i| i.duration),
        },
    }
}

/// Workers AI error classes (all fall back to OpenAI).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaiErrorClass {
    /// 3036: daily neurons exhausted; Workers AI is skipped until 00:00 UTC (isolate).
    Quota,
    /// 3040, 3007, 3008, network errors.
    Transient,
    /// 5035: model needs Workers Paid; disabled for the isolate's life.
    PaidOnly,
    /// 3006, 5004 and anything else.
    Permanent,
}

impl WaiErrorClass {
    pub fn name(self) -> &'static str {
        match self {
            WaiErrorClass::Quota => "quota",
            WaiErrorClass::Transient => "transient",
            WaiErrorClass::PaidOnly => "paid-only",
            WaiErrorClass::Permanent => "permanent",
        }
    }

    /// How the miss is reported if OpenAI then turns out to be unavailable.
    pub fn miss(self) -> WaiMiss {
        match self {
            WaiErrorClass::Transient => WaiMiss::Transient,
            WaiErrorClass::Quota | WaiErrorClass::PaidOnly | WaiErrorClass::Permanent => {
                WaiMiss::Other
            }
        }
    }
}

/// Standalone 4-digit numbers of an error message.
fn four_digit_codes(message: &str) -> impl Iterator<Item = u32> + '_ {
    message
        .split(|c: char| !c.is_ascii_digit())
        .filter(|run| run.len() == 4)
        .filter_map(|run| run.parse::<u32>().ok())
}

/// Classifies a Workers AI error by the code in its message (the exact Rust error text is not
/// documented, so codes and a few phrases are matched).
pub fn classify_wai_error(message: &str) -> WaiErrorClass {
    for code in four_digit_codes(message) {
        match code {
            3036 => return WaiErrorClass::Quota,
            3040 | 3007 | 3008 => return WaiErrorClass::Transient,
            5035 => return WaiErrorClass::PaidOnly,
            3006 | 5004 => return WaiErrorClass::Permanent,
            _ => {}
        }
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("daily free allocation") {
        return WaiErrorClass::Quota;
    }
    if lower.contains("workers paid plan") {
        return WaiErrorClass::PaidOnly;
    }
    let transient = [
        "network",
        "connection",
        "timed out",
        "timeout",
        "temporarily",
        "fetch failed",
        "aborted",
    ];
    if transient.iter().any(|w| lower.contains(w)) {
        return WaiErrorClass::Transient;
    }
    WaiErrorClass::Permanent
}

/// Isolate-local Workers AI state: quota exhaustion keyed by UTC day, paid-only models for life.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaiIsolateState {
    exhausted_day: Option<i64>,
    pub whisper_disabled: bool,
    pub gemma_disabled: bool,
    /// The `🧯` warning was logged for this day.
    warned_day: Option<i64>,
}

impl WaiIsolateState {
    pub fn exhausted_today(&self, now_ms: i64) -> bool {
        self.exhausted_day == Some(day_index(now_ms))
    }

    /// Records an error; returns true when the `🧯` warning should be logged (once per day).
    pub fn record(&mut self, class: WaiErrorClass, whisper: bool, now_ms: i64) -> bool {
        match class {
            WaiErrorClass::Quota => {
                let today = day_index(now_ms);
                self.exhausted_day = Some(today);
                if self.warned_day != Some(today) {
                    self.warned_day = Some(today);
                    return true;
                }
            }
            WaiErrorClass::PaidOnly => {
                if whisper {
                    self.whisper_disabled = true;
                } else {
                    self.gemma_disabled = true;
                }
            }
            WaiErrorClass::Transient | WaiErrorClass::Permanent => {}
        }
        false
    }
}

/// `🧯 Workers AI daily neurons exhausted; using OpenAI until 00:00 UTC`.
pub const QUOTA_LOG: &str =
    "\u{1F9EF} Workers AI daily neurons exhausted; using OpenAI until 00:00 UTC";

/// `🔁 Workers AI transcription failed for {filename} ({class}); falling back to OpenAI`.
pub fn wai_fallback_log(filename: &str, class: &str) -> String {
    format!("\u{1F501} Workers AI transcription failed for {filename} ({class}); falling back to OpenAI")
}

/// `🎙️ Transcribed {filename} via {provider} in {ms} ms ({seconds}s audio)`.
pub fn transcribed_log(filename: &str, provider: &str, ms: i64, seconds: f64) -> String {
    format!(
        "\u{1F399}\u{FE0F} Transcribed {filename} via {provider} in {ms} ms ({seconds:.1}s audio)"
    )
}

/// `clamp(base + per_minute × est_minutes, lo, hi)` seconds, in ms; an unknown (non-finite) estimate
/// gets the upper bound.
fn scaled_timeout_ms(base: f64, per_minute: f64, est_minutes: f64, lo: f64, hi: f64) -> u64 {
    let secs = if est_minutes.is_finite() {
        (base + per_minute * est_minutes.max(0.0)).clamp(lo, hi)
    } else {
        hi
    };
    (secs * 1000.0) as u64
}

/// Whisper timeout: `clamp(30 s + 4 s × est_minutes, 30 s, 180 s)` (a timeout does not cancel the
/// binding call, so it is generous).
pub fn whisper_timeout_ms(est_minutes: f64) -> u64 {
    scaled_timeout_ms(30.0, 4.0, est_minutes, 30.0, 180.0)
}

/// OpenAI transcription timeout: `clamp(60 s + 3 s × est_minutes, 60 s, 480 s)`.
pub fn openai_transcription_timeout_ms(est_minutes: f64) -> u64 {
    scaled_timeout_ms(60.0, 3.0, est_minutes, 60.0, 480.0)
}

/// Whisper cost of `audio_seconds`.
pub fn whisper_neurons(audio_seconds: f64) -> f64 {
    audio_seconds.max(0.0) / 60.0 * WHISPER_NEURONS_PER_MINUTE
}

/// Gemma cost from token usage.
pub fn gemma_neurons(input_tokens: u64, output_tokens: u64) -> f64 {
    input_tokens as f64 * GEMMA_NEURONS_PER_M_INPUT / 1e6
        + output_tokens as f64 * GEMMA_NEURONS_PER_M_OUTPUT / 1e6
}

/// Gemma cost estimate when the response carries no usage: `75 + chars / 3.6` input tokens, 45
/// output tokens (≈ `1.9 + 2.27 m` neurons for an `m`-minute message).
pub fn gemma_neurons_estimate(transcript_chars: usize) -> f64 {
    let input = SUMMARY_PROMPT_TOKENS + transcript_chars as f64 / CHARS_PER_TOKEN;
    input * GEMMA_NEURONS_PER_M_INPUT / 1e6
        + SUMMARY_OUTPUT_TOKENS_ESTIMATE * GEMMA_NEURONS_PER_M_OUTPUT / 1e6
}

/// Transcription provider for one attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptionRoute {
    WorkersAi,
    OpenAi,
}

/// W8: Workers AI when enabled, not exhausted today, not disabled (5035) and `size ≤ WHISPER_MAX_BYTES`.
pub fn transcription_route(
    wai_enabled: bool,
    state: &WaiIsolateState,
    size: u64,
    whisper_max_bytes: u64,
    now_ms: i64,
) -> TranscriptionRoute {
    if wai_enabled
        && !state.whisper_disabled
        && !state.exhausted_today(now_ms)
        && size <= whisper_max_bytes
    {
        TranscriptionRoute::WorkersAi
    } else {
        TranscriptionRoute::OpenAi
    }
}

/// W11 summary providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SummaryPlan {
    /// Try Gemma once.
    pub gemma: bool,
    /// Fall back to luna (once plus one retry on 408/409/429/5xx); never in shadow mode.
    pub luna: bool,
}

/// Gemma while below the day's neuron cutoff (`ctx.neurons_today_est` plus this isolate's spend)
/// and not exhausted or disabled; luna as the fallback outside shadow mode.
pub fn summary_plan(
    wai_enabled: bool,
    state: &WaiIsolateState,
    neurons_today_est: f64,
    cutoff: f64,
    shadow: bool,
    now_ms: i64,
) -> SummaryPlan {
    SummaryPlan {
        gemma: wai_enabled
            && !state.gemma_disabled
            && !state.exhausted_today(now_ms)
            && neurons_today_est <= cutoff,
        luna: !shadow,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChatMessage<'a> {
    pub role: &'static str,
    pub content: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ThinkingSwitch {
    pub enable_thinking: bool,
}

/// Gemma chat request: system prompt + transcript, 80 tokens, thinking off, default temperature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GemmaRequest<'a> {
    pub messages: [ChatMessage<'a>; 2],
    pub max_completion_tokens: u32,
    pub chat_template_kwargs: ThinkingSwitch,
}

pub fn gemma_request(transcript: &str) -> GemmaRequest<'_> {
    GemmaRequest {
        messages: [
            ChatMessage {
                role: "system",
                content: SUMMARY_PROMPT,
            },
            ChatMessage {
                role: "user",
                content: transcript,
            },
        ],
        max_completion_tokens: SUMMARY_MAX_TOKENS,
        chat_template_kwargs: ThinkingSwitch {
            enable_thinking: false,
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct GemmaMessage {
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct GemmaChoice {
    #[serde(default)]
    pub message: GemmaMessage,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct GemmaUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

/// Gemma output fields the bot reads.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct GemmaResponse {
    #[serde(default)]
    pub choices: Vec<GemmaChoice>,
    #[serde(default)]
    pub usage: Option<GemmaUsage>,
}

/// Any non-empty text of the first choice, including `finish_reason: "length"`.
pub fn gemma_text(resp: &GemmaResponse) -> Option<String> {
    let text = resp.choices.first()?.message.content.as_deref()?;
    (!py_strip(text).is_empty()).then(|| text.to_owned())
}

/// Neurons spent by a Gemma call (usage when present, else the estimate).
pub fn gemma_spend(resp: Option<&GemmaResponse>, transcript_chars: usize) -> f64 {
    match resp.and_then(|r| r.usage) {
        Some(u) => gemma_neurons(u.prompt_tokens, u.completion_tokens),
        None => gemma_neurons_estimate(transcript_chars),
    }
}
