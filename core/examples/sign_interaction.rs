//! Dev tool: signs interaction bodies with a local development key, so `/interactions` can be
//! exercised under `wrangler dev` with curl.
//!
//! The 32-byte key seed is created once per machine in `.dev-interaction-seed` at the repository
//! root (git-ignored) and reused afterwards. Put the public key it prints into `.dev.vars` as
//! `DISCORD_PUBLIC_KEY`. Never use this key for the production application.
//!
//! ```text
//! cargo run -p girls-core --example sign_interaction -- --pubkey
//! cargo run -p girls-core --example sign_interaction -- core/tests/fixtures/interaction_ping.json
//! cargo run -p girls-core --example sign_interaction -- <file> --timestamp 1764000000
//! cargo run -p girls-core --example sign_interaction -- <file> --curl http://127.0.0.1:8721/interactions
//! ```

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signer, SigningKey};
use girls_core::hex::{hex_decode_array, hex_encode, signed_message};

const USAGE: &str =
    "usage: sign_interaction --pubkey | <body.json> [--timestamp <unix seconds>] [--curl <url>]";

/// `.dev-interaction-seed` at the repository root (the parent of the `core` crate).
fn seed_path() -> PathBuf {
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    core.parent().unwrap_or(core).join(".dev-interaction-seed")
}

/// 32 bytes from std's OS-seeded SipHash keys (no extra dependency; dev use only).
fn fresh_seed() -> [u8; 32] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut seed = [0u8; 32];
    for (i, chunk) in seed.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_usize(i);
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    seed
}

fn load_or_create_seed() -> Result<[u8; 32], String> {
    let path = seed_path();
    match fs::read_to_string(&path) {
        Ok(text) => hex_decode_array::<32>(text.trim()).ok_or_else(|| {
            format!(
                "{} is not 64 hex characters; delete it to regenerate",
                path.display()
            )
        }),
        Err(_) => {
            let seed = fresh_seed();
            fs::write(&path, format!("{}\n", hex_encode(&seed)))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            eprintln!("created a new dev signing seed in {}", path.display());
            Ok(seed)
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let key = SigningKey::from_bytes(&load_or_create_seed()?);
    if args.first().map(String::as_str) == Some("--pubkey") {
        println!("{}", hex_encode(key.verifying_key().as_bytes()));
        return Ok(());
    }
    let file = args.first().ok_or(USAGE)?;
    let mut timestamp: Option<String> = None;
    let mut curl: Option<String> = None;
    let mut rest = args.iter().skip(1);
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--timestamp" => timestamp = Some(rest.next().ok_or(USAGE)?.clone()),
            "--curl" => curl = Some(rest.next().ok_or(USAGE)?.clone()),
            _ => return Err(USAGE.to_owned()),
        }
    }
    let timestamp = match timestamp {
        Some(t) => t,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .map_err(|e| e.to_string())?,
    };
    let body = fs::read(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let signature = key.sign(&signed_message(&timestamp, &body));
    let sig_hex = hex_encode(&signature.to_bytes());
    match curl {
        Some(url) => println!(
            "curl -s -X POST -H \"Content-Type: application/json\" -H \"X-Signature-Ed25519: {sig_hex}\" -H \"X-Signature-Timestamp: {timestamp}\" --data-binary @{file} {url}"
        ),
        None => {
            println!("X-Signature-Ed25519: {sig_hex}");
            println!("X-Signature-Timestamp: {timestamp}");
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
