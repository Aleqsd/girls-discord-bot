//! Queue consumer of `girls-transcribe` (design F2 work/post phases, F3 health replies, F5 menu
//! delivery, F11 crash policy). One attachment per invocation; every error is caught: classified
//! failures retry through **new** messages, so `attempts() > 1` always means a crash.

use std::cell::RefCell;

use futures_util::future::{join, select, Either};
use futures_util::pin_mut;
use girls_core::caps::{openai_audio_available, spend_today, HourlyGate, SpendLedger, SpendToday};
use girls_core::claims::{
    CompleteRequest, Phase, ProgressRequest, ProgressResponse, ProgressResult, OUTCOME_FAILED,
    OUTCOME_PRIVATE, OUTCOME_PUBLIC,
};
use girls_core::config::{Config, WhisperInput};
use girls_core::container::{duration_log, HEAD_BYTES};
use girls_core::detect::{mime_for, sniff_audio, url_host};
use girls_core::discord_errors::pacing_delay_ms;
use girls_core::format::{render_chunks, sanitize_summary, summary_requested, SummaryState};
use girls_core::jobs::{
    spend_key, wrap_work, AttachmentJob, Ctx, Delivery, Envelope, Job, JobKind, Origin, PostCont,
    PostContent, ReplyRef, Usage, MAX_POST_TRIES, MAX_TRIES,
};
use girls_core::openai::{summary_failed_log, usage_log, usage_log_key, TranscriptionText};
use girls_core::outcome::{
    classify_failure, classify_typing, crash_action, crashed_log, forbidden_channel_log,
    gave_up_log, host_not_allowed_log, menu_notice_after_public_stop, menu_target, not_audio_log,
    openai_cap_log, posting_log, reply_failed_log, retry_log, retry_unknown_interaction,
    shadow_job_log, summary_error_log, switches_to_private, transcription_error_log,
    typing_refresh_allowed, unexpected_error_log, webhook_usable, CrashAction, FailureClass,
    MenuNotice, MenuTarget, MessageType, NonceKind, PostResponse, PostRun, PostStep, RetryPlan,
    TypingAction, TypingResult, UserText, WaiMiss, WorkFailure, POST_PHASE_MS, TOKEN_REJECTED_LOG,
    TYPING_REFRESH_MS, WORK_PHASE_MS,
};
use girls_core::payloads::{
    channel_reply, ephemeral_followup, transcript_chunk_flags, webhook_edit, FLAG_SUPPRESS_EMBEDS,
};
use girls_core::strings::{
    n2_already_done, n4_published, N3_IN_PROGRESS, N8_DAILY_CAP, S4_HEALTH_REPLY, S6_GENERIC_ERROR,
};
use girls_core::whisper::{
    classify_wai_error, gemma_spend, gemma_text, interpret_wai, openai_transcription_timeout_ms,
    summary_plan, transcribed_log, transcription_route, wai_fallback_log, whisper_neurons,
    whisper_timeout_ms, TranscriptionRoute, WaiIsolateState, WaiResult, GEMMA_TIMEOUT_MS,
    QUOTA_LOG,
};
use worker::{
    Env, MessageBatch, MessageBuilder, MessageExt, Method, QueueContentType,
    QueueRetryOptionsBuilder, RawMessage,
};

use crate::discord::{created_message_ids, ApiResponse, Discord, FetchTransport};
use crate::env;
use crate::gateway_do;
use crate::log;
use crate::media::{self, Buffer, ProbeSource};
use crate::net::{Budget, NetError, Resp};
use crate::openai::{OpenAi, TranscribeInput};
use crate::time::{self, now_ms};
use crate::wai::{self, WhisperAudio};

/// `/progress` timeout (W3, P1): the DO is unreachable → continue (fail open).
const PROGRESS_TIMEOUT_MS: u64 = 3_000;
/// `/complete` timeout per try.
const COMPLETE_TIMEOUT_MS: u64 = 5_000;
/// Delay of a deferred `complete` message and of the consumer retry when it cannot be sent.
const DEFERRED_COMPLETE_DELAY_S: u32 = 30;
/// Retry delay of a `complete` message whose `/complete` failed.
const COMPLETE_MESSAGE_RETRY_S: u32 = 60;
/// Retry delay when a classified retry message cannot be sent (rare miscount accepted).
const RETRY_SEND_FALLBACK_S: u32 = 20;

thread_local! {
    /// Workers AI quota / paid-only state of this isolate.
    static WAI_STATE: RefCell<WaiIsolateState> = RefCell::new(WaiIsolateState::default());
    /// Spend this isolate caused today and when the DO learnt it (F2 W9 "isolate-local additions").
    static LEDGER: RefCell<SpendLedger> = RefCell::new(SpendLedger::default());
    /// Once-per-hour log gates (OpenAI cap, forbidden channels).
    static LOG_GATE: RefCell<HourlyGate> = RefCell::new(HourlyGate::default());
}

/// Today's spend for a job with this `ctx`: the DO's totals plus what it could not know yet.
fn spend_seen(ctx: &Ctx) -> SpendToday {
    let now = now_ms();
    LEDGER.with(|l| spend_today(ctx, &l.borrow(), now))
}

/// Records spend of the attachment run `key`; returns the entry id.
fn charge(key: &str, openai_seconds: f64, neurons: f64) -> u64 {
    LEDGER.with(|l| l.borrow_mut().add(key, now_ms(), openai_seconds, neurons))
}

fn settle_charge(id: u64, openai_seconds: f64, neurons: f64) {
    LEDGER.with(|l| l.borrow_mut().set(id, openai_seconds, neurons));
}

/// A `/complete` carrying the spend of `key` succeeded.
fn spend_confirmed(key: &str) {
    LEDGER.with(|l| l.borrow_mut().confirm(key, now_ms()));
}

/// The spend of `key` left in a queue message that becomes visible after `delay_s`.
fn spend_handed_off(key: &str, delay_s: u32) {
    let at = now_ms().saturating_add(i64::from(delay_s) * 1_000);
    LEDGER.with(|l| l.borrow_mut().hand_off(key, at));
}

fn gate_allows(key: &str) -> bool {
    LOG_GATE.with(|g| g.borrow_mut().allow(key, now_ms()))
}

/// Everything one invocation shares.
struct Run<'a> {
    env: &'a Env,
    cfg: &'a Config,
    budget: Budget,
    discord: Discord<FetchTransport>,
}

impl<'a> Run<'a> {
    fn new(env: &'a Env, cfg: &'a Config, shadow: bool) -> Self {
        let budget = Budget::default();
        let discord = Discord::new(
            FetchTransport {
                budget: budget.clone(),
            },
            &cfg.discord_api_base,
            env::secret(env, "DISCORD_BOT_TOKEN"),
            shadow,
        );
        Self {
            env,
            cfg,
            budget,
            discord,
        }
    }
}

/// Consumer entrypoint: batches have one message (`max_batch_size: 1`), each acked or retried here.
pub async fn handle_batch(batch: &MessageBatch<String>, env: &Env) {
    let cfg = env::config(env);
    for msg in batch.raw_iter() {
        handle(env, &cfg, &msg).await;
    }
}

