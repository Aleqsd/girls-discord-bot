//! Deterministic nonces (§9.6 row `nonce`).

use std::collections::HashSet;

use girls_core::nonce::{error_nonce, health_nonce, transcript_nonce, MAX_NONCE_LEN};

const MAX_ID: &str = "18446744073709551615"; // 20 digits

#[test]
fn deterministic_and_short() {
    assert_eq!(
        transcript_nonce("1310000000000000010", 0, 0),
        "g131000000000000001000"
    );
    assert_eq!(
        transcript_nonce("1310000000000000010", 2, 7),
        "g131000000000000001027"
    );
    assert_eq!(
        error_nonce("1310000000000000010", 1),
        "e13100000000000000101"
    );
    assert_eq!(health_nonce("1310000000000000010"), "h1310000000000000010");
    assert_eq!(
        transcript_nonce("1310000000000000010", 3, 4),
        transcript_nonce("1310000000000000010", 3, 4)
    );
    assert_eq!(transcript_nonce(MAX_ID, 9, 8).len(), 23);
    assert_eq!(error_nonce(MAX_ID, 9).len(), 22);
    assert_eq!(health_nonce(MAX_ID).len(), 21);
    for n in [
        transcript_nonce(MAX_ID, 9, 8),
        error_nonce(MAX_ID, 9),
        health_nonce(MAX_ID),
    ] {
        assert!(n.len() <= MAX_NONCE_LEN, "{n}");
    }
}

#[test]
fn distinct_per_message_attachment_chunk_and_kind() {
    let ids = [
        "1310000000000000010",
        "1310000000000000011",
        "131000000000000001",
        "13100000000000000100",
    ];
    let mut seen = HashSet::new();
    for id in ids {
        for i in 0..10 {
            for k in 0..9 {
                assert!(seen.insert(transcript_nonce(id, i, k)), "{id} {i} {k}");
            }
            assert!(seen.insert(error_nonce(id, i)), "{id} {i}");
        }
        assert!(seen.insert(health_nonce(id)), "{id}");
    }
}

#[test]
fn forward_and_original_differ() {
    // Same attachment, different target messages (the forward has its own ID).
    let original = "1310000000000000010";
    let forward = "1310000000000000050";
    assert_ne!(
        transcript_nonce(original, 0, 0),
        transcript_nonce(forward, 0, 0)
    );
    assert_ne!(error_nonce(original, 0), error_nonce(forward, 0));
}
