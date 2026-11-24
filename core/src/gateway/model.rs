//! Typed gateway payloads (`MESSAGE_CREATE`, `READY`, `HELLO`), parsed leniently like discord.py's
//! `data.get(...)`: a missing or oddly typed non-essential field takes its default instead of failing
//! the whole message. Strings are borrowed from the frame when they contain no escapes.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{
    self, value::MapAccessDeserializer, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::Deserialize;

use crate::detect::{is_health_command, is_voice, is_voice_message, octet_only, AttachmentMeta};
use crate::jobs::{AttachmentJob, Job, JobKind, Mode, Origin, Usage, MAX_JOB_ATTACHMENTS};

// ---------------------------------------------------------------------------------------------
// Lenient field deserializers (shared with `interaction`)
// ---------------------------------------------------------------------------------------------

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Visitor producing `Option<Cow<str>>`: strings (and numbers, as text) → `Some`; anything else → `None`.
struct OptCowVisitor;

impl<'de> Visitor<'de> for OptCowVisitor {
    type Value = Option<Cow<'de, str>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(Some(Cow::Borrowed(v)))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Some(Cow::Owned(v.to_owned())))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(Some(Cow::Owned(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Some(Cow::Owned(v.to_string())))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Some(Cow::Owned(v.to_string())))
    }

    fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq).map(|()| None)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        drain_map(map).map(|()| None)
    }
}

/// Optional string field.
pub(crate) fn opt_cow<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Cow<'de, str>>, D::Error> {
    d.deserialize_any(OptCowVisitor)
}

/// String field defaulting to `""`.
pub(crate) fn cow_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<Cow<'de, str>, D::Error> {
    Ok(d.deserialize_any(OptCowVisitor)?
        .unwrap_or(Cow::Borrowed("")))
}

/// Number visitor: integers, finite floats and numeric strings.
struct NumVisitor;

impl<'de> Visitor<'de> for NumVisitor {
    type Value = Option<f64>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Some(v as f64))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Some(v as f64))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(v.is_finite().then_some(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(v.trim().parse::<f64>().ok().filter(|x| x.is_finite()))
    }

    fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq).map(|()| None)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        drain_map(map).map(|()| None)
    }
}

/// Optional float field.
pub(crate) fn opt_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    d.deserialize_any(NumVisitor)
}

/// Unsigned integer field defaulting to 0 (negative or fractional values read as 0).
pub(crate) fn lenient_u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(match d.deserialize_any(NumVisitor)? {
        Some(v) if v >= 0.0 && v.fract() == 0.0 && v <= u64::MAX as f64 => v as u64,
        _ => 0,
    })
}

/// Optional small integer field (e.g. a channel type).
pub(crate) fn opt_u8<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    Ok(match d.deserialize_any(NumVisitor)? {
        Some(v) if (0.0..=255.0).contains(&v) && v.fract() == 0.0 => Some(v as u8),
        _ => None,
    })
}

/// Boolean field defaulting to false.
pub(crate) fn lenient_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_bool<E: de::Error>(self, v: bool) -> Result<bool, E> {
            Ok(v)
        }
        fn visit_u64<E: de::Error>(self, _v: u64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_i64<E: de::Error>(self, _v: i64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_f64<E: de::Error>(self, _v: f64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_str<E: de::Error>(self, _v: &str) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_none<E: de::Error>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E: de::Error>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
            d.deserialize_any(self)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<bool, A::Error> {
            drain_seq(seq).map(|()| false)
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<bool, A::Error> {
            drain_map(map).map(|()| false)
        }
    }
    d.deserialize_any(V)
}

/// An object, or `None` for any other JSON type.
struct MaybeObject<T>(Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MaybeObject<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = MaybeObject<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(|t| MaybeObject(Some(t)))
            }
            fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeObject(None))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(self)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                drain_seq(seq).map(|()| MaybeObject(None))
            }
        }
        d.deserialize_any(V(PhantomData))
    }
}

/// Object field defaulting to `T::default()` when absent or not an object.
pub(crate) fn lenient_obj<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(MaybeObject::<T>::deserialize(d)?.0.unwrap_or_default())
}

/// Optional object field (`None` when absent or not an object).
pub(crate) fn opt_obj<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(MaybeObject::<T>::deserialize(d)?.0)
}

