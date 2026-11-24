//! Failure classes, retries, crash policy, typing and posting results (§9.6 row `outcome`).

use girls_core::format::{render_chunks, SummaryState};
use girls_core::jobs::{
    AttachmentJob, Ctx, Delivery, Envelope, Job, JobKind, Mode, Origin, PostCont, PostContent,
    Usage,
};
use girls_core::nonce::transcript_nonce;
use girls_core::outcome::*;
use girls_core::strings::S6_GENERIC_ERROR;

const MAX: u64 = 26_214_400;

fn check(f: WorkFailure, class: FailureClass, text: &str) {
    let (c, t) = classify_failure(f);
    assert_eq!(c, class, "{f:?}");
    assert_eq!(t.render("voice-message.ogg", MAX), text, "{f:?}");
}

const S5_S9: &str = "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Attachment voice-message.ogg is larger than the configured limit of 25.0 MB.";
const S5_S10: &str =
    "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Transcription request failed.";
const S5_S11: &str = "\u{26A0}\u{FE0F} I couldn't transcribe `voice-message.ogg`: Transcription response did not contain any text.";

#[test]
fn f2_table_row_by_row() {
    use FailureClass::{Terminal, Transient};
    // att.size or body length > MAX_AUDIO_BYTES
    check(WorkFailure::TooLarge, Terminal, S5_S9);
    // CDN 403, 404, 410, other 4xx, host not allowed
    for s in [400, 403, 404, 410, 451] {
        check(WorkFailure::CdnStatus(s), Terminal, S6_GENERIC_ERROR);
    }
    check(WorkFailure::CdnHostNotAllowed, Terminal, S6_GENERIC_ERROR);
    // CDN 5xx, timeout, network
    for s in [500, 502, 503, 504] {
        check(WorkFailure::CdnStatus(s), Transient, S6_GENERIC_ERROR);
    }
    check(WorkFailure::CdnNetwork, Transient, S6_GENERIC_ERROR);
    // Signature sniff rejected
    check(WorkFailure::NotAudio, Terminal, S5_S10);
    // OpenAI unavailable after a Workers AI transient error / Empty / 3036, permanent or no route
    check(
        WorkFailure::OpenAiUnavailable(WaiMiss::Transient),
        Transient,
        S5_S10,
    );
    check(
        WorkFailure::OpenAiUnavailable(WaiMiss::Empty),
        Terminal,
        S5_S11,
    );
    check(
        WorkFailure::OpenAiUnavailable(WaiMiss::Other),
        Terminal,
        S5_S10,
    );
    // OpenAI 4xx other than 408/409/429
    for s in [400, 401, 403, 404, 413, 415, 422] {
        check(WorkFailure::OpenAiStatus(s), Terminal, S5_S10);
    }
    // OpenAI 408/409/429/5xx/timeout after its in-invocation retry
    for s in [408, 409, 429, 500, 502, 503] {
        check(WorkFailure::OpenAiStatus(s), Transient, S5_S10);
    }
    check(WorkFailure::OpenAiNetwork, Transient, S5_S10);
    // OpenAI empty text
    check(WorkFailure::OpenAiEmpty, Terminal, S5_S11);
    // Work-phase deadline, unclassified Err
    check(WorkFailure::Deadline, Transient, S6_GENERIC_ERROR);
    check(WorkFailure::Unclassified, Transient, S6_GENERIC_ERROR);
    // Summary failure never fails the job: it renders S8.
    let chunks = render_chunks("Salut", &SummaryState::Failed, false);
    assert_eq!(
        chunks,
        vec!["> Salut\nRésumé indisponible pour le moment.".to_owned()]
    );
}

#[test]
fn tries_1_2_3() {
    assert_eq!(
        retry_plan(FailureClass::Transient, 1),
        RetryPlan::Retry {
            next_try: 2,
            delay_s: 5
        }
    );
    assert_eq!(
        retry_plan(FailureClass::Transient, 2),
        RetryPlan::Retry {
            next_try: 3,
            delay_s: 20
        }
    );
    assert_eq!(retry_plan(FailureClass::Transient, 3), RetryPlan::Final);
    assert_eq!(retry_plan(FailureClass::Transient, 9), RetryPlan::Final);
    for t in 1..=3 {
        assert_eq!(retry_plan(FailureClass::Terminal, t), RetryPlan::Final);
    }
    assert_eq!(
        retry_log("1310000000000000010", 2, 5, "CDN 503"),
        "\u{267B}\u{FE0F} Retrying job for message 1310000000000000010 (try 2) in 5s: CDN 503"
    );
    assert_eq!(
        gave_up_log("1310000000000000010", 3),
        "\u{1FAA6} Job for message 1310000000000000010 gave up after 3 tries"
    );
}

