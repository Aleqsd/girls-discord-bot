//! Panic handling of the Gateway Durable Object (design §3.7).
//!
//! worker 0.9.0 does not reset a Durable Object on a panic: its start hook only marks the wasm
//! instance for re-initialisation, while the JS actor, the outbound WebSocket and its listeners
//! survive as closures into the discarded instance. A hook chained **after** worker's own therefore
//! calls `ctx.abort()`, which resets the object (the socket is dropped, Discord sees a resumable
//! drop) and the persisted alarm brings up a clean instance. worker 0.9.0 does not wrap `abort`, so
//! it is reached through `Reflect`.

use std::cell::{Cell, RefCell};

use wasm_bindgen::{JsCast, JsValue};
use worker::State;

thread_local! {
    static DO_STATE: RefCell<Option<JsValue>> = const { RefCell::new(None) };
    static HOOKED: Cell<bool> = const { Cell::new(false) };
}

/// Remembers this object's `DurableObjectState` and chains the abort hook once per wasm instance.
pub fn install(state: &State) {
    let raw: JsValue = AsRef::<JsValue>::as_ref(state.as_raw()).clone();
    DO_STATE.with(|s| {
        if let Ok(mut slot) = s.try_borrow_mut() {
            *slot = Some(raw);
        }
    });
    if HOOKED.with(|h| h.replace(true)) {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // worker's hook: logs "Critical" and flags the wasm instance for re-initialisation.
        previous(info);
        abort_object();
    }));
}

/// `ctx.abort(reason)`: uncatchable, resets the Durable Object; an interrupted alarm is retried.
fn abort_object() {
    DO_STATE.with(|s| {
        let Ok(slot) = s.try_borrow() else { return };
        let Some(state) = slot.as_ref() else { return };
        let Ok(abort) = js_sys::Reflect::get(state, &"abort".into()) else {
            return;
        };
        if let Ok(abort) = abort.dyn_into::<js_sys::Function>() {
            let _ = abort.call1(state, &"rust panic in Gateway".into());
        }
    });
}
