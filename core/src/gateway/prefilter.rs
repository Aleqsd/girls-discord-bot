//! Stage B pre-filter of `MESSAGE_CREATE` (design §3.2): a cheap byte scan that never misses a voice
//! or health message; false positives are resolved by the typed parse.

use memchr::memmem;

/// The key with both quotes: inside a JSON string the quotes would be escaped, so this cannot match
/// string content.
const ATTACHMENTS_KEY: &[u8] = b"\"attachments\"";

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b
        .get(i)
        .is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
    {
        i += 1;
    }
    i
}

/// True when **any** `"attachments"` key (top level, `referenced_message`, `message_snapshots`, …) holds
/// a non-empty array: every occurrence is checked, because an empty nested array may come first.
pub fn has_nonempty_attachments(d: &[u8]) -> bool {
    memmem::find_iter(d, ATTACHMENTS_KEY).any(|pos| {
        let mut i = skip_ws(d, pos + ATTACHMENTS_KEY.len());
        if d.get(i) != Some(&b':') {
            return false;
        }
        i = skip_ws(d, i + 1);
        if d.get(i) != Some(&b'[') {
            return false;
        }
        i = skip_ws(d, i + 1);
        d.get(i) == Some(&b'{')
    })
}

/// True when a `!` is followed, ASCII case-insensitively, by `health` or `ping`.
pub fn has_health_trigger(d: &[u8]) -> bool {
    memchr::memchr_iter(b'!', d).any(|pos| {
        let rest = d.get(pos + 1..).unwrap_or_default();
        [b"health".as_slice(), b"ping".as_slice()]
            .iter()
            .any(|word| {
                rest.get(..word.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(word))
            })
    })
}

/// Stage B: only messages passing this are parsed (unless DEBUG logging needs every message).
pub fn prefilter_message_create(d: &str) -> bool {
    let b = d.as_bytes();
    has_nonempty_attachments(b) || has_health_trigger(b)
}
