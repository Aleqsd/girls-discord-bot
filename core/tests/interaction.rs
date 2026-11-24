//! HTTP interactions (§9.6 row `interaction`).

use girls_core::claims::{ClaimResponse, ClaimResult};
use girls_core::interaction::*;
use girls_core::jobs::{Mode, Origin};
use girls_core::strings::COMMANDS_JSON;

const MAX: u64 = 26_214_400;
const NOW: i64 = 1_764_000_000_000;

fn plan(body: &str) -> TranscrirePlan {
    let i = parse_interaction(body).unwrap();
    assert_eq!(i.route(), InteractionKind::Transcrire);
    transcrire_plan(&i, MAX, NOW)
}

fn job_of(p: TranscrirePlan) -> girls_core::jobs::Job {
    match p {
        TranscrirePlan::Claim { job } => *job,
        other => panic!("{other:?}"),
    }
}

#[test]
fn routing() {
    let ping = parse_interaction(include_str!("fixtures/interaction_ping.json")).unwrap();
    assert_eq!(ping.route(), InteractionKind::Ping);
    assert_eq!(PONG, r#"{"type":1}"#);
    let hc = parse_interaction(include_str!("fixtures/interaction_healthcheck.json")).unwrap();
    assert_eq!(hc.route(), InteractionKind::Healthcheck);
    let unknown =
        parse_interaction(include_str!("fixtures/interaction_unknown_command.json")).unwrap();
    assert_eq!(unknown.route(), InteractionKind::Unknown);
    let component = parse_interaction(include_str!("fixtures/interaction_component.json")).unwrap();
    assert_eq!(component.route(), InteractionKind::Unknown);
    assert_eq!(
        unknown_command_response(),
        r#"{"type":4,"data":{"content":"Commande inconnue.","flags":64,"allowed_mentions":{"parse":[]}}}"#
    );
    assert!(parse_interaction("not json").is_err());
}

#[test]
fn healthcheck_answers() {
    // Healthy: S2 exactly as Python sent it (no allowed_mentions).
    assert_eq!(
        healthcheck_response(Some(true)),
        "{\"type\":4,\"data\":{\"content\":\"Tout roule. Je suis en ligne, cynique, et prête à juger tes vocaux. \u{1FAE1}\",\"flags\":64}}"
    );
    let n7 = r#"{"type":4,"data":{"content":"Je réponds, mais la transcription automatique est en pause. Utilise la commande Transcrire sur le message.","flags":64,"allowed_mentions":{"parse":[]}}}"#;
    // Unhealthy, error, or the 1 s timeout: N7.
    assert_eq!(healthcheck_response(Some(false)), n7);
    assert_eq!(healthcheck_response(None), n7);
}

#[test]
fn transcrire_voice() {
    let job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_voice.json"
    )));
    assert_eq!(job.origin, Origin::Menu);
    assert_eq!(job.mode, Mode::Live);
    assert_eq!(job.lease, "1310000000000000220");
    assert_eq!(job.message_id, "1310000000000000010");
    assert_eq!(job.channel_id, "1300000000000000002");
    assert_eq!(job.guild_id.as_deref(), Some("1100000000000000001"));
    assert_eq!(job.attachments.len(), 1);
    assert!(job.attachments[0].is_voice);
    let i = job.interaction.as_ref().unwrap();
    assert_eq!(i.id, "1310000000000000220");
    assert_eq!(i.application_id, "1200000000000000001");
    assert!(!i.token.is_empty());
    assert_eq!(i.received_at, NOW);
    assert!(i.public);
    assert!(!job.original_used && !job.unclaimed);
    assert_eq!(
        transcrire_log(&i.id, &job.message_id),
        "\u{1F4EC} Transcrire requested (interaction 1310000000000000220) for message 1310000000000000010"
    );
}

#[test]
fn transcrire_text_is_n1() {
    assert_eq!(
        plan(include_str!("fixtures/interaction_transcrire_text.json")),
        TranscrirePlan::NoAudio
    );
    assert_eq!(
        no_audio_response(),
        r#"{"type":4,"data":{"content":"Aucun message vocal ni fichier audio dans ce message.","flags":64,"allowed_mentions":{"parse":[]}}}"#
    );
}

#[test]
fn transcrire_forward_uses_the_snapshot() {
    let job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_forward.json"
    )));
    // Claimed under the forward's own ID, replies in the forward's channel.
    assert_eq!(job.message_id, "1310000000000000050");
    assert_eq!(job.channel_id, "1300000000000000003");
    assert_eq!(job.attachments.len(), 1);
    assert_eq!(job.attachments[0].filename, "voice-message.ogg");
}

