//! Ed25519 verification of Discord interactions with the runtime's WebCrypto (PC §2.8): native code,
//! nothing added to the wasm. The imported key is cached per isolate.

use std::cell::RefCell;

use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

thread_local! {
    static KEY: RefCell<Option<([u8; 32], web_sys::CryptoKey)>> = const { RefCell::new(None) };
}

fn subtle() -> Result<web_sys::SubtleCrypto, JsValue> {
    let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    Ok(global.crypto()?.subtle())
}

fn algorithm() -> Result<js_sys::Object, JsValue> {
    let algo = js_sys::Object::new();
    js_sys::Reflect::set(&algo, &"name".into(), &"Ed25519".into())?;
    Ok(algo)
}

async fn key_for(public_key: &[u8; 32]) -> Result<web_sys::CryptoKey, JsValue> {
    if let Some(key) = KEY.with(|k| {
        k.borrow()
            .as_ref()
            .filter(|(pk, _)| pk == public_key)
            .map(|(_, key)| key.clone())
    }) {
        return Ok(key);
    }
    let usages = js_sys::Array::of1(&"verify".into());
    let key_data = js_sys::Uint8Array::from(public_key.as_slice());
    let promise =
        subtle()?.import_key_with_object("raw", &key_data, &algorithm()?, false, &usages)?;
    let key: web_sys::CryptoKey = JsFuture::from(promise).await?.unchecked_into();
    KEY.with(|k| *k.borrow_mut() = Some((*public_key, key.clone())));
    Ok(key)
}

/// True when `signature` is a valid Ed25519 signature of `message` under `public_key`.
pub async fn verify_ed25519(
    public_key: &[u8; 32],
    signature: &[u8; 64],
    message: &[u8],
) -> Result<bool, JsValue> {
    let key = key_for(public_key).await?;
    let sig = js_sys::Uint8Array::from(signature.as_slice());
    let msg = js_sys::Uint8Array::from(message);
    let promise = subtle()?.verify_with_object_and_buffer_source_and_buffer_source(
        &algorithm()?,
        &key,
        &sig,
        &msg,
    )?;
    Ok(JsFuture::from(promise).await?.as_bool().unwrap_or(false))
}