/// Array of objects; non-object elements are skipped, a non-array value reads as empty.
pub(crate) fn lenient_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct V<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<MaybeObject<T>>()? {
                if let Some(t) = item.0 {
                    out.push(t);
                }
            }
            Ok(out)
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Vec<T>, A::Error> {
            drain_map(map).map(|()| Vec::new())
        }
        fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_str<E: de::Error>(self, _v: &str) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_none<E: de::Error>(self) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_unit<E: de::Error>(self) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Vec<T>, D::Error> {
            d.deserialize_any(self)
        }
    }
    d.deserialize_any(V(PhantomData))
}

// ---------------------------------------------------------------------------------------------
// Payload models
// ---------------------------------------------------------------------------------------------

/// Message author.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Author<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub username: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub discriminator: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub bot: bool,
}

/// discord.py's `str(user)`: `name`, or `name#discriminator` unless the discriminator is `"0"`.
pub fn author_display(username: &str, discriminator: Option<&str>) -> String {
    match discriminator {
        Some(d) if !d.is_empty() && d != "0" => format!("{username}#{d}"),
        _ => username.to_owned(),
    }
}

impl Author<'_> {
    pub fn display(&self) -> String {
        author_display(&self.username, self.discriminator.as_deref())
    }
}

/// Message attachment.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Attachment<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub filename: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub content_type: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub size: u64,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub url: Cow<'a, str>,
    #[serde(default, deserialize_with = "opt_f64")]
    pub duration_secs: Option<f64>,
    /// Only its presence matters (discord.py `waveform is not None`).
    #[serde(default)]
    pub waveform: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub flags: u64,
}

impl Attachment<'_> {
    /// The fields the detection rules read.
    pub fn meta(&self) -> AttachmentMeta<'_> {
        AttachmentMeta {
            filename: &self.filename,
            content_type: self.content_type.as_deref(),
            has_duration: self.duration_secs.is_some(),
            has_waveform: self.waveform.is_some(),
            flags: self.flags,
        }
    }

    /// The job record of this attachment.
    pub fn to_job(&self) -> AttachmentJob {
        let meta = self.meta();
        AttachmentJob {
            id: self.id.to_string(),
            filename: self.filename.to_string(),
            content_type: self.content_type.as_deref().map(str::to_owned),
            size: self.size,
            url: self.url.to_string(),
            duration_secs: self.duration_secs,
            flags: self.flags,
            is_voice: is_voice_message(&meta),
            octet_only: octet_only(&meta),
        }
    }
}

/// `MESSAGE_CREATE` `d` (the fields the bot uses).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct MessageCreate<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub channel_id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub guild_id: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "lenient_obj")]
    pub author: Author<'a>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub webhook_id: Option<Cow<'a, str>>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub content: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub flags: u64,
    #[serde(borrow, default, deserialize_with = "lenient_vec")]
    pub attachments: Vec<Attachment<'a>>,
}

/// Why a `MESSAGE_CREATE` could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelError {
    Json(String),
    /// `d` parsed but has no message ID.
    MissingId,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModelError::Json(e) => write!(f, "invalid JSON: {e}"),
            ModelError::MissingId => f.write_str("missing message id"),
        }
    }
}

/// Lenient typed parse of a `MESSAGE_CREATE` `d`; only a missing `id` or invalid JSON (or a `d` that
/// is not an object) fail.
pub fn parse_message_create(d: &str) -> Result<MessageCreate<'_>, ModelError> {
    if !d.trim_start().starts_with('{') {
        return Err(ModelError::Json("d is not an object".to_owned()));
    }
    let msg: MessageCreate<'_> =
        serde_json::from_str(d).map_err(|e| ModelError::Json(e.to_string()))?;
    if msg.id.is_empty() {
        return Err(ModelError::MissingId);
    }
    Ok(msg)
}

/// Bot user from `READY`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ReadyUser<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub username: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "opt_cow")]
    pub discriminator: Option<Cow<'a, str>>,
}

/// `READY` `d` (the fields the bot keeps).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Ready<'a> {
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub session_id: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "cow_or_empty")]
    pub resume_gateway_url: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "lenient_obj")]
    pub user: ReadyUser<'a>,
}

/// Parses `READY` `d`.
pub fn parse_ready(d: &str) -> Result<Ready<'_>, ModelError> {
    serde_json::from_str(d).map_err(|e| ModelError::Json(e.to_string()))
}

// ---------------------------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------------------------

