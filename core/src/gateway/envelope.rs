//! Gateway frame envelopes (design §3.2 stage A): reading `op`, `s`, `t` from the first bytes of a
//! frame, a string-aware scanner for whole frames, and frame decoding.

use serde::Deserialize;

/// Number of UTF-16 units of a frame the DO copies into wasm for stage A.
pub const HEAD_UNITS: u32 = 96;

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while let Some(c) = b.get(i) {
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// `i` is at an opening quote; returns the index after the closing quote (escapes skipped).
fn skip_string(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    loop {
        let rest = b.get(j..)?;
        let k = memchr::memchr2(b'"', b'\\', rest)?;
        let at = j + k;
        match b.get(at) {
            Some(b'"') => return Some(at + 1),
            Some(b'\\') => j = at + 2,
            _ => return None,
        }
    }
}

/// `i` is at `{` or `[`; returns the index after the matching close.
fn skip_container(b: &[u8], i: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while let Some(&c) = b.get(j) {
        match c {
            b'"' => {
                j = skip_string(b, j)?;
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

/// Skips one JSON value starting at `i` (after whitespace); `None` when truncated or malformed.
fn skip_value(b: &[u8], i: usize) -> Option<usize> {
    let i = skip_ws(b, i);
    match b.get(i)? {
        b'"' => skip_string(b, i),
        b'{' | b'[' => skip_container(b, i),
        _ => {
            let mut j = i;
            while let Some(c) = b.get(j) {
                if matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                    break;
                }
                j += 1;
            }
            // A scalar that runs to the end of the buffer may be truncated.
            (j > i && j < b.len()).then_some(j)
        }
    }
}

/// One top-level member: key bytes (raw, escapes not decoded) and the value's byte range.
struct Member {
    key: std::ops::Range<usize>,
    value: std::ops::Range<usize>,
}

/// Iterates the members of the object starting at `i` (which must be `{`). Stops at the end of the
/// object, at the first malformed or truncated member (`truncated` is then set), or when `f` returns
/// false.
fn for_each_member(b: &[u8], i: usize, mut f: impl FnMut(&Member) -> bool) -> Result<(), ()> {
    let mut i = skip_ws(b, i);
    if b.get(i) != Some(&b'{') {
        return Err(());
    }
    i = skip_ws(b, i + 1);
    if b.get(i) == Some(&b'}') {
        return Ok(());
    }
    loop {
        i = skip_ws(b, i);
        if b.get(i) != Some(&b'"') {
            return Err(());
        }
        let key_end = skip_string(b, i).ok_or(())?;
        let key = (i + 1)..(key_end - 1);
        let mut j = skip_ws(b, key_end);
        if b.get(j) != Some(&b':') {
            return Err(());
        }
        j = skip_ws(b, j + 1);
        let value_end = skip_value(b, j).ok_or(())?;
        let member = Member {
            key,
            value: j..value_end,
        };
        if !f(&member) {
            return Ok(());
        }
        i = skip_ws(b, value_end);
        match b.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => return Ok(()),
            _ => return Err(()),
        }
    }
}

fn parse_u64_value(raw: &[u8]) -> Option<Option<u64>> {
    if raw == b"null" {
        return Some(None);
    }
    std::str::from_utf8(raw).ok()?.parse::<u64>().ok().map(Some)
}

fn parse_str_value(text: &str, range: std::ops::Range<usize>) -> Option<Option<&str>> {
    let raw = text.get(range.clone())?;
    if raw == "null" {
        return Some(None);
    }
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    Some(Some(inner))
}

/// Stage A result of the frame head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadRoute {
    /// `op`, `s` and `t` were read from the head (absent keys read as null).
    Known {
        op: u64,
        s: Option<u64>,
        t: Option<String>,
    },
    /// The head did not hold all three keys before `d` (or was malformed): copy the whole frame.
    NeedFull,
}

/// Reads `op`, `s` and `t` among the top-level keys of a frame head (truncated JSON).
pub fn route_head(head: &str) -> HeadRoute {
    let b = head.as_bytes();
    let mut op: Option<u64> = None;
    let mut s: Option<Option<u64>> = None;
    let mut t: Option<Option<String>> = None;
    let mut need_full = false;
    let result = for_each_member(b, 0, |m| {
        let key = b.get(m.key.clone()).unwrap_or_default();
        let value = b.get(m.value.clone()).unwrap_or_default();
        match key {
            b"op" => match parse_u64_value(value) {
                Some(Some(v)) => op = Some(v),
                _ => {
                    need_full = true;
                    return false;
                }
            },
            b"s" => match parse_u64_value(value) {
                Some(v) => s = Some(v),
                None => {
                    need_full = true;
                    return false;
                }
            },
            b"t" => match parse_str_value(head, m.value.clone()) {
                Some(v) => t = Some(v.map(str::to_owned)),
                None => {
                    need_full = true;
                    return false;
                }
            },
            b"d" => {
                if op.is_none() || s.is_none() || t.is_none() {
                    need_full = true;
                }
                return false;
            }
            _ => {}
        }
        !(op.is_some() && s.is_some() && t.is_some())
    });
    let complete = op.is_some() && s.is_some() && t.is_some();
    match (result, op) {
        (_, Some(op)) if complete && !need_full => HeadRoute::Known {
            op,
            s: s.flatten(),
            t: t.flatten(),
        },
        // The whole object fit in the head: missing keys read as null.
        (Ok(()), Some(op)) if !need_full => HeadRoute::Known {
            op,
            s: s.flatten(),
            t: t.flatten(),
        },
        _ => HeadRoute::NeedFull,
    }
}

/// What the DO does with a frame after stage A.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageA {
    /// Copy the whole frame and decode it (`op ≠ 0`, `MESSAGE_CREATE`, `READY`, `RESUMED`, or an
    /// unreadable head).
    CopyFull,
    /// Another dispatch: update `seq` from `s` and stop (never copied). `interaction` flags
    /// `INTERACTION_CREATE` (logged hourly in live mode: the endpoint URL is not set).
    SeqOnly { s: Option<u64>, interaction: bool },
}

/// Stage A decision from the frame head.
pub fn stage_a(head: &str) -> StageA {
    match route_head(head) {
        HeadRoute::Known { op: 0, s, t } => match t.as_deref() {
            Some("MESSAGE_CREATE" | "READY" | "RESUMED") => StageA::CopyFull,
            Some("INTERACTION_CREATE") => StageA::SeqOnly {
                s,
                interaction: true,
            },
            _ => StageA::SeqOnly {
                s,
                interaction: false,
            },
        },
        HeadRoute::Known { .. } | HeadRoute::NeedFull => StageA::CopyFull,
    }
}

/// Top-level `op`, `s`, `t` and the raw `d` of a whole frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawFrame<'a> {
    pub op: Option<u64>,
    pub s: Option<u64>,
    pub t: Option<&'a str>,
    /// Raw JSON of `d` (`None` when absent).
    pub d: Option<&'a str>,
}