#[test]
fn crash_policy() {
    for attempts in [1, 2] {
        for kind in [
            MessageType::Work,
            MessageType::Health,
            MessageType::Post,
            MessageType::Complete,
        ] {
            assert_eq!(crash_action(kind, attempts), CrashAction::Normal);
        }
    }
    for attempts in [3, 4] {
        assert_eq!(
            crash_action(MessageType::Work, attempts),
            CrashAction::TerminalCrash
        );
        assert_eq!(
            crash_action(MessageType::Post, attempts),
            CrashAction::StopPosting
        );
        assert_eq!(
            crash_action(MessageType::Health, attempts),
            CrashAction::AckWithoutReply
        );
        assert_eq!(
            crash_action(MessageType::Complete, attempts),
            CrashAction::Normal
        );
    }
    assert_eq!(
        crashed_log("1310000000000000010", 3),
        "\u{1FAA6} Job for message 1310000000000000010 crashed 3 times; answered S6"
    );
}

#[test]
fn typing_results() {
    let st = |status, code| TypingResult::Status { status, code };
    assert_eq!(
        classify_typing(st(204, None)),
        TypingAction::Proceed { refresh: true }
    );
    assert_eq!(
        classify_typing(st(401, Some(0))),
        TypingAction::TokenRejected
    );
    assert_eq!(
        classify_typing(st(403, Some(50001))),
        TypingAction::Forbidden {
            status: 403,
            code: Some(50001)
        }
    );
    assert_eq!(
        classify_typing(st(403, Some(50013))),
        TypingAction::Forbidden {
            status: 403,
            code: Some(50013)
        }
    );
    assert_eq!(
        classify_typing(st(404, Some(10003))),
        TypingAction::Forbidden {
            status: 404,
            code: Some(10003)
        }
    );
    for ignored in [
        st(429, None),
        st(500, None),
        st(502, None),
        st(503, None),
        TypingResult::Failed,
    ] {
        assert_eq!(
            classify_typing(ignored),
            TypingAction::Proceed { refresh: true },
            "{ignored:?}"
        );
    }
    assert!(typing_refresh_allowed(0, 2));
    assert!(typing_refresh_allowed(14, 28));
    assert!(!typing_refresh_allowed(15, 2));
    assert!(!typing_refresh_allowed(3, 29));
}

fn resp(status: u16, code: Option<u64>, retry_after: Option<f64>, json: bool) -> PostResponse {
    PostResponse {
        status: Some(status),
        code,
        retry_after_s: retry_after,
        json,
    }
}

fn budget(now: i64, deadline: i64, waits: u32, retry_used: bool) -> PostBudget {
    PostBudget {
        now_ms: now,
        deadline_ms: deadline,
        waits_used: waits,
        retry_used,
    }
}