/// What the DO does with a parsed message (spec §5 order: self filter, health, detection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageDecision {
    /// The bot's own message.
    IgnoreSelf,
    /// `!health` / `!ping` (attachments are not looked at).
    Health,
    /// Indexes of the voice attachments, in Discord's order (at most 10).
    Voice { indices: Vec<usize> },
    /// No voice attachment: DEBUG `🙈`.
    NoVoice,
}

/// Self filter by user ID, then the health command, then the voice rule. Bots and webhooks are
/// processed (B4).
pub fn decide_message(msg: &MessageCreate<'_>, bot_user_id: Option<&str>) -> MessageDecision {
    if bot_user_id.is_some_and(|id| !id.is_empty() && msg.author.id == id) {
        return MessageDecision::IgnoreSelf;
    }
    if msg.content.as_deref().is_some_and(is_health_command) {
        return MessageDecision::Health;
    }
    let indices: Vec<usize> = msg
        .attachments
        .iter()
        .enumerate()
        .filter(|(_, a)| is_voice(&a.meta()))
        .map(|(i, _)| i)
        .take(MAX_JOB_ATTACHMENTS)
        .collect();
    if indices.is_empty() {
        MessageDecision::NoVoice
    } else {
        MessageDecision::Voice { indices }
    }
}

/// The automatic voice job of a message (`lease = "auto"`, `index` 0, `try` 1).
pub fn auto_voice_job(msg: &MessageCreate<'_>, indices: &[usize], mode: Mode, now_ms: i64) -> Job {
    Job {
        kind: JobKind::Voice,
        origin: Origin::Auto,
        mode,
        lease: "auto".to_owned(),
        unclaimed: false,
        message_id: msg.id.to_string(),
        channel_id: msg.channel_id.to_string(),
        guild_id: msg.guild_id.as_deref().map(str::to_owned),
        author_id: msg.author.id.to_string(),
        attachments: indices
            .iter()
            .filter_map(|&i| msg.attachments.get(i))
            .map(Attachment::to_job)
            .collect(),
        index: 0,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: None,
        created_at: now_ms,
        usage: Usage::default(),
    }
}

/// The health job of a `!health` / `!ping` message.
pub fn health_job(msg: &MessageCreate<'_>, mode: Mode, now_ms: i64) -> Job {
    Job {
        kind: JobKind::Health,
        origin: Origin::Auto,
        mode,
        lease: "auto".to_owned(),
        unclaimed: false,
        message_id: msg.id.to_string(),
        channel_id: msg.channel_id.to_string(),
        guild_id: msg.guild_id.as_deref().map(str::to_owned),
        author_id: msg.author.id.to_string(),
        attachments: Vec::new(),
        index: 0,
        try_n: 1,
        first_reply: None,
        original_used: false,
        interaction: None,
        created_at: now_ms,
        usage: Usage::default(),
    }
}

/// `🛬 Received message {id} from {author} with {n} attachments` (DEBUG).
pub fn received_log(msg: &MessageCreate<'_>) -> String {
    format!(
        "\u{1F6EC} Received message {} from {} with {} attachments",
        msg.id,
        msg.author.display(),
        msg.attachments.len()
    )
}

/// `🙈 Message {id} has no voice attachments; ignoring` (DEBUG).
pub fn no_voice_log(message_id: &str) -> String {
    format!("\u{1F648} Message {message_id} has no voice attachments; ignoring")
}

/// `⏭️ Message {id} already claimed; skipped` (DEBUG).
pub fn already_claimed_log(message_id: &str) -> String {
    format!("\u{23ED}\u{FE0F} Message {message_id} already claimed; skipped")
}

/// `🧩 Unparseable MESSAGE_CREATE {id}` (ERROR).
pub fn unparseable_log(message_id: Option<&str>) -> String {
    format!(
        "\u{1F9E9} Unparseable MESSAGE_CREATE {}",
        message_id.unwrap_or("?")
    )
}

/// `📮 Queued {kind} job for message {id}` (INFO).
pub fn queued_log(kind: JobKind, message_id: &str) -> String {
    let kind = match kind {
        JobKind::Voice => "voice",
        JobKind::Health => "health",
    };
    format!("\u{1F4EE} Queued {kind} job for message {message_id}")
}

/// `🚦 {cap} reached; automatic transcription skipped` (WARN, hourly).
pub fn cap_reached_log(cap: &str) -> String {
    format!("\u{1F6A6} {cap} reached; automatic transcription skipped")
}