fn body_text(msg: &RawMessage) -> String {
    let body = msg.body();
    match body.as_string() {
        Some(s) => s,
        None => js_sys::JSON::stringify(&body)
            .ok()
            .and_then(|s| s.as_string())
            .unwrap_or_default(),
    }
}

async fn handle(env: &Env, cfg: &Config, msg: &RawMessage) {
    let envelope = match Envelope::parse(&body_text(msg)) {
        Ok(e) => e,
        Err(e) => {
            log::error(format!(
                "\u{1F9E9} Unreadable queue message {}: {e}",
                msg.id()
            ));
            msg.ack();
            return;
        }
    };
    match envelope {
        Envelope::Work { ctx, job } => match job.kind {
            JobKind::Voice => work_voice(env, cfg, msg, ctx, job).await,
            JobKind::Health => work_health(env, cfg, msg, ctx, job).await,
        },
        Envelope::Post { job, post } => post_only(env, cfg, msg, job, post).await,
        Envelope::Complete { complete } => deferred_complete(env, msg, complete).await,
    }
}

// ---------------------------------------------------------------------------------------------
// Queue sends
// ---------------------------------------------------------------------------------------------

async fn queue_send(env: &Env, body: String, delay_s: u32) -> Result<(), String> {
    let queue = env.queue("JOBS").map_err(|e| e.to_string())?;
    let mut builder = MessageBuilder::new(body).content_type(QueueContentType::Text);
    if delay_s > 0 {
        builder = builder.delay_seconds(delay_s);
    }
    queue.send(builder.build()).await.map_err(|e| e.to_string())
}

fn retry_later(msg: &RawMessage, delay_s: u32) {
    msg.retry_with_options(
        &QueueRetryOptionsBuilder::new()
            .with_delay_seconds(delay_s)
            .build(),
    );
}

