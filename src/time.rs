//! Clock, randomness, sleeps and timeouts (Workers runtime: `Date.now`, `setTimeout`, WebCrypto).

use std::future::Future;
use std::time::Duration;

use futures_util::future::{select, Either};
use futures_util::pin_mut;
use wasm_bindgen::JsCast;

/// Milliseconds since the Unix epoch. In the Workers runtime the clock only advances across I/O,
/// which is exactly the granularity the decisions need.
pub fn now_ms() -> i64 {
    js_sys::Date::now() as i64
}

/// A uniform random number in `[0, 1)`.
pub fn rand01() -> f64 {
    js_sys::Math::random()
}

/// 128 random bits from `crypto.getRandomValues` (falls back to `Math.random`).
pub fn random_u128() -> u128 {
    let mut bytes = [0u8; 16];
    let filled = js_sys::global()
        .dyn_into::<web_sys::WorkerGlobalScope>()
        .ok()
        .and_then(|g| g.crypto().ok())
        .is_some_and(|c| c.get_random_values_with_u8_array(&mut bytes).is_ok());
    if !filled {
        for chunk in bytes.chunks_mut(4) {
            let word = ((rand01() * 4_294_967_296.0) as u64 as u32).to_le_bytes();
            for (dst, src) in chunk.iter_mut().zip(word) {
                *dst = src;
            }
        }
    }
    u128::from_le_bytes(bytes)
}

/// Waits `ms` milliseconds (`setTimeout`).
pub async fn sleep_ms(ms: u64) {
    if ms == 0 {
        return;
    }
    worker::Delay::from(Duration::from_millis(ms.min(i32::MAX as u64))).await;
}

/// Runs `fut` for at most `ms` milliseconds; `None` on timeout (the future is dropped).
pub async fn with_timeout<F: Future>(ms: u64, fut: F) -> Option<F::Output> {
    let timer = worker::Delay::from(Duration::from_millis(ms.min(i32::MAX as u64)));
    pin_mut!(fut);
    pin_mut!(timer);
    match select(fut, timer).await {
        Either::Left((out, _)) => Some(out),
        Either::Right(((), _)) => None,
    }
}

/// `AbortSignal.timeout(ms)`: aborts a fetch, including its body, after `ms` milliseconds.
pub fn timeout_signal(ms: u64) -> web_sys::AbortSignal {
    web_sys::AbortSignal::timeout_with_u32(ms.min(u64::from(u32::MAX)) as u32)
}
