//! Hex, the signed message, queue envelopes and the outbox policy (§9.6 row `hex`, `jobs`).

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use girls_core::claims::CompleteRequest;
use girls_core::hex::{hex_decode, hex_decode_array, hex_encode, signed_message};
use girls_core::jobs::*;

/// RFC 8032 §7.1 test vectors 1 and 2 (public, well-known keys).
const RFC_SECRET_1: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const RFC_PUBLIC_1: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const RFC_SIG_1: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
const RFC_SECRET_2: &str = "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb";
const RFC_PUBLIC_2: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
const RFC_SIG_2: &str = "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00";

#[test]
fn hex_decoding() {
    assert_eq!(hex_decode(""), Some(vec![]));
    assert_eq!(hex_decode("00ff10Ab"), Some(vec![0x00, 0xff, 0x10, 0xab]));
    assert_eq!(hex_decode("abc"), None);
    assert_eq!(hex_decode("zz"), None);
    assert_eq!(hex_decode_array::<2>("0102"), Some([1, 2]));
    assert_eq!(hex_decode_array::<2>("010203"), None);
    assert_eq!(hex_encode(&[0x00, 0xff, 0x10, 0xab]), "00ff10ab");
    assert_eq!(hex_encode(&hex_decode(RFC_SIG_1).unwrap()), RFC_SIG_1);
}

#[test]
fn rfc8032_vectors() {
    let key = SigningKey::from_bytes(&hex_decode_array::<32>(RFC_SECRET_1).unwrap());
    assert_eq!(hex_encode(key.verifying_key().as_bytes()), RFC_PUBLIC_1);
    assert_eq!(hex_encode(&key.sign(b"").to_bytes()), RFC_SIG_1);
    let key = SigningKey::from_bytes(&hex_decode_array::<32>(RFC_SECRET_2).unwrap());
    assert_eq!(hex_encode(key.verifying_key().as_bytes()), RFC_PUBLIC_2);
    assert_eq!(hex_encode(&key.sign(&[0x72]).to_bytes()), RFC_SIG_2);
}

#[test]
fn signed_message_is_timestamp_then_raw_body() {
    let body = include_bytes!("fixtures/interaction_ping.json");
    let ts = "1764000000";
    let msg = signed_message(ts, body);
    assert_eq!(&msg[..ts.len()], ts.as_bytes());
    assert_eq!(&msg[ts.len()..], body);
    // What the Worker verifies with WebCrypto: the signature headers decode, the message verifies.
    let key = SigningKey::from_bytes(&hex_decode_array::<32>(RFC_SECRET_1).unwrap());
    let sig_hex = hex_encode(&key.sign(&msg).to_bytes());
    let sig = girls_core::interaction::check_signature_headers(Some(&sig_hex), Some(ts)).unwrap();
    let public = VerifyingKey::from_bytes(&hex_decode_array::<32>(RFC_PUBLIC_1).unwrap()).unwrap();
    assert!(public.verify(&msg, &Signature::from_bytes(&sig)).is_ok());
    // Another timestamp or one changed body byte fails.
    assert!(public
        .verify(
            &signed_message("1764000001", body),
            &Signature::from_bytes(&sig)
        )
        .is_err());
    let mut tampered = body.to_vec();
    tampered[2] ^= 1;
    assert!(public
        .verify(&signed_message(ts, &tampered), &Signature::from_bytes(&sig))
        .is_err());
}

fn attachment(i: usize, filename_len: usize) -> AttachmentJob {
    AttachmentJob {
        id: format!("13100000000000001{i:02}"),
        filename: format!("{}{i}.ogg", "n".repeat(filename_len)),
        content_type: Some("audio/ogg".to_owned()),
        size: 25_000_000,
        url: format!(
            "https://cdn.discordapp.com/attachments/1300000000000000002/13100000000000001{i:02}/{}{i}.ogg?ex=6744f0a1&is=67439f21&hm={}&",
            "n".repeat(filename_len),
            "0f".repeat(32)
        ),
        duration_secs: Some(1234.56),
        flags: 8,
        is_voice: true,
        octet_only: false,
    }
}

fn job(n: usize, filename_len: usize) -> Job {
    Job {
        kind: JobKind::Voice,
        origin: Origin::Menu,
        mode: Mode::Live,
        lease: "1310000000000000220".to_owned(),
        unclaimed: false,
        message_id: "1310000000000000010".to_owned(),
        channel_id: "1300000000000000002".to_owned(),
        guild_id: Some("1100000000000000001".to_owned()),
        author_id: "1000000000000000042".to_owned(),
        attachments: (0..n).map(|i| attachment(i, filename_len)).collect(),
        index: 0,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: Some(InteractionRef {
            id: "1310000000000000220".to_owned(),
            application_id: "1200000000000000001".to_owned(),
            // Interaction tokens are long (about 200 characters).
            token: "aW50ZXJhY3Rpb246".repeat(14),
            received_at: 1_764_000_000_000,
            public: true,
        }),
        created_at: 1_764_000_000_000,
    }
}