/// A classified retry: the same job with `try + 1`, as a **new** message that carries this try's
/// spend, so the attachment's `/complete` reports every try.
#[allow(clippy::too_many_arguments)]
async fn send_retry(
    run: &Run<'_>,
    msg: &RawMessage,
    ctx: &Ctx,
    job: &Job,
    spent: &Usage,
    next_try: u32,
    delay_s: u32,
) {
    let mut next = job.next_try(spent);
    next.try_n = next_try;
    match queue_send(run.env, wrap_work(ctx, &next.to_json()), delay_s).await {
        Ok(()) => {
            spend_handed_off(&job.spend_key(), delay_s);
            msg.ack();
        }
        Err(e) => {
            log::error(format!(
                "\u{1F4A5} Could not enqueue the retry for message {}: {e}",
                job.message_id
            ));
            retry_later(msg, RETRY_SEND_FALLBACK_S);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// DO calls: /progress and /complete
// ---------------------------------------------------------------------------------------------

enum Gate {
    Continue,
    Stop,
}

async fn progress(run: &Run<'_>, job: &mut Job, phase: Phase) -> Gate {
    let req = ProgressRequest {
        message_id: job.message_id.clone(),
        lease: job.lease.clone(),
        index: job.index,
        phase,
        unclaimed: job.unclaimed,
    };
    let body = serde_json::to_string(&req).unwrap_or_default();
    let answer = gateway_do::call(
        run.env,
        Method::Post,
        "/progress",
        Some(body),
        PROGRESS_TIMEOUT_MS,
    )
    .await
    .ok()
    .filter(|(status, _)| *status == 200)
    .and_then(|(_, text)| serde_json::from_str::<ProgressResponse>(&text).ok());
    let Some(answer) = answer else {
        log::warn(format!(
            "\u{26A0}\u{FE0F} Claim store unreachable at /progress for message {}; continuing",
            job.message_id
        ));
        return Gate::Continue;
    };
    match answer.result {
        ProgressResult::Ok => {
            // A late claim makes the job an ordinary claimed job.
            job.unclaimed = false;
            Gate::Continue
        }
        ProgressResult::Skip => Gate::Stop,
        ProgressResult::Superseded => {
            if job.unclaimed {
                notify_original(run, job, N3_IN_PROGRESS.to_owned()).await;
            }
            Gate::Stop
        }
        ProgressResult::Done => {
            if job.unclaimed {
                if let Some(link) = answer.link.as_deref() {
                    notify_original(run, job, n2_already_done(link)).await;
                }
            }
            Gate::Stop
        }
        ProgressResult::Capped => {
            notify_original(run, job, N8_DAILY_CAP.to_owned()).await;
            Gate::Stop
        }
    }
}

/// Best-effort `PATCH @original` for an unclaimed menu job that is not going to run.
async fn notify_original(run: &Run<'_>, job: &Job, content: String) {
    let Some(i) = &job.interaction else { return };
    if !webhook_usable(i.received_at, now_ms()) {
        return;
    }
    let _ = run
        .discord
        .edit_original(&i.application_id, &i.token, webhook_edit(&content))
        .await;
}

fn complete_key(req: &CompleteRequest) -> String {
    spend_key(&req.message_id, req.index, &req.lease)
}

/// `/complete` (3 tries), else a deferred `complete` message, else the consumer retries.
async fn send_complete(env: &Env, msg: &RawMessage, req: CompleteRequest) {
    let body = serde_json::to_string(&req).unwrap_or_default();
    let key = complete_key(&req);
    for _ in 0..3 {
        if let Ok((200, _)) = gateway_do::call(
            env,
            Method::Post,
            "/complete",
            Some(body.clone()),
            COMPLETE_TIMEOUT_MS,
        )
        .await
        {
            spend_confirmed(&key);
            msg.ack();
            return;
        }
    }
    log::warn(format!(
        "\u{26A0}\u{FE0F} Claim store unreachable at /complete for message {}; deferring it",
        req.message_id
    ));
    let message_id = req.message_id.clone();
    match queue_send(
        env,
        Envelope::Complete { complete: req }.to_json(),
        DEFERRED_COMPLETE_DELAY_S,
    )
    .await
    {
        Ok(()) => {
            spend_handed_off(&key, DEFERRED_COMPLETE_DELAY_S);
            msg.ack();
        }
        Err(e) => {
            log::error(format!(
                "\u{1F4A5} Could not defer /complete for message {message_id}: {e}"
            ));
            retry_later(msg, DEFERRED_COMPLETE_DELAY_S);
        }
    }
}

/// A deferred `complete` message (no AI work; the crash policy does not apply).
async fn deferred_complete(env: &Env, msg: &RawMessage, req: CompleteRequest) {
    let body = serde_json::to_string(&req).unwrap_or_default();
    for _ in 0..2 {
        if let Ok((200, _)) = gateway_do::call(
            env,
            Method::Post,
            "/complete",
            Some(body.clone()),
            COMPLETE_TIMEOUT_MS,
        )
        .await
        {
            spend_confirmed(&complete_key(&req));
            msg.ack();
            return;
        }
    }
    retry_later(msg, COMPLETE_MESSAGE_RETRY_S);
}

/// Reports one attachment: outcome, first reply, usage and the continuation for the next one.
#[allow(clippy::too_many_arguments)]
async fn complete_attachment(
    run: &Run<'_>,
    msg: &RawMessage,
    job: &Job,
    outcome: u8,
    reply: Option<ReplyRef>,
    mut usage: Usage,
    stop_here: bool,
    forbidden_channel: Option<String>,
) {
    if outcome & OUTCOME_FAILED != 0 {
        usage.failures = usage.failures.saturating_add(1);
    }
    // The spend of earlier classified tries travels with the job.
    usage.add(&job.usage);
    let first_reply = job.first_reply.clone().or(reply);
    let is_final = stop_here || !job.has_next();
    let continuation = if is_final {
        None
    } else {
        job.continuation(first_reply.clone(), job.original_used)
    };
    let req = CompleteRequest {
        message_id: job.message_id.clone(),
        lease: job.lease.clone(),
        index: job.index,
        is_final,
        outcome,
        reply: first_reply,
        usage,
        continuation,
        shadow: job.is_shadow(),
        kind: job.kind,
        origin: job.origin,
        forbidden_channel,
    };
    send_complete(run.env, msg, req).await;
}

// ---------------------------------------------------------------------------------------------
// Posting (P2, P3) and menu delivery (F5)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sink {
    /// `POST /channels/{id}/messages` as a reply.
    Channel,
    /// Interaction webhooks: `@original` first, then ephemeral follow-ups.
    Webhook,
}

enum PostEnd {
    Done {
        reply: Option<ReplyRef>,
        delivered: bool,
    },
    Deferred {
        delay_s: u32,
        remaining: Vec<String>,
        next: u32,
        reply: Option<ReplyRef>,
        delivered: bool,
    },
    Terminal {
        status: u16,
        code: Option<u64>,
        reply: Option<ReplyRef>,
        delivered: bool,
    },
    TokenRejected {
        reply: Option<ReplyRef>,
        delivered: bool,
    },
    /// The first public chunk of a menu job failed with 50001 / 50013 / 160002.
    SwitchToPrivate,
    /// The interaction token is expired or unknown: nothing more can be delivered privately.
    WebhookGone { delivered: bool },
}

fn nonce_kind(content: PostContent) -> NonceKind {
    match content {
        PostContent::Transcript => NonceKind::Transcript,
        PostContent::Error => NonceKind::Error,
    }
}

/// Errors of menu jobs always go through the interaction; transcripts follow the delivery.
fn sink_for(job: &Job, delivery: Delivery, content: PostContent) -> Sink {
    match (job.origin, content, delivery) {
        (Origin::Auto, _, _) => Sink::Channel,
        (Origin::Menu, PostContent::Error, _) | (Origin::Menu, _, Delivery::Private) => {
            Sink::Webhook
        }
        (Origin::Menu, PostContent::Transcript, Delivery::Public) => Sink::Channel,
    }
}

fn outcome_bit(delivery: Delivery, content: PostContent, delivered: bool) -> u8 {
    match (content, delivered, delivery) {
        (PostContent::Transcript, true, Delivery::Public) => OUTCOME_PUBLIC,
        (PostContent::Transcript, true, Delivery::Private) => OUTCOME_PRIVATE,
        _ => OUTCOME_FAILED,
    }
}

async fn send_one(
    run: &Run<'_>,
    job: &Job,
    sink: Sink,
    nonce_kind: NonceKind,
    k: u32,
    content: &str,
    nonce: &str,
) -> Result<ApiResponse, NetError> {
    match sink {
        Sink::Channel => {
            let flags = match nonce_kind {
                NonceKind::Transcript => transcript_chunk_flags(k),
                NonceKind::Error | NonceKind::Health => FLAG_SUPPRESS_EMBEDS,
            };
            let body = channel_reply(content, &job.reply_target(), nonce, flags);
            run.discord.create_message(&job.channel_id, body).await
        }
        Sink::Webhook => {
            let Some(i) = &job.interaction else {
                return Err(NetError::Network("menu job without interaction".to_owned()));
            };
            match menu_target(job.original_used) {
                MenuTarget::EditOriginal => {
                    run.discord
                        .edit_original(&i.application_id, &i.token, webhook_edit(content))
                        .await
                }
                MenuTarget::FollowUp => {
                    run.discord
                        .followup(&i.application_id, &i.token, ephemeral_followup(content))
                        .await
                }
            }
        }
    }
}

/// Sends the chunks of `run_state` in order with pacing, in-invocation waits and the P3 rules.
async fn post_chunks(
    run: &Run<'_>,
    job: &mut Job,
    sink: Sink,
    mut pr: PostRun,
    deadline: i64,
) -> PostEnd {
    let mut reply: Option<ReplyRef> = None;
    let mut delivered = false;
    let mut unknown_retries = 0u32;
    let mut pace_until = 0i64;
    loop {
        let Some((k, content, nonce)) = pr.current() else {
            return PostEnd::Done { reply, delivered };
        };
        let content = content.to_owned();
        let now = now_ms();
        if sink == Sink::Webhook {
            let usable = job
                .interaction
                .as_ref()
                .is_some_and(|i| webhook_usable(i.received_at, now));
            if !usable {
                return PostEnd::WebhookGone { delivered };
            }
        }
        if pace_until > now {
            if pace_until.saturating_add(1_000) >= deadline {
                let (remaining, next) = pr.remaining();
                let delay_s = u32::try_from((pace_until - now + 999) / 1000)
                    .unwrap_or(1)
                    .max(1);
                return PostEnd::Deferred {
                    delay_s,
                    remaining,
                    next,
                    reply,
                    delivered,
                };
            }
            time::sleep_ms(u64::try_from(pace_until - now).unwrap_or(0)).await;
        }
        let resp = send_one(run, job, sink, pr.nonce_kind, k, &content, &nonce).await;
        if let Ok(r) = &resp {
            if let Some(ms) = pacing_delay_ms(&r.rate) {
                pace_until = now_ms().saturating_add(i64::try_from(ms).unwrap_or(0));
            }
            if sink == Sink::Webhook && !r.is_success() {
                match r.error_code() {
                    Some(10062) => {
                        let retry = job.interaction.as_ref().is_some_and(|i| {
                            retry_unknown_interaction(i.received_at, now_ms(), unknown_retries)
                        });
                        if retry {
                            unknown_retries += 1;
                            time::sleep_ms(1_000).await;
                            continue;
                        }
                        return PostEnd::WebhookGone { delivered };
                    }
                    Some(50027) => return PostEnd::WebhookGone { delivered },
                    _ => {}
                }
            }
        }
        let post_resp = match &resp {
            Ok(r) => r.post_response(),
            Err(_) => PostResponse::network(),
        };
        match pr.on_response(&post_resp, now_ms(), deadline) {
            PostStep::Sent => {
                delivered = true;
                match sink {
                    Sink::Channel => {
                        if reply.is_none() {
                            if let Some((message_id, channel_id)) = resp
                                .as_ref()
                                .ok()
                                .and_then(|r| created_message_ids(&r.body))
                            {
                                reply = Some(ReplyRef {
                                    guild_id: job.guild_id.clone(),
                                    channel_id,
                                    message_id,
                                });
                            }
                        }
                    }
                    Sink::Webhook => job.original_used = true,
                }
            }
            PostStep::WaitAndResend { wait_ms } | PostStep::RetryAfter { wait_ms } => {
                time::sleep_ms(wait_ms).await;
            }
            PostStep::Defer { delay_s } => {
                let (remaining, next) = pr.remaining();
                return PostEnd::Deferred {
                    delay_s,
                    remaining,
                    next,
                    reply,
                    delivered,
                };
            }
            PostStep::TokenRejected => return PostEnd::TokenRejected { reply, delivered },
            PostStep::Terminal { status, code } => {
                let first_public_chunk = job.origin == Origin::Menu
                    && sink == Sink::Channel
                    && pr.nonce_kind == NonceKind::Transcript
                    && k == 0;
                if first_public_chunk && switches_to_private(code) {
                    return PostEnd::SwitchToPrivate;
                }
                return PostEnd::Terminal {
                    status,
                    code,
                    reply,
                    delivered,
                };
            }
        }
    }
}

/// Delivers chunks for the current attachment; a refused first public chunk of a menu job switches
/// the attachment to private delivery.
async fn deliver(
    run: &Run<'_>,
    job: &mut Job,
    content: PostContent,
    delivery: Delivery,
    chunks: Vec<String>,
    first_k: u32,
    deadline: i64,
) -> (PostEnd, Delivery) {
    let kind = nonce_kind(content);
    let sink = sink_for(job, delivery, content);
    let pr = PostRun::new(&job.message_id, job.index, kind, chunks.clone(), first_k);
    let end = post_chunks(run, job, sink, pr, deadline).await;
    if matches!(end, PostEnd::SwitchToPrivate) {
        log::warn(format!(
            "\u{1F512} Cannot reply publicly for message {}; sending the transcript privately",
            job.message_id
        ));
        let pr = PostRun::new(&job.message_id, job.index, kind, chunks, first_k);
        let end = post_chunks(run, job, Sink::Webhook, pr, deadline).await;
        return (end, Delivery::Private);
    }
    (end, delivery)
}

/// The delivery of a job's transcripts: public replies, or the interaction for private menu jobs.
fn job_delivery(job: &Job) -> Delivery {
    match &job.interaction {
        Some(i) if job.origin == Origin::Menu && !i.public => Delivery::Private,
        _ => Delivery::Public,
    }
}

/// After a public menu post: `PATCH @original` with N4 and the link (best effort, once per job).
async fn publish_notice(run: &Run<'_>, job: &mut Job, reply: Option<&ReplyRef>) {
    if job.origin != Origin::Menu || job.original_used {
        return;
    }
    let Some(link) = job.first_reply.as_ref().or(reply).map(ReplyRef::link) else {
        return;
    };
    let Some(i) = job.interaction.clone() else {
        return;
    };
    let body = webhook_edit(&n4_published(&link));
    let mut retries = 0u32;
    loop {
        if !webhook_usable(i.received_at, now_ms()) {
            return;
        }
        match run
            .discord
            .edit_original(&i.application_id, &i.token, body.clone())
            .await
        {
            Ok(r) if r.is_success() => {
                job.original_used = true;
                return;
            }
            Ok(r)
                if r.error_code() == Some(10062)
                    && retry_unknown_interaction(i.received_at, now_ms(), retries) =>
            {
                retries += 1;
                time::sleep_ms(1_000).await;
            }
            _ => return,
        }
    }
}

/// A Transcrire job whose public transcript post stopped early still answers its deferred
/// interaction (F5 error rule): N4 with the link when part of it went out, else S6 in `@original`.
async fn resolve_menu_after_public_stop(
    run: &Run<'_>,
    job: &mut Job,
    content: PostContent,
    delivery: Delivery,
    delivered: bool,
    reply: Option<&ReplyRef>,
) {
    let link = job.first_reply.as_ref().or(reply).map(ReplyRef::link);
    let notice = menu_notice_after_public_stop(
        job.origin == Origin::Menu,
        content == PostContent::Transcript && delivery == Delivery::Public,
        job.original_used,
        delivered,
        link,
    );
    match notice {
        Some(MenuNotice::Published(_)) => publish_notice(run, job, reply).await,
        Some(MenuNotice::Failed) => {
            notify_original(run, job, S6_GENERIC_ERROR.to_owned()).await;
            job.original_used = true;
        }
        None => {}
    }
}

/// Ends the post phase of one attachment: `/complete`, a post-only continuation, or a terminal stop.
#[allow(clippy::too_many_arguments)]
async fn settle(
    run: &Run<'_>,
    msg: &RawMessage,
    mut job: Job,
    filename: &str,
    end: PostEnd,
    delivery: Delivery,
    content: PostContent,
    usage: Usage,
    post_try: u32,
    delivered_before: bool,
) {
    match end {
        PostEnd::Done { reply, delivered } => {
            let delivered = delivered || delivered_before;
            if content == PostContent::Transcript && delivery == Delivery::Public && delivered {
                publish_notice(run, &mut job, reply.as_ref()).await;
            }
            let outcome = outcome_bit(delivery, content, delivered);
            complete_attachment(run, msg, &job, outcome, reply, usage, false, None).await;
        }
        PostEnd::Deferred {
            delay_s,
            remaining,
            next,
            reply,
            delivered,
        } => {
            let delivered = delivered || delivered_before;
            if job.first_reply.is_none() {
                job.first_reply = reply.clone();
            }
            if post_try >= MAX_POST_TRIES {
                log::error(format!(
                    "\u{1FAA6} Posting for message {} gave up after {post_try} post tries",
                    job.message_id
                ));
                resolve_menu_after_public_stop(
                    run,
                    &mut job,
                    content,
                    delivery,
                    delivered,
                    reply.as_ref(),
                )
                .await;
                let outcome = outcome_bit(delivery, content, delivered);
                complete_attachment(run, msg, &job, outcome, reply, usage, false, None).await;
                return;
            }
            log::warn(format!(
                "\u{267B}\u{FE0F} Posting for message {} continues in {delay_s}s (chunk {next})",
                job.message_id
            ));
            let post = PostCont {
                index: job.index,
                filename: filename.to_owned(),
                chunks: remaining,
                next,
                post_try: post_try.saturating_add(1),
                delivery,
                content,
                usage,
            };
            let key = job.spend_key();
            let body = Envelope::Post { job, post }.to_json();
            match queue_send(run.env, body, delay_s).await {
                Ok(()) => {
                    spend_handed_off(&key, delay_s);
                    msg.ack();
                }
                Err(e) => {
                    log::error(format!(
                        "\u{1F4A5} Could not enqueue a post continuation: {e}"
                    ));
                    retry_later(msg, delay_s.max(10));
                }
            }
        }
        PostEnd::Terminal {
            status,
            code,
            reply,
            delivered,
        } => {
            log::error(reply_failed_log(&job.message_id, status, code));
            let delivered = delivered || delivered_before;
            resolve_menu_after_public_stop(
                run,
                &mut job,
                content,
                delivery,
                delivered,
                reply.as_ref(),
            )
            .await;
            let outcome = outcome_bit(delivery, content, delivered);
            complete_attachment(run, msg, &job, outcome, reply, usage, true, None).await;
        }
        PostEnd::TokenRejected { reply, delivered } => {
            log::error(TOKEN_REJECTED_LOG);
            let delivered = delivered || delivered_before;
            // Interaction webhooks need no bot token: the deferred answer can still be resolved.
            resolve_menu_after_public_stop(
                run,
                &mut job,
                content,
                delivery,
                delivered,
                reply.as_ref(),
            )
            .await;
            let outcome = outcome_bit(delivery, content, delivered);
            complete_attachment(run, msg, &job, outcome, reply, usage, true, None).await;
        }
        PostEnd::WebhookGone { delivered } => {
            log::warn(format!(
                "\u{231B} Interaction token unusable for message {}; private delivery stopped",
                job.message_id
            ));
            let outcome = outcome_bit(delivery, content, delivered || delivered_before);
            complete_attachment(run, msg, &job, outcome, None, usage, false, None).await;
        }
        PostEnd::SwitchToPrivate => {
            // `deliver` already retried privately; reaching here means nothing was delivered.
            complete_attachment(run, msg, &job, OUTCOME_FAILED, None, usage, false, None).await;
        }
    }
}

/// Final failure of an attachment: S5 / S6 through the delivery rules, then `/complete failed`.
async fn fail_attachment(
    run: &Run<'_>,
    msg: &RawMessage,
    mut job: Job,
    att: &AttachmentJob,
    text: UserText,
    usage: Usage,
) {
    let content = text.render(&att.filename, run.cfg.max_audio_bytes);
    let deadline = now_ms() + POST_PHASE_MS;
    let delivery = job_delivery(&job);
    let (end, delivery) = deliver(
        run,
        &mut job,
        PostContent::Error,
        delivery,
        vec![content],
        0,
        deadline,
    )
    .await;
    settle(
        run,
        msg,
        job,
        &att.filename,
        end,
        delivery,
        PostContent::Error,
        usage,
        1,
        false,
    )
    .await;
}

// ---------------------------------------------------------------------------------------------
// Work phase (W3–W12)
// ---------------------------------------------------------------------------------------------

enum Failure {
    Work(WorkFailure),
    TokenRejected,
    Forbidden { status: u16, code: Option<u64> },
}

struct Transcribed {
    text: String,
    provider: &'static str,
    ms: i64,
    audio_secs: f64,
}

enum Audio {
    Buffer(Buffer),
    Open(Resp),
}

enum FirstStep {
    /// The head window: the W7 signature sniff of an octet-only file, and the start of the container
    /// probe of a file going to OpenAI.
    Head(Result<Option<Vec<u8>>, WorkFailure>),
    /// The audio for Workers AI.
    Audio(Result<Audio, WorkFailure>),
    /// Nothing to fetch: OpenAI is the route and it cannot be used (shadow mode, or the cap is
    /// reached whatever the file's duration).
    Nothing,
}

/// Stops a CDN download started by the joined first step when the typing check ends the job.
fn cancel_first(first: &FirstStep) {
    if let FirstStep::Audio(Ok(Audio::Open(resp))) = first {
        resp.cancel();
    }
}

/// W9: OpenAI is unavailable in shadow mode and when today's known spend plus `cost_seconds` would
/// pass `OPENAI_DAILY_AUDIO_MINUTES_CAP` (spend the DO already counted is not added twice).
fn openai_available(run: &Run<'_>, ctx: &Ctx, cost_seconds: f64, shadow: bool) -> bool {
    if shadow {
        return false;
    }
    openai_audio_available(
        run.cfg.caps.openai_daily_audio_minutes,
        spend_seen(ctx).openai_seconds,
        0.0,
        cost_seconds,
    )
}

/// Downloads (base64 mode) or opens (stream mode) the audio for Workers AI (`Content-Length` checked
/// against the limit). An OpenAI upload fetches its own body once the cost check passed.
async fn fetch_audio(run: &Run<'_>, att: &AttachmentJob) -> Result<Audio, WorkFailure> {
    let cfg = run.cfg;
    let max = cfg.max_audio_bytes;
    match cfg.whisper_audio_input {
        WhisperInput::Base64 => media::download(&att.url, max, &run.budget)
            .await
            .map(Audio::Buffer),
        WhisperInput::Stream => {
            let resp =
                media::open(&att.url, whisper_timeout_ms(att.est_minutes()), &run.budget).await?;
            if resp.content_length().is_some_and(|len| len > max) {
                resp.cancel();
                return Err(WorkFailure::TooLarge);
            }
            Ok(Audio::Open(resp))
        }
    }
}

/// Size of the head window: the whole file when it is smaller.
fn head_len(att: &AttachmentJob) -> u64 {
    if att.size == 0 {
        HEAD_BYTES
    } else {
        att.size.min(HEAD_BYTES)
    }
}

async fn typing_refresher(run: &Run<'_>, channel_id: &str) {
    let mut sent = 0u32;
    loop {
        time::sleep_ms(TYPING_REFRESH_MS as u64).await;
        if !typing_refresh_allowed(sent, run.budget.used()) {
            std::future::pending::<()>().await;
        }
        let _ = run.discord.typing(channel_id).await;
        sent += 1;
    }
}

/// W4–W10 for one attachment; returns the transcript or the failure, and the spend.
async fn transcribe(
    run: &Run<'_>,
    ctx: &Ctx,
    job: &Job,
    att: &AttachmentJob,
    deadline: i64,
) -> (Result<Transcribed, Failure>, Usage) {
    let cfg = run.cfg;
    let mut usage = Usage::default();
    // W4: size pre-check and host allow-list, no download.
    if att.size > cfg.max_audio_bytes {
        return (Err(Failure::Work(WorkFailure::TooLarge)), usage);
    }
    if !media::url_allowed(cfg, &att.url) {
        log::error(host_not_allowed_log(url_host(&att.url).unwrap_or("?")));
        return (Err(Failure::Work(WorkFailure::CdnHostNotAllowed)), usage);
    }
    let shadow = job.is_shadow();
    let now = now_ms();
    let route = WAI_STATE.with(|s| {
        transcription_route(
            cfg.wai_enabled,
            &s.borrow(),
            att.size,
            cfg.whisper_max_bytes,
            now,
        )
    });
    // Before the container is read, only the smallest cost it could give is known: when even that
    // does not fit the cap (or in shadow mode), an OpenAI-bound file is not fetched at all.
    let openai_possible = openai_available(run, ctx, att.min_cost_seconds(), shadow);
    // W6: the typing check starts first and is joined with the first network step, before any AI.
    let typing_wanted = job.origin == Origin::Auto && !shadow;
    let typing = async {
        if typing_wanted {
            Some(run.discord.typing(&job.channel_id).await)
        } else {
            None
        }
    };
    let first = async {
        if att.octet_only || (route == TranscriptionRoute::OpenAi && openai_possible) {
            FirstStep::Head(media::range(&att.url, 0, head_len(att), &run.budget).await)
        } else if route == TranscriptionRoute::OpenAi {
            FirstStep::Nothing
        } else {
            FirstStep::Audio(fetch_audio(run, att).await)
        }
    };
    let (typing_result, first) = join(typing, first).await;
    if let Some(result) = typing_result {
        let typing = match &result {
            Ok(r) => TypingResult::Status {
                status: r.status,
                code: r.error_code(),
            },
            Err(_) => TypingResult::Failed,
        };
        match classify_typing(typing) {
            TypingAction::TokenRejected => {
                cancel_first(&first);
                return (Err(Failure::TokenRejected), usage);
            }
            TypingAction::Forbidden { status, code } => {
                cancel_first(&first);
                return (Err(Failure::Forbidden { status, code }), usage);
            }
            TypingAction::Proceed { .. } => {}
        }
    }
    let remaining_ms = u64::try_from(deadline.saturating_sub(now_ms())).unwrap_or(0);
    let work = time::with_timeout(
        remaining_ms,
        transcribe_rest(run, ctx, job, att, route, first, deadline, &mut usage),
    );
    let result = if typing_wanted {
        let refresher = typing_refresher(run, &job.channel_id);
        pin_mut!(work);
        pin_mut!(refresher);
        match select(work, refresher).await {
            Either::Left((out, _)) => out,
            Either::Right(((), _)) => None,
        }
    } else {
        work.await
    };
    match result {
        Some(r) => (r, usage),
        None => (Err(Failure::Work(WorkFailure::Deadline)), usage),
    }
}

/// W9 refusal: OpenAI cannot be used (shadow mode, or the audio-minutes cap); the outcome follows the
/// Workers AI miss (F2 table). The cap warning is logged at most once per hour.
fn openai_unavailable(shadow: bool, miss: WaiMiss) -> Failure {
    if !shadow && gate_allows("openai-cap") {
        log::warn(openai_cap_log());
    }
    Failure::Work(WorkFailure::OpenAiUnavailable(miss))
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_rest(
    run: &Run<'_>,
    ctx: &Ctx,
    job: &Job,
    att: &AttachmentJob,
    route: TranscriptionRoute,
    first: FirstStep,
    deadline: i64,
    usage: &mut Usage,
) -> Result<Transcribed, Failure> {
    let cfg = run.cfg;
    let filename = att.filename.as_str();
    // W7: the signature sniff on the head window, then the audio for Workers AI (an OpenAI upload
    // fetches its body itself, after the cost check).
    let mut head: Option<Vec<u8>> = None;
    let audio = match first {
        FirstStep::Head(Err(f)) | FirstStep::Audio(Err(f)) => return Err(Failure::Work(f)),
        FirstStep::Head(Ok(bytes)) => {
            if att.octet_only && !sniff_audio(bytes.as_deref().unwrap_or_default()) {
                log::info(not_audio_log(filename));
                return Err(Failure::Work(WorkFailure::NotAudio));
            }
            head = bytes;
            if route == TranscriptionRoute::WorkersAi {
                Some(fetch_audio(run, att).await.map_err(Failure::Work)?)
            } else {
                None
            }
        }
        FirstStep::Audio(Ok(a)) => Some(a),
        FirstStep::Nothing => None,
    };
    let est_seconds = att.est_seconds();
    let spend_key = job.spend_key();
    let mime = mime_for(&att.filename, att.content_type.as_deref());
    let locale = cfg.default_voice_locale.as_deref();
    let mut miss = WaiMiss::Other;
    let mut buffer: Option<js_sys::ArrayBuffer> = None;
    // The audio duration Whisper measured, when it ran: a better OpenAI cost than any estimate.
    let mut measured_seconds: Option<f64> = None;

    // W8: Workers AI first.
    if route == TranscriptionRoute::WorkersAi {
        let started = now_ms();
        let mut keep_alive: Option<Resp> = None;
        let input = match audio {
            Some(Audio::Buffer(b)) => {
                let encoded = media::base64_of(&b.data);
                buffer = Some(b.data);
                WhisperAudio::Base64(encoded)
            }
            Some(Audio::Open(resp)) => {
                let Some(body) = resp.body() else {
                    return Err(Failure::Work(WorkFailure::CdnNetwork));
                };
                keep_alive = Some(resp);
                WhisperAudio::Stream {
                    body,
                    content_type: mime.clone(),
                }
            }
            None => return Err(Failure::Work(WorkFailure::Unclassified)),
        };
        let result = wai::whisper(
            run.env,
            &cfg.wai_transcription_model,
            input,
            locale,
            whisper_timeout_ms(att.est_minutes()),
        )
        .await;
        drop(keep_alive);
        let ms = now_ms() - started;
        match result {
            Ok(out) => {
                measured_seconds = out
                    .transcription_info
                    .as_ref()
                    .and_then(|i| i.duration)
                    .filter(|d| d.is_finite() && *d > 0.0);
                let duration = measured_seconds.unwrap_or(est_seconds);
                let neurons = whisper_neurons(duration);
                usage.wai_neurons_est += neurons;
                charge(&spend_key, 0.0, neurons);
                match interpret_wai(&out) {
                    WaiResult::Text(text) => {
                        log::info(transcribed_log(filename, "workers-ai", ms, duration));
                        return Ok(Transcribed {
                            text,
                            provider: "workers-ai",
                            ms,
                            audio_secs: duration,
                        });
                    }
                    WaiResult::Empty { duration } => {
                        log::warn(wai_fallback_log(
                            filename,
                            &format!("empty result, {:.1}s audio", duration.unwrap_or(0.0)),
                        ));
                        miss = WaiMiss::Empty;
                    }
                }
            }
            Err(e) => {
                let class = classify_wai_error(&e);
                if WAI_STATE.with(|s| s.borrow_mut().record(class, true, now_ms())) {
                    log::warn(QUOTA_LOG);
                }
                log::warn(wai_fallback_log(filename, class.name()));
                miss = class.miss();
            }
        }
    }

    // W9: OpenAI, unless unavailable: shadow mode, or the daily audio-minutes cap. The cost is the
    // duration Whisper measured; else the duration the file's container states (§5.8: the head and
    // at most two more Range windows, or the base64-mode buffer), which honest low-bitrate files
    // cannot hide. The cap is checked with it right before the upload, with the spend other runs of
    // this isolate added meanwhile.
    let shadow = job.is_shadow();
    let (cost, timeout_seconds) = match measured_seconds {
        Some(m) => (m, est_seconds.max(m)),
        None => {
            if !openai_available(run, ctx, att.min_cost_seconds(), shadow) {
                return Err(openai_unavailable(shadow, miss));
            }
            let source = match &buffer {
                Some(data) => ProbeSource::Buffer(data),
                None => ProbeSource::Cdn(&att.url),
            };
            let size = buffer
                .as_ref()
                .map_or(att.size, |data| u64::from(data.byte_length()));
            let measured = media::measure(source, size, head, &run.budget)
                .await
                .map_err(Failure::Work)?;
            let cost = att.cost_seconds(measured.as_ref());
            log::debug(duration_log(filename, measured.as_ref(), cost));
            (cost, att.timeout_seconds(measured.as_ref()))
        }
    };
    if !openai_available(run, ctx, cost, shadow) {
        return Err(openai_unavailable(shadow, miss));
    }
    let Some(key) = env::secret(run.env, "OPENAI_API_KEY") else {
        log::error("\u{1F6D1} OPENAI_API_KEY is not set; OpenAI fallback unavailable");
        return Err(Failure::Work(WorkFailure::OpenAiUnavailable(miss)));
    };
    let client = OpenAi::new(&cfg.openai_api_base, key, run.budget.clone());
    let input = TranscribeInput {
        url: &att.url,
        filename,
        mime: &mime,
        model: &cfg.transcription_model,
        locale,
        att_size: att.size,
        max_audio_bytes: cfg.max_audio_bytes,
        mode: cfg.openai_upload_mode,
        timeout_ms: openai_transcription_timeout_ms(timeout_seconds / 60.0),
    };
    // Reserved before the upload, so concurrent runs of this isolate see it, and kept in this
    // attachment's usage if the work phase ends while OpenAI may still bill the request.
    let reservation = charge(&spend_key, cost, 0.0);
    usage.openai_audio_seconds += cost;
    let started = now_ms();
    let outcome = client.transcribe(&input, buffer.as_ref(), deadline).await;
    let ms = now_ms() - started;
    if let Ok(reply) = &outcome.result {
        if gate_allows(&usage_log_key(reply.usage.as_deref())) {
            log::info(usage_log(reply.usage.as_deref()));
        }
    }
    // Billed: the duration OpenAI reports (else the estimate) for an answer, plus the estimate for
    // each attempt that ended without an HTTP status (OpenAI may have processed it).
    let answered = outcome
        .result
        .as_ref()
        .ok()
        .map(|r| r.billed_seconds.unwrap_or(cost));
    let charged = answered.unwrap_or(0.0) + cost * f64::from(outcome.unsettled_attempts);
    usage.openai_audio_seconds += charged - cost;
    settle_charge(reservation, charged, 0.0);
    let audio_secs = answered.unwrap_or(cost);
    match outcome.result {
        Ok(reply) => match reply.text {
            TranscriptionText::Text(text) => {
                log::info(transcribed_log(filename, "openai", ms, audio_secs));
                Ok(Transcribed {
                    text,
                    provider: "openai",
                    ms,
                    audio_secs,
                })
            }
            TranscriptionText::Empty => Err(Failure::Work(WorkFailure::OpenAiEmpty)),
        },
        Err(f) => Err(Failure::Work(f)),
    }
}

/// W11: Gemma first while below the day's neuron cutoff, then gpt-6-luna (not in shadow mode).
async fn summarize(run: &Run<'_>, ctx: &Ctx, job: &Job, transcript: &str) -> (SummaryState, Usage) {
    let cfg = run.cfg;
    let mut usage = Usage::default();
    if !summary_requested(transcript) {
        return (SummaryState::NotRequested, usage);
    }
    let now = now_ms();
    let neurons_today = spend_seen(ctx).neurons;
    let plan = WAI_STATE.with(|s| {
        summary_plan(
            cfg.wai_enabled,
            &s.borrow(),
            neurons_today,
            cfg.wai_summary_neuron_cutoff,
            job.is_shadow(),
            now,
        )
    });
    let mut reason = "no summary provider available".to_owned();
    if plan.gemma {
        match wai::gemma(
            run.env,
            &cfg.wai_summary_model,
            transcript,
            GEMMA_TIMEOUT_MS,
        )
        .await
        {
            Ok(resp) => {
                let spend = gemma_spend(Some(&resp), transcript.chars().count());
                usage.wai_neurons_est += spend;
                charge(&job.spend_key(), 0.0, spend);
                if let Some(summary) = gemma_text(&resp).as_deref().and_then(sanitize_summary) {
                    return (SummaryState::Ok(summary), usage);
                }
                log::error(summary_failed_log("workers-ai", "empty response"));
                reason = "Workers AI summary was empty".to_owned();
            }
            Err(e) => {
                let class = classify_wai_error(&e);
                if WAI_STATE.with(|s| s.borrow_mut().record(class, false, now_ms())) {
                    log::warn(QUOTA_LOG);
                }
                log::error(summary_failed_log("workers-ai", class.name()));
                reason = format!("Workers AI {}", class.name());
            }
        }
    }
    if plan.luna {
        match env::secret(run.env, "OPENAI_API_KEY") {
            None => reason = "OPENAI_API_KEY is not set".to_owned(),
            Some(key) => {
                let client = OpenAi::new(&cfg.openai_api_base, key, run.budget.clone());
                match client.summarize(&cfg.summary_model, transcript).await {
                    Ok(text) => {
                        usage.openai_summaries = usage.openai_summaries.saturating_add(1);
                        if let Some(summary) = sanitize_summary(&text) {
                            return (SummaryState::Ok(summary), usage);
                        }
                        reason = "Summary response did not contain any text.".to_owned();
                    }
                    Err(e) => {
                        log::error(summary_failed_log("openai", &e));
                        reason = format!("Summary request failed ({e}).");
                    }
                }
            }
        }
    }
    log::warn(summary_error_log(&job.message_id, &reason));
    (SummaryState::Failed, usage)
}

fn failure_reason(f: WorkFailure, text: UserText, filename: &str, max: u64) -> String {
    match text {
        UserText::S5(_) => {
            // The S5 reason text (S9 / S10 / S11), as Python logged it.
            let rendered = text.render(filename, max);
            rendered
                .split_once("`: ")
                .map_or(rendered.clone(), |(_, reason)| reason.to_owned())
        }
        UserText::S6 => format!("{f:?}"),
    }
}

async fn work_voice(env: &Env, cfg: &Config, msg: &RawMessage, ctx: Ctx, job: Job) {
    let run = Run::new(env, cfg, job.is_shadow());
    let mut job = job;
    let attempts = msg.attempts();
    let Some(att) = job.current().cloned() else {
        log::error(format!(
            "\u{1F9E9} Job for message {} has no attachment {}",
            job.message_id, job.index
        ));
        msg.ack();
        return;
    };
    // W2: crash policy (no download and no AI after two crashes).
    if crash_action(MessageType::Work, attempts) == CrashAction::TerminalCrash {
        if let Gate::Stop = progress(&run, &mut job, Phase::Work).await {
            msg.ack();
            return;
        }
        log::error(crashed_log(&job.message_id, attempts));
        fail_attachment(&run, msg, job, &att, UserText::S6, Usage::default()).await;
        return;
    }
    // W3: lease check.
    if let Gate::Stop = progress(&run, &mut job, Phase::Work).await {
        msg.ack();
        return;
    }
    let deadline = now_ms() + WORK_PHASE_MS;
    let (result, mut usage) = transcribe(&run, &ctx, &job, &att, deadline).await;
    let transcribed = match result {
        Ok(t) => t,
        Err(Failure::TokenRejected) => {
            log::error(TOKEN_REJECTED_LOG);
            complete_attachment(&run, msg, &job, OUTCOME_FAILED, None, usage, true, None).await;
            return;
        }
        Err(Failure::Forbidden { status, code }) => {
            if gate_allows(&format!("forbidden:{}", job.channel_id)) {
                log::warn(forbidden_channel_log(&job.channel_id, status, code));
            }
            let channel = Some(job.channel_id.clone());
            complete_attachment(&run, msg, &job, OUTCOME_FAILED, None, usage, true, channel).await;
            return;
        }
        Err(Failure::Work(f)) => {
            let (class, text) = classify_failure(f);
            let reason = failure_reason(f, text, &att.filename, cfg.max_audio_bytes);
            match girls_core::outcome::retry_plan(class, job.try_n) {
                RetryPlan::Retry { next_try, delay_s } => {
                    log::warn(retry_log(&job.message_id, next_try, delay_s, &reason));
                    send_retry(&run, msg, &ctx, &job, &usage, next_try, delay_s).await;
                }
                RetryPlan::Final => {
                    if class == FailureClass::Transient && job.try_n >= MAX_TRIES {
                        log::error(gave_up_log(&job.message_id, job.try_n));
                    }
                    match text {
                        UserText::S5(_) => {
                            log::warn(transcription_error_log(&att.filename, &reason))
                        }
                        UserText::S6 => log::error(unexpected_error_log(&att.filename, &reason)),
                    }
                    fail_attachment(&run, msg, job, &att, text, usage).await;
                }
            }
            return;
        }
    };

    // W11: summary (not covered by typing, parity §6.6); W12: rendering.
    let (summary, summary_usage) = summarize(&run, &ctx, &job, &transcribed.text).await;
    usage.add(&summary_usage);
    let chunks = render_chunks(&transcribed.text, &summary, att.spoiler());
    if job.is_shadow() {
        log::info(shadow_job_log(
            &job.message_id,
            transcribed.provider,
            transcribed.ms,
            transcribed.audio_secs,
            transcribed.text.chars().count(),
            &summary,
        ));
    }
    if now_ms() > deadline {
        let (class, text) = classify_failure(WorkFailure::Deadline);
        match girls_core::outcome::retry_plan(class, job.try_n) {
            RetryPlan::Retry { next_try, delay_s } => {
                log::warn(retry_log(
                    &job.message_id,
                    next_try,
                    delay_s,
                    "work phase deadline",
                ));
                send_retry(&run, msg, &ctx, &job, &usage, next_try, delay_s).await;
            }
            RetryPlan::Final => {
                log::error(gave_up_log(&job.message_id, job.try_n));
                fail_attachment(&run, msg, job, &att, text, usage).await;
            }
        }
        return;
    }

    // Post phase (P1–P4).
    if let Gate::Stop = progress(&run, &mut job, Phase::Post).await {
        msg.ack();
        return;
    }
    if !job.is_shadow() {
        log::info(posting_log(&job.message_id, &att.filename));
    }
    let post_deadline = now_ms() + POST_PHASE_MS;
    let delivery = job_delivery(&job);
    let (end, delivery) = deliver(
        &run,
        &mut job,
        PostContent::Transcript,
        delivery,
        chunks,
        0,
        post_deadline,
    )
    .await;
    settle(
        &run,
        msg,
        job,
        &att.filename,
        end,
        delivery,
        PostContent::Transcript,
        usage,
        1,
        false,
    )
    .await;
}

/// A post-only continuation: the remaining chunks with the same text and nonces (P1–P4 only).
async fn post_only(env: &Env, cfg: &Config, msg: &RawMessage, job: Job, post: PostCont) {
    let run = Run::new(env, cfg, job.is_shadow());
    let mut job = job;
    let delivered_before = post.next > 0;
    let attempts = msg.attempts();
    if crash_action(MessageType::Post, attempts) == CrashAction::StopPosting {
        log::error(format!(
            "\u{1FAA6} Posting for message {} crashed {attempts} times; stopped",
            job.message_id
        ));
        let outcome = outcome_bit(post.delivery, post.content, delivered_before);
        complete_attachment(&run, msg, &job, outcome, None, post.usage, false, None).await;
        return;
    }
    if let Gate::Stop = progress(&run, &mut job, Phase::Post).await {
        msg.ack();
        return;
    }
    let deadline = now_ms() + POST_PHASE_MS;
    let (end, delivery) = deliver(
        &run,
        &mut job,
        post.content,
        post.delivery,
        post.chunks,
        post.next,
        deadline,
    )
    .await;
    settle(
        &run,
        msg,
        job,
        &post.filename,
        end,
        delivery,
        post.content,
        post.usage,
        post.post_try,
        delivered_before,
    )
    .await;
}

/// F3: the S4 reply to `!health` / `!ping` (no typing, no `/progress`, no `/complete`).
async fn work_health(env: &Env, cfg: &Config, msg: &RawMessage, ctx: Ctx, job: Job) {
    let attempts = msg.attempts();
    if crash_action(MessageType::Health, attempts) == CrashAction::AckWithoutReply {
        log::error(format!(
            "\u{1FAA6} Health reply for message {} crashed {attempts} times; dropped",
            job.message_id
        ));
        msg.ack();
        return;
    }
    let run = Run::new(env, cfg, job.is_shadow());
    let mut job = job;
    let deadline = now_ms() + POST_PHASE_MS;
    let pr = PostRun::new(
        &job.message_id,
        0,
        NonceKind::Health,
        vec![S4_HEALTH_REPLY.to_owned()],
        0,
    );
    match post_chunks(&run, &mut job, Sink::Channel, pr, deadline).await {
        PostEnd::Done { .. } => {
            log::info(girls_core::outcome::health_reply_log(&job.message_id));
            msg.ack();
        }
        PostEnd::Deferred { .. } => {
            match girls_core::outcome::retry_plan(FailureClass::Transient, job.try_n) {
                RetryPlan::Retry { next_try, delay_s } => {
                    log::warn(retry_log(
                        &job.message_id,
                        next_try,
                        delay_s,
                        "health reply deferred",
                    ));
                    send_retry(&run, msg, &ctx, &job, &Usage::default(), next_try, delay_s).await;
                }
                RetryPlan::Final => {
                    log::error(gave_up_log(&job.message_id, job.try_n));
                    msg.ack();
                }
            }
        }
        PostEnd::Terminal { status, code, .. } => {
            log::error(reply_failed_log(&job.message_id, status, code));
            msg.ack();
        }
        PostEnd::TokenRejected { .. } => {
            log::error(TOKEN_REJECTED_LOG);
            msg.ack();
        }
        PostEnd::SwitchToPrivate | PostEnd::WebhookGone { .. } => msg.ack(),
    }
}
