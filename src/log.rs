//! Emoji-prefixed logger gated by `LOG_LEVEL` (Python `logging` thresholds, design §9.5).
//!
//! Every line already starts with its emoji (the texts come from `girls-core` or the glue). Levels map
//! to `console.debug` / `console.log` / `console.warn` / `console.error`, which Workers Logs records.
//! Never log transcripts, summaries, interaction tokens, secrets, signed CDN URLs or job bodies.

use std::cell::Cell;

use girls_core::{Level, LogLine};

thread_local! {
    static THRESHOLD: Cell<u32> = const { Cell::new(girls_core::config::DEFAULT_LOG_LEVEL) };
}

/// Sets the `LOG_LEVEL` threshold for this isolate.
pub fn set_threshold(threshold: u32) {
    THRESHOLD.with(|t| t.set(threshold));
}

/// True when a line at `level` would be written.
pub fn enabled(level: Level) -> bool {
    THRESHOLD.with(|t| level.enabled(t.get()))
}

/// Writes `text` at `level` when the threshold allows it.
pub fn emit(level: Level, text: &str) {
    if enabled(level) {
        write(level, text);
    }
}

#[cfg(target_arch = "wasm32")]
fn write(level: Level, text: &str) {
    match level {
        Level::Debug => worker::console_debug!("{}", text),
        Level::Info => worker::console_log!("{}", text),
        Level::Warn => worker::console_warn!("{}", text),
        Level::Error => worker::console_error!("{}", text),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write(level: Level, text: &str) {
    eprintln!("[{level:?}] {text}");
}

pub fn line(l: &LogLine) {
    emit(l.level, &l.text);
}

pub fn debug(text: impl AsRef<str>) {
    emit(Level::Debug, text.as_ref());
}

pub fn info(text: impl AsRef<str>) {
    emit(Level::Info, text.as_ref());
}

pub fn warn(text: impl AsRef<str>) {
    emit(Level::Warn, text.as_ref());
}

pub fn error(text: impl AsRef<str>) {
    emit(Level::Error, text.as_ref());
}