#[test]
fn posting_results() {
    let roomy = budget(0, POST_PHASE_MS, 0, false);
    assert_eq!(
        classify_post(&PostResponse::ok(200), &roomy),
        PostStep::Sent
    );
    // 429 with JSON retry_after ≤ 30 s within the deadline, ≤ 3 times: wait in the invocation.
    assert_eq!(
        classify_post(&resp(429, None, Some(2.5), true), &roomy),
        PostStep::WaitAndResend { wait_ms: 2_500 }
    );
    assert_eq!(
        classify_post(&resp(429, None, Some(30.0), true), &roomy),
        PostStep::WaitAndResend { wait_ms: 30_000 }
    );
    assert_eq!(
        classify_post(
            &resp(429, None, Some(1.0), true),
            &budget(0, POST_PHASE_MS, 3, false)
        ),
        PostStep::Defer { delay_s: 1 }
    );
    // Larger retry_after, or the deadline is short: post-only continuation.
    assert_eq!(
        classify_post(&resp(429, None, Some(30.5), true), &roomy),
        PostStep::Defer { delay_s: 31 }
    );
    assert_eq!(
        classify_post(&resp(429, None, Some(900.0), true), &roomy),
        PostStep::Defer { delay_s: 300 }
    );
    assert_eq!(
        classify_post(
            &resp(429, None, Some(30.0), true),
            &budget(100_000, POST_PHASE_MS, 0, false)
        ),
        PostStep::Defer { delay_s: 30 }
    );
    // 429 without JSON (shared-IP 1015): 60 s.
    assert_eq!(
        classify_post(&resp(429, None, None, false), &roomy),
        PostStep::Defer { delay_s: 60 }
    );
    // 5xx / network: one retry after 1 s, then a continuation in 10 s.
    assert_eq!(
        classify_post(&resp(503, None, None, true), &roomy),
        PostStep::RetryAfter { wait_ms: 1_000 }
    );
    assert_eq!(
        classify_post(
            &resp(503, None, None, true),
            &budget(0, POST_PHASE_MS, 0, true)
        ),
        PostStep::Defer { delay_s: 10 }
    );
    assert_eq!(
        classify_post(&PostResponse::network(), &roomy),
        PostStep::RetryAfter { wait_ms: 1_000 }
    );
    assert_eq!(
        classify_post(&PostResponse::network(), &budget(0, POST_PHASE_MS, 0, true)),
        PostStep::Defer { delay_s: 10 }
    );
    // 401.
    assert_eq!(
        classify_post(&resp(401, Some(0), None, true), &roomy),
        PostStep::TokenRejected
    );
    // Terminal for the message.
    for (status, code) in [
        (403, 50001),
        (403, 50013),
        (400, 160002),
        (404, 10003),
        (400, 50035),
        (404, 10008),
    ] {
        assert_eq!(
            classify_post(&resp(status, Some(code), None, true), &roomy),
            PostStep::Terminal {
                status,
                code: Some(code)
            }
        );
    }
    assert_eq!(
        reply_failed_log("1310000000000000010", 403, Some(50013)),
        "\u{1F4A5} Discord reply failed for message 1310000000000000010: 403 50013"
    );
}

fn job_with(n: usize) -> Job {
    Job {
        kind: JobKind::Voice,
        origin: Origin::Auto,
        mode: Mode::Live,
        lease: "auto".to_owned(),
        unclaimed: false,
        message_id: "1310000000000000010".to_owned(),
        channel_id: "1300000000000000002".to_owned(),
        guild_id: Some("1100000000000000001".to_owned()),
        author_id: "1000000000000000042".to_owned(),
        attachments: (0..n)
            .map(|i| AttachmentJob {
                id: format!("13100000000000000{i:02}"),
                filename: format!("part{i}.ogg"),
                content_type: Some("audio/ogg".to_owned()),
                size: 100_000,
                url: format!("https://cdn.discordapp.com/attachments/1/{i}/part{i}.ogg"),
                duration_secs: Some(60.0),
                flags: 0,
                is_voice: true,
                octet_only: false,
            })
            .collect(),
        index: 1,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: None,
        created_at: 1_764_000_000_000,
        usage: Usage::default(),
    }
}