/// Why a frame could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    Malformed,
    MissingOp,
    BadHello,
}

/// String-aware scan of a whole frame (≈ 1–2 µs/KB): finds `op`, `s`, `t` and `d` at the top level
/// whatever their order; braces and quotes inside strings are skipped.
pub fn scan_envelope(text: &str) -> Result<RawFrame<'_>, FrameError> {
    let b = text.as_bytes();
    let mut frame = RawFrame {
        op: None,
        s: None,
        t: None,
        d: None,
    };
    let mut bad = false;
    for_each_member(b, 0, |m| {
        let key = b.get(m.key.clone()).unwrap_or_default();
        let value = b.get(m.value.clone()).unwrap_or_default();
        match key {
            b"op" => match parse_u64_value(value) {
                Some(v) => frame.op = v,
                None => bad = true,
            },
            b"s" => match parse_u64_value(value) {
                Some(v) => frame.s = v,
                None => bad = true,
            },
            b"t" => match parse_str_value(text, m.value.clone()) {
                Some(v) => frame.t = v,
                None => bad = true,
            },
            b"d" => frame.d = text.get(m.value.clone()),
            _ => {}
        }
        !bad
    })
    .map_err(|()| FrameError::Malformed)?;
    if bad {
        return Err(FrameError::Malformed);
    }
    Ok(frame)
}

/// A decoded frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// op 0.
    Dispatch {
        t: &'a str,
        s: Option<u64>,
        d: &'a str,
    },
    /// op 1: heartbeat immediately.
    HeartbeatRequest,
    /// op 7.
    Reconnect,
    /// op 9.
    InvalidSession { resumable: bool },
    /// op 10.
    Hello { heartbeat_interval_ms: u64 },
    /// op 11.
    HeartbeatAck,
    /// Any other opcode.
    Other { op: u64 },
}

#[derive(Deserialize)]
struct HelloData {
    heartbeat_interval: u64,
}

/// Decodes a whole frame.
pub fn decode_frame(text: &str) -> Result<Frame<'_>, FrameError> {
    let raw = scan_envelope(text)?;
    let op = raw.op.ok_or(FrameError::MissingOp)?;
    Ok(match op {
        0 => Frame::Dispatch {
            t: raw.t.unwrap_or(""),
            s: raw.s,
            d: raw.d.unwrap_or("null"),
        },
        1 => Frame::HeartbeatRequest,
        7 => Frame::Reconnect,
        9 => Frame::InvalidSession {
            resumable: raw.d.map(str::trim) == Some("true"),
        },
        10 => {
            let d = raw.d.ok_or(FrameError::BadHello)?;
            let hello: HelloData = serde_json::from_str(d).map_err(|_| FrameError::BadHello)?;
            if hello.heartbeat_interval == 0 {
                return Err(FrameError::BadHello);
            }
            Frame::Hello {
                heartbeat_interval_ms: hello.heartbeat_interval,
            }
        }
        11 => Frame::HeartbeatAck,
        op => Frame::Other { op },
    })
}

/// Raw string value of a top-level `key` of a JSON object (escapes not decoded): the fallback
/// scanner that finds a message ID when the typed parse fails.
pub fn top_level_string<'a>(object: &'a str, key: &str) -> Option<&'a str> {
    let b = object.as_bytes();
    let mut found: Option<&'a str> = None;
    let _ = for_each_member(b, 0, |m| {
        if b.get(m.key.clone()) == Some(key.as_bytes()) {
            found = parse_str_value(object, m.value.clone()).flatten();
            return false;
        }
        true
    });
    found
}