#[test]
fn ten_attachment_job_stays_under_20_kb() {
    // Long (100-character) filenames, signed URLs and a menu interaction token.
    let j = job(10, 100);
    let body = j.to_json();
    assert!(body.len() < 20_000, "{}", body.len());
    let wrapped = wrap_work(
        &Ctx {
            neurons_today_est: 1234.5,
            openai_audio_seconds_today: 0.0,
            flushed_at: 1,
        },
        &body,
    );
    assert!(wrapped.len() < 20_000);
    assert!(wrapped.starts_with(r#"{"v":2,"type":"work","ctx":{"neurons_today_est":1234.5,"openai_audio_seconds_today":0.0,"flushed_at":1},"job":{"kind":"voice""#));
}

#[test]
fn work_post_complete_round_trips() {
    let j = job(3, 10);
    let work = Envelope::Work {
        ctx: Ctx {
            neurons_today_est: 10.0,
            openai_audio_seconds_today: 30.0,
            flushed_at: 5,
        },
        job: j.clone(),
    };
    assert_eq!(Envelope::parse(&work.to_json()).unwrap(), work);

    let post = Envelope::Post {
        job: j.clone(),
        post: PostCont {
            index: 0,
            filename: "a.ogg".to_owned(),
            chunks: vec!["> a".to_owned(), "> b\nRésumé : x".to_owned()],
            next: 3,
            post_try: 2,
            delivery: Delivery::Private,
            content: PostContent::Error,
            usage: Usage {
                wai_neurons_est: 1.5,
                openai_audio_seconds: 2.0,
                openai_summaries: 1,
                failures: 0,
            },
        },
    };
    let json = post.to_json();
    assert!(json.contains(r#""delivery":"private""#) && json.contains(r#""content":"error""#));
    assert_eq!(Envelope::parse(&json).unwrap(), post);

    let complete = Envelope::Complete {
        complete: CompleteRequest {
            message_id: j.message_id.clone(),
            lease: j.lease.clone(),
            index: 0,
            is_final: false,
            outcome: 1,
            reply: Some(ReplyRef {
                guild_id: None,
                channel_id: "1".to_owned(),
                message_id: "2".to_owned(),
            }),
            usage: Usage::default(),
            continuation: j.continuation(None, true),
            shadow: false,
            kind: JobKind::Voice,
            origin: Origin::Menu,
            forbidden_channel: Some("42".to_owned()),
        },
    };
    let json = complete.to_json();
    assert!(json.starts_with(r#"{"v":2,"type":"complete","complete":{"#));
    assert_eq!(Envelope::parse(&json).unwrap(), complete);
}

#[test]
fn envelope_errors() {
    assert!(matches!(
        Envelope::parse("nope"),
        Err(EnvelopeError::Json(_))
    ));
    assert_eq!(
        Envelope::parse(r#"{"v":1,"type":"work"}"#),
        Err(EnvelopeError::Version(1))
    );
    assert_eq!(
        Envelope::parse(r#"{"v":2,"type":"what"}"#),
        Err(EnvelopeError::UnknownType("what".to_owned()))
    );
    assert_eq!(
        Envelope::parse(r#"{"v":2,"type":"work"}"#),
        Err(EnvelopeError::Missing("job"))
    );
    assert_eq!(
        Envelope::parse(r#"{"v":2,"type":"post","job":null}"#),
        Err(EnvelopeError::Missing("job"))
    );
    // Old minimal bodies parse with defaults (try 1, no interaction).
    let minimal = r#"{"v":2,"type":"work","job":{"kind":"health","origin":"auto","mode":"live","lease":"auto","message_id":"1","channel_id":"2","guild_id":null,"created_at":0}}"#;
    let Envelope::Work { ctx, job } = Envelope::parse(minimal).unwrap() else {
        panic!()
    };
    assert_eq!(ctx, Ctx::default());
    assert_eq!((job.kind, job.try_n, job.index), (JobKind::Health, 1, 0));
}

#[test]
fn nine_chunk_post_message_fits_the_queue() {
    // 8 transcript chunks + the summary message, each at the 2,000-unit limit.
    let j = job(10, 100);
    let make = |unit: &str| -> Envelope {
        // Exactly 2,000 UTF-16 units per chunk.
        let chunk: String = unit.repeat(2_000 / unit.encode_utf16().count());
        assert_eq!(chunk.encode_utf16().count(), 2_000);
        Envelope::Post {
            job: j.clone(),
            post: PostCont {
                index: 0,
                filename: "voice-message.ogg".to_owned(),
                chunks: vec![chunk; 9],
                next: 0,
                post_try: 1,
                delivery: Delivery::Public,
                content: PostContent::Transcript,
                usage: Usage::default(),
            },
        }
    };
    // Heavy escaping: quotes, backslashes, newlines and tabs (2 bytes each in JSON).
    let heavy = make("\"").to_json();
    assert!(heavy.len() < 110_000, "{}", heavy.len());
    let heavy = make("\\\n").to_json();
    assert!(heavy.len() < 110_000, "{}", heavy.len());
    // Three-byte UTF-8 characters.
    assert!(make("\u{2026}").to_json().len() < 110_000);
    // Even control characters (6 bytes each) stay under the 128 KB queue message limit.
    let worst = make("\u{1}").to_json();
    assert!(worst.len() < QUEUE_MESSAGE_MAX_BYTES, "{}", worst.len());
}

#[test]
fn continuation_keeps_reply_and_original_used() {
    let j = job(3, 10);
    let reply = ReplyRef {
        guild_id: Some("g".to_owned()),
        channel_id: "c".to_owned(),
        message_id: "m".to_owned(),
    };
    let c1 = j.continuation(Some(reply.clone()), true).unwrap();
    assert_eq!((c1.index, c1.try_n), (1, 1));
    assert_eq!(c1.first_reply, Some(reply.clone()));
    assert!(c1.original_used);
    assert_eq!(c1.interaction, j.interaction);
    let mut retried = c1.next_try();
    assert_eq!(retried.try_n, 2);
    retried.index = 2;
    assert!(retried.continuation(None, false).is_none());
    let c2 = c1
        .continuation(c1.first_reply.clone(), c1.original_used)
        .unwrap();
    assert_eq!(c2.index, 2);
    assert!(!c2.has_next());
    assert_eq!(c2.current().unwrap().filename, j.attachments[2].filename);
    assert_eq!(reply.link(), "https://discord.com/channels/g/c/m");
}

#[test]
fn attachment_estimates() {
    let mut a = attachment(0, 4);
    assert_eq!(a.est_seconds(), 1234.56);
    a.duration_secs = None;
    a.size = 240_000;
    assert_eq!(a.est_seconds(), 60.0);
    assert_eq!(a.est_minutes(), 1.0);
    assert!(a.spoiler()); // flag 8
}

#[test]
fn outbox_policy() {
    assert_eq!(plan_batches(&[]), Vec::<std::ops::Range<usize>>::new());
    assert_eq!(
        plan_batches(&[1_000; 250]),
        vec![0..100, 100..200, 200..250]
    );
    // 240 KB per batch.
    assert_eq!(
        plan_batches(&[100_000, 100_000, 100_000, 10]),
        vec![0..2, 2..4]
    );
    // An oversized message gets its own batch.
    assert_eq!(plan_batches(&[10, 300_000, 10]), vec![0..1, 1..2, 2..3]);
    assert_eq!(flush_backoff_ms(0), 0);
    assert_eq!(flush_backoff_ms(1), 5_000);
    assert_eq!(flush_backoff_ms(2), 10_000);
    assert_eq!(flush_backoff_ms(4), 40_000);
    assert_eq!(flush_backoff_ms(7), 300_000);
    assert_eq!(flush_backoff_ms(40), 300_000);
    let now = 100 * 3_600_000;
    assert!(!outbox_row_expired(7, now - 1_000, now));
    assert!(outbox_row_expired(8, now - 1_000, now));
    assert!(!outbox_row_expired(0, now - 12 * 3_600_000, now));
    assert!(outbox_row_expired(0, now - 12 * 3_600_000 - 1, now));
}

#[test]
fn flush_stops_on_systemic_failures_and_its_time_budget() {
    let t0 = 1_000_000;
    assert!(!flush_should_stop(0, t0, t0));
    assert!(!flush_should_stop(1, t0, t0 + 14_999));
    assert!(flush_should_stop(FLUSH_MAX_CONSECUTIVE_FAILURES, t0, t0));
    assert!(flush_should_stop(0, t0, t0 + FLUSH_BUDGET_MS));
    // Two worst-case sends (timeout each) plus the budget stay well inside a heartbeat interval.
    assert!(FLUSH_BUDGET_MS + 2 * QUEUE_SEND_TIMEOUT_MS as i64 <= 41_250 - 10_000);
}
