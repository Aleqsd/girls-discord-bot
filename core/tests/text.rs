//! Python-compatible text helpers (§9.6 row `text`).

use girls_core::text::{
    collapse_ws, py_isspace, py_lstrip, py_rstrip, py_splitlines, py_strip, spoiler_escape,
    spoiler_escaped_utf16_len, truncate_utf16, utf16_len,
};

/// The 29 code points Python's `str.isspace` accepts (enumerated with CPython 3.13).
const PY_WHITESPACE: [u32; 29] = [
    0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x85, 0xA0, 0x1680, 0x2000, 0x2001,
    0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F,
    0x205F, 0x3000,
];

#[test]
fn py_isspace_matches_python_exactly() {
    let mut found = Vec::new();
    for cp in 0..=0x10FFFFu32 {
        if let Some(c) = char::from_u32(cp) {
            if py_isspace(c) {
                found.push(cp);
            }
        }
    }
    assert_eq!(found, PY_WHITESPACE.to_vec());
}

#[test]
fn collapse_ws_vectors() {
    assert_eq!(collapse_ws("  Une phrase.\n"), "Une phrase.");
    assert_eq!(collapse_ws("Ligne 1\n\nLigne 2"), "Ligne 1 Ligne 2");
    assert_eq!(collapse_ws("a\u{a0}\u{a0}b"), "a b");
    assert_eq!(collapse_ws("   "), "");
    assert_eq!(collapse_ws("a\u{1c}b"), "a b");
    assert_eq!(collapse_ws("\u{3000}a\u{2028}\u{2029}b\u{85}"), "a b");
}

#[test]
fn strip_helpers() {
    assert_eq!(py_strip("\u{1f} a \u{a0}"), "a");
    assert_eq!(py_rstrip(" a \u{1c}"), " a");
    assert_eq!(py_lstrip("\u{1d} a "), "a ");
    assert_eq!(py_strip("\u{200b}a"), "\u{200b}a"); // ZERO WIDTH SPACE is not whitespace in Python
}

#[test]
fn splitlines_like_python() {
    assert_eq!(py_splitlines(""), Vec::<&str>::new());
    assert_eq!(py_splitlines("a"), vec!["a"]);
    assert_eq!(py_splitlines("a\n"), vec!["a"]);
    assert_eq!(py_splitlines("a\n\n"), vec!["a", ""]);
    assert_eq!(py_splitlines("\n"), vec![""]);
    assert_eq!(py_splitlines("a\r\nb\rc\nd"), vec!["a", "b", "c", "d"]);
    assert_eq!(py_splitlines("a\r\r\nb"), vec!["a", "", "b"]);
    assert_eq!(
        py_splitlines("1\u{0b}2\u{0c}3\u{1c}4\u{1d}5\u{1e}6\u{85}7\u{2028}8\u{2029}9"),
        vec!["1", "2", "3", "4", "5", "6", "7", "8", "9"]
    );
    // U+001F is whitespace but not a line boundary.
    assert_eq!(py_splitlines("a\u{1f}b"), vec!["a\u{1f}b"]);
}

#[test]
fn utf16_and_escaping() {
    assert_eq!(utf16_len("é"), 1);
    assert_eq!(utf16_len("\u{1F600}"), 2);
    assert_eq!(spoiler_escape("a|b\\c"), "a\\|b\\\\c");
    assert_eq!(spoiler_escaped_utf16_len("a|b\\c\u{1F600}"), 9);
    assert_eq!(truncate_utf16("ab\u{1F600}c", 3), "ab");
    assert_eq!(truncate_utf16("ab\u{1F600}c", 4), "ab\u{1F600}");
    assert_eq!(truncate_utf16("abc", 10), "abc");
}