#[test]
fn rate_limit_after_chunk_2_of_4_becomes_a_post_only_continuation() {
    let job = job_with(2);
    let chunks: Vec<String> = (0..4).map(|k| format!("> chunk {k}")).collect();
    let originals: Vec<String> = (0..4)
        .map(|k| transcript_nonce(&job.message_id, job.index, k))
        .collect();
    let mut run = PostRun::new(
        &job.message_id,
        job.index,
        NonceKind::Transcript,
        chunks.clone(),
        0,
    );
    let deadline = 120_000;
    let mut now = 0;
    for k in 0..2u32 {
        let (kk, content, nonce) = run.current().unwrap();
        assert_eq!(
            (kk, content, nonce.as_str()),
            (
                k,
                chunks[k as usize].as_str(),
                originals[k as usize].as_str()
            )
        );
        assert_eq!(
            run.on_response(&PostResponse::ok(200), now, deadline),
            PostStep::Sent
        );
        now += 500;
    }
    // Chunk 2: 429 with retry_after 30 s and only 25 s of post phase left.
    now = 95_000;
    let step = run.on_response(&resp(429, None, Some(30.0), true), now, deadline);
    assert_eq!(step, PostStep::Defer { delay_s: 30 });
    let (rest, next) = run.remaining();
    assert_eq!(rest, chunks[2..].to_vec());
    assert_eq!(next, 2);

    // The continuation message carries the remaining chunks, unchanged, through the queue.
    let cont = Envelope::Post {
        job: job.clone(),
        post: PostCont {
            index: job.index,
            filename: "part1.ogg".to_owned(),
            chunks: rest,
            next,
            post_try: 2,
            delivery: Delivery::Public,
            content: PostContent::Transcript,
            usage: Usage {
                wai_neurons_est: 46.63,
                ..Usage::default()
            },
        },
    };
    let json = cont.to_json();
    assert!(json.starts_with(r#"{"v":2,"type":"post","job":{"#));
    let Envelope::Post { job: job2, post } = Envelope::parse(&json).unwrap() else {
        panic!("not a post message");
    };
    assert_eq!(job2, job);
    // Re-delivered: the same text with the same nonces.
    let mut run2 = PostRun::new(
        &job2.message_id,
        post.index,
        NonceKind::Transcript,
        post.chunks.clone(),
        post.next,
    );
    for k in 2..4u32 {
        let (kk, content, nonce) = run2.current().unwrap();
        assert_eq!(kk, k);
        assert_eq!(content, chunks[k as usize]);
        assert_eq!(nonce, originals[k as usize]);
        assert_eq!(
            run2.on_response(&PostResponse::ok(200), 0, deadline),
            PostStep::Sent
        );
    }
    assert!(run2.is_done());
    assert_eq!(run2.current(), None);
}

#[test]
fn inline_waits_are_bounded() {
    let mut run = PostRun::new(
        "1",
        0,
        NonceKind::Transcript,
        vec!["> a".to_owned(), "> b".to_owned()],
        0,
    );
    let r = resp(429, None, Some(1.0), true);
    assert_eq!(
        run.on_response(&r, 0, POST_PHASE_MS),
        PostStep::WaitAndResend { wait_ms: 1_000 }
    );
    assert_eq!(
        run.on_response(&r, 1_000, POST_PHASE_MS),
        PostStep::WaitAndResend { wait_ms: 1_000 }
    );
    assert_eq!(
        run.on_response(&PostResponse::ok(200), 2_000, POST_PHASE_MS),
        PostStep::Sent
    );
    assert_eq!(
        run.on_response(&r, 2_500, POST_PHASE_MS),
        PostStep::WaitAndResend { wait_ms: 1_000 }
    );
    // Fourth 429 in this phase: continuation.
    assert_eq!(
        run.on_response(&r, 3_500, POST_PHASE_MS),
        PostStep::Defer { delay_s: 1 }
    );
    // One 5xx retry per chunk.
    let mut run = PostRun::new("1", 0, NonceKind::Error, vec!["err".to_owned()], 0);
    assert_eq!(run.current().unwrap().2, "e10");
    assert_eq!(
        run.on_response(&resp(500, None, None, false), 0, POST_PHASE_MS),
        PostStep::RetryAfter { wait_ms: 1_000 }
    );
    assert_eq!(
        run.on_response(&resp(502, None, None, false), 1_000, POST_PHASE_MS),
        PostStep::Defer { delay_s: 10 }
    );
}

#[test]
fn menu_delivery_rules() {
    let received = 1_000_000;
    assert!(webhook_usable(received, received + 869_999));
    assert!(!webhook_usable(received, received + 870_000));
    assert!(retry_unknown_interaction(received, received + 500, 0));
    assert!(retry_unknown_interaction(received, received + 9_999, 2));
    assert!(!retry_unknown_interaction(received, received + 9_999, 3));
    assert!(!retry_unknown_interaction(received, received + 10_000, 0));
    assert_eq!(menu_target(false), MenuTarget::EditOriginal);
    assert_eq!(menu_target(true), MenuTarget::FollowUp);
    for code in [50001, 50013, 160002] {
        assert!(switches_to_private(Some(code)));
    }
    assert!(!switches_to_private(Some(10008)));
    assert!(!switches_to_private(None));
}

#[test]
fn work_envelope_keeps_ctx() {
    let job = job_with(1);
    let env = Envelope::Work {
        ctx: Ctx {
            neurons_today_est: 1234.5,
            openai_audio_seconds_today: 0.0,
            flushed_at: 1_764_000_000_000,
        },
        job,
    };
    let back = Envelope::parse(&env.to_json()).unwrap();
    assert_eq!(back, env);
}

#[test]
fn consumer_log_lines() {
    assert_eq!(TOKEN_REJECTED_LOG, "\u{1F6D1} Discord token rejected");
    assert_eq!(
        posting_log("1310000000000000010", "voice-message.ogg"),
        "\u{1F4E4} Posting transcript for message 1310000000000000010 attachment voice-message.ogg"
    );
    assert_eq!(
        transcription_error_log("a.ogg", "Transcription request failed."),
        "\u{26A0}\u{FE0F} Transcription error for a.ogg: Transcription request failed."
    );
    assert_eq!(
        unexpected_error_log("a.ogg", "CDN 503"),
        "\u{1F4A5} Unexpected error while processing a.ogg: CDN 503"
    );
    assert_eq!(
        summary_error_log("1", "Summary request failed."),
        "\u{1F4DD} Summary error for message 1: Summary request failed."
    );
    assert_eq!(
        forbidden_channel_log("1300000000000000002", 403, Some(50013)),
        "\u{1F9F1} Channel 1300000000000000002 forbids replies (403/50013); skipping it for 1 h"
    );
    assert_eq!(
        forbidden_channel_log("c", 404, None),
        "\u{1F9F1} Channel c forbids replies (404/-); skipping it for 1 h"
    );
    assert_eq!(
        not_audio_log("program.exe"),
        "\u{1F9EA} program.exe is not audio (signature check); skipped AI"
    );
    assert_eq!(
        host_not_allowed_log("evil.example"),
        "\u{1F6D1} Attachment host evil.example not allowed"
    );
    assert_eq!(
        health_reply_log("9"),
        "\u{1FA7A} Health reply for message 9"
    );
    assert_eq!(
        outbox_dropped_log("9"),
        "\u{1FAA6} Outbox row for message 9 dropped"
    );
    assert_eq!(
        shadow_job_log(
            "9",
            "workers-ai",
            812,
            11.9,
            402,
            &SummaryState::Ok("x".to_owned())
        ),
        "\u{1F47B} Shadow job 9: workers-ai 812 ms, 11.9s audio, 402 chars, summary ok"
    );
    assert_eq!(
        shadow_job_log("9", "openai", 0, 3.0, 10, &SummaryState::NotRequested),
        "\u{1F47B} Shadow job 9: openai 0 ms, 3.0s audio, 10 chars, summary not requested"
    );
    assert_eq!(
        shadow_noop_log("reply"),
        "\u{1F47B} Shadow mode: skipped reply"
    );
    assert!(openai_cap_log().starts_with("\u{1F6A6} OPENAI_DAILY_AUDIO_MINUTES_CAP reached"));
    assert!(CLAIM_STORE_UNAVAILABLE_LOG.starts_with("\u{26A0}\u{FE0F} Claim store unavailable"));
}

#[test]
fn health_reply_run_uses_the_health_nonce() {
    let mut run = PostRun::new(
        "1310000000000000060",
        0,
        NonceKind::Health,
        vec![girls_core::strings::S4_HEALTH_REPLY.to_owned()],
        0,
    );
    assert_eq!(run.current().unwrap().2, "h1310000000000000060");
    assert_eq!(
        run.on_response(&PostResponse::ok(200), 0, POST_PHASE_MS),
        PostStep::Sent
    );
    assert!(run.is_done());
}

#[test]
fn menu_public_post_stop_resolves_original() {
    let link = "https://discord.com/channels/g/c/m".to_owned();
    // Nothing published (for example 404 10008: the target was deleted) → S6 in @original.
    assert_eq!(
        menu_notice_after_public_stop(true, true, false, false, None),
        Some(MenuNotice::Failed)
    );
    // Part of it published → N4 with the first reply's link.
    assert_eq!(
        menu_notice_after_public_stop(true, true, false, true, Some(link.clone())),
        Some(MenuNotice::Published(link.clone()))
    );
    // @original already used, automatic jobs, private delivery and error posts: nothing to do.
    assert_eq!(
        menu_notice_after_public_stop(true, true, true, false, None),
        None
    );
    assert_eq!(
        menu_notice_after_public_stop(false, true, false, false, None),
        None
    );
    assert_eq!(
        menu_notice_after_public_stop(true, false, false, false, None),
        None
    );
    // Delivered without a known link: no N4 can be built and S6 would be wrong.
    assert_eq!(
        menu_notice_after_public_stop(true, true, false, true, None),
        None
    );
}
