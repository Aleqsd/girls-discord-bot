//! girls-discord-bot Worker.
//!
//! Every decision lives in the pure `girls-core` crate; this crate only moves data between the
//! `worker` APIs and those functions. The Worker entrypoints (`fetch`, `queue`, `scheduled`) and the
//! `Gateway` Durable Object are added on top of this root in the next implementation stage.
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

pub use girls_core;
