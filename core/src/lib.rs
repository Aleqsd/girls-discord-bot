//! Pure decision logic of girls-discord-bot.
//!
//! This crate has no `worker`, `wasm-bindgen`, `js-sys` or `web-sys` dependency: every function takes
//! plain inputs (strings, bytes, `now_ms: i64`, `rand01: f64`, parsed rows) and returns plain outputs.
//! The Worker crate only moves data between the Workers APIs and these functions.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

pub mod caps;
pub mod claims;
pub mod config;
pub mod container;
pub mod detect;
pub mod discord_errors;
pub mod format;
pub mod gateway;
pub mod health;
pub mod hex;
pub mod interaction;
pub mod jobs;
pub mod nonce;
pub mod openai;
pub mod outcome;
pub mod payloads;
pub mod strings;
pub mod text;
pub mod whisper;

/// Log severity, with Python `logging` numeric values (the `LOG_LEVEL` threshold compares against them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warn = 30,
    Error = 40,
}

impl Level {
    /// Numeric value, as Python `logging` defines it.
    pub fn value(self) -> u32 {
        self as u32
    }

    /// True when a record at this level passes a `LOG_LEVEL` threshold.
    pub fn enabled(self, threshold: u32) -> bool {
        self.value() >= threshold
    }
}

/// One log line decided by pure code. The text already starts with its emoji prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub level: Level,
    pub text: String,
}

impl LogLine {
    pub fn new(level: Level, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
        }
    }

    pub fn debug(text: impl Into<String>) -> Self {
        Self::new(Level::Debug, text)
    }

    pub fn info(text: impl Into<String>) -> Self {
        Self::new(Level::Info, text)
    }

    pub fn warn(text: impl Into<String>) -> Self {
        Self::new(Level::Warn, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::new(Level::Error, text)
    }
}
