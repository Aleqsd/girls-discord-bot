//! Python-compatible string helpers (`str.isspace`, `strip`, `splitlines`, `" ".join(s.split())`).

/// Python `str.isspace` for one character.
///
/// Rust's `char::is_whitespace` (Unicode `White_Space`, 25 code points) plus U+001C..U+001F, which
/// Python also treats as whitespace (29 code points in total).
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()`.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// Python `str.rstrip()`.
pub fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(py_isspace)
}

/// Python `str.lstrip()`.
pub fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(py_isspace)
}

/// Line boundaries of Python `str.splitlines` (`\r\n` is handled as one boundary by the splitter).
pub fn is_line_boundary(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Python `str.splitlines()` (no `keepends`): no trailing empty item, `""` gives an empty list.
pub fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut iter = s.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if !is_line_boundary(c) {
            continue;
        }
        out.push(s.get(start..i).unwrap_or(""));
        let mut end = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(j, '\n')) = iter.peek() {
                iter.next();
                end = j + 1;
            }
        }
        start = end;
    }
    if start < s.len() {
        out.push(s.get(start..).unwrap_or(""));
    }
    out
}

/// Python `" ".join(s.split())`: trims and collapses every run of whitespace into one space.
pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split(py_isspace).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Length in UTF-16 code units (Discord's 2,000-character limit is never smaller than this).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Escapes text placed inside a `||spoiler||`: `\` becomes `\\` and `|` becomes `\|`, so speech that
/// contains `||` cannot close the spoiler early.
pub fn spoiler_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c == '\\' || c == '|' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// UTF-16 width of `spoiler_escape(s)` without building it.
pub fn spoiler_escaped_utf16_len(s: &str) -> usize {
    s.chars()
        .map(|c| {
            if c == '\\' || c == '|' {
                2
            } else {
                c.len_utf16()
            }
        })
        .sum()
}

/// Truncates `s` to at most `max_units` UTF-16 code units, at a code-point boundary.
pub fn truncate_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > max_units {
            return s.get(..i).unwrap_or("");
        }
        units += w;
    }
    s
}