#[test]
fn transcrire_all_oversized_answers_inline() {
    let p = plan(include_str!(
        "fixtures/interaction_transcrire_oversized.json"
    ));
    let TranscrirePlan::AllOversized { content } = p else {
        panic!("{p:?}")
    };
    assert_eq!(
        content,
        "\u{26A0}\u{FE0F} I couldn't transcribe `concert.mp3`: Attachment concert.mp3 is larger than the configured limit of 25.0 MB.\n\
         \u{26A0}\u{FE0F} I couldn't transcribe `podcast.m4a`: Attachment podcast.m4a is larger than the configured limit of 25.0 MB."
    );
    let body = ephemeral_response(&content);
    assert!(body.starts_with(r#"{"type":4,"data":{"content":""#));
    assert!(body.ends_with(r#"","flags":64,"allowed_mentions":{"parse":[]}}}"#));
    // One candidate within the limit (exactly MAX passes): a normal job.
    let job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_mixed_sizes.json"
    )));
    assert_eq!(job.attachments.len(), 2);
}

#[test]
fn claim_answers() {
    let claimed = ClaimResponse {
        result: ClaimResult::Claimed,
        link: None,
    };
    assert_eq!(
        claim_response(&claimed),
        r#"{"type":5,"data":{"flags":64}}"#
    );
    assert_eq!(DEFERRED_EPHEMERAL, r#"{"type":5,"data":{"flags":64}}"#);
    let done = ClaimResponse {
        result: ClaimResult::Done,
        link: Some("https://discord.com/channels/1/2/3".to_owned()),
    };
    assert_eq!(
        claim_response(&done),
        r#"{"type":4,"data":{"content":"Déjà transcrit : https://discord.com/channels/1/2/3","flags":64,"allowed_mentions":{"parse":[]}}}"#
    );
    let busy = ClaimResponse {
        result: ClaimResult::InProgress,
        link: None,
    };
    assert_eq!(
        claim_response(&busy),
        r#"{"type":4,"data":{"content":"Transcription déjà en cours pour ce message.","flags":64,"allowed_mentions":{"parse":[]}}}"#
    );
    let capped = ClaimResponse {
        result: ClaimResult::Capped,
        link: None,
    };
    assert_eq!(
        claim_response(&capped),
        r#"{"type":4,"data":{"content":"Limite quotidienne de transcriptions atteinte. Réessaie demain.","flags":64,"allowed_mentions":{"parse":[]}}}"#
    );
}

#[test]
fn can_post_public_rules() {
    let view_send_history =
        (PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES | PERM_READ_MESSAGE_HISTORY).to_string();
    // Guild text channel.
    assert!(can_post_public(
        Some(&view_send_history),
        Some(0),
        Some(CONTEXT_GUILD)
    ));
    // Thread: SEND_MESSAGES_IN_THREADS is the one that counts.
    assert!(!can_post_public(
        Some(&view_send_history),
        Some(11),
        Some(CONTEXT_GUILD)
    ));
    let thread =
        (PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES_IN_THREADS | PERM_READ_MESSAGE_HISTORY).to_string();
    assert!(can_post_public(
        Some(&thread),
        Some(11),
        Some(CONTEXT_GUILD)
    ));
    assert!(can_post_public(
        Some(&thread),
        Some(12),
        Some(CONTEXT_GUILD)
    ));
    assert!(!can_post_public(
        Some(&thread),
        Some(0),
        Some(CONTEXT_GUILD)
    ));
    // Administrator.
    assert!(can_post_public(
        Some(&PERM_ADMINISTRATOR.to_string()),
        Some(0),
        Some(CONTEXT_GUILD)
    ));
    // Missing READ_MESSAGE_HISTORY (replies need it).
    let no_history = (PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES).to_string();
    assert!(!can_post_public(
        Some(&no_history),
        Some(0),
        Some(CONTEXT_GUILD)
    ));
    // Bot DM.
    assert!(can_post_public(
        Some("442368"),
        Some(1),
        Some(CONTEXT_BOT_DM)
    ));
    // Missing or junk permissions.
    assert!(!can_post_public(None, Some(0), Some(CONTEXT_GUILD)));
    assert!(!can_post_public(Some("junk"), Some(0), Some(CONTEXT_GUILD)));

    // The fixtures.
    let thread_job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_thread.json"
    )));
    assert!(thread_job.interaction.unwrap().public);
    let dm_job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_dm.json"
    )));
    assert!(dm_job.interaction.as_ref().unwrap().public);
    assert_eq!(dm_job.guild_id, None);
    let private_job = job_of(plan(include_str!(
        "fixtures/interaction_transcrire_no_history.json"
    )));
    assert!(!private_job.interaction.unwrap().public);
}

#[test]
fn header_checks() {
    let sig = "a".repeat(128);
    assert!(check_signature_headers(Some(&sig), Some("1764000000")).is_some());
    assert!(check_signature_headers(Some(&"AB".repeat(64)), Some("1")).is_some());
    assert!(check_signature_headers(None, Some("1764000000")).is_none());
    assert!(check_signature_headers(Some(&sig), None).is_none());
    assert!(check_signature_headers(Some(&"a".repeat(127)), Some("1")).is_none());
    assert!(check_signature_headers(Some(&"g".repeat(128)), Some("1")).is_none());
    assert!(check_signature_headers(Some(&sig), Some("")).is_none());
    assert!(check_signature_headers(Some(&sig), Some("12a")).is_none());
    assert!(check_signature_headers(Some(&sig), Some(&"1".repeat(21))).is_none());
    assert!(check_signature_headers(Some(&sig), Some(&"1".repeat(20))).is_some());
    assert!(!content_length_too_large(Some("1048576")));
    assert!(content_length_too_large(Some("1048577")));
    assert!(!content_length_too_large(None));
    assert!(!content_length_too_large(Some("abc")));
}

#[test]
fn command_payload_is_the_design_one() {
    let v: serde_json::Value = serde_json::from_str(COMMANDS_JSON).unwrap();
    assert_eq!(v[0]["name"], "healthcheck");
    assert_eq!(
        v[1],
        serde_json::json!({"name":"Transcrire","type":3,"contexts":[0,1],"integration_types":[0]})
    );
}
