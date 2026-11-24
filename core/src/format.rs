//! Transcript rendering (spec §9, design §7.3): the Python block quote and message assembly, the summary
//! threshold and sanitising, and the B1 splitting into Discord-sized chunks.

use crate::strings::{N6_TRUNCATED, S7_SUMMARY_LABEL, S8_SUMMARY_UNAVAILABLE};
use crate::text::{
    collapse_ws, py_lstrip, py_rstrip, py_splitlines, py_strip, spoiler_escape,
    spoiler_escaped_utf16_len, truncate_utf16, utf16_len,
};

/// A summary is requested when the stripped transcript has **more than** this many code points.
pub const SUMMARY_THRESHOLD_CHARS: usize = 400;
/// Discord message limit, counted in UTF-16 code units (never fewer than code points).
pub const MESSAGE_LIMIT: usize = 2000;
/// Maximum number of transcript chunks per attachment; the summary may add a 9th message.
pub const MAX_TRANSCRIPT_CHUNKS: usize = 8;

/// Summary outcome for one attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryState {
    /// Transcript of at most 400 code points: no summary line.
    NotRequested,
    /// Sanitised summary text. An empty text renders S8 (B10 fix).
    Ok(String),
    /// Summary requested but unavailable: S8.
    Failed,
}

impl SummaryState {
    /// The summary line, if any (spoiler-wrapped when `spoiler`).
    pub fn line(&self, spoiler: bool) -> Option<String> {
        match self {
            SummaryState::NotRequested => None,
            SummaryState::Ok(s) if !py_strip(s).is_empty() => Some(if spoiler {
                format!("{S7_SUMMARY_LABEL}||{}||", spoiler_escape(s))
            } else {
                format!("{S7_SUMMARY_LABEL}{s}")
            }),
            SummaryState::Ok(_) | SummaryState::Failed => Some(S8_SUMMARY_UNAVAILABLE.to_owned()),
        }
    }
}

/// `Transcript.text = text.strip()` for both providers; `None` when nothing is left (S11, B10).
pub fn prepare_transcript(raw: &str) -> Option<String> {
    let s = py_strip(raw);
    (!s.is_empty()).then(|| s.to_owned())
}

/// `len(transcript.text) > 400`, counted in code points.
pub fn summary_requested(transcript: &str) -> bool {
    transcript.chars().count() > SUMMARY_THRESHOLD_CHARS
}

/// Python `_format_block_quote` (`bot.py:25-29`), byte for byte.
pub fn block_quote(text: &str) -> String {
    let lines = py_splitlines(text);
    let lines: Vec<&str> = if lines.is_empty() { vec![text] } else { lines };
    lines
        .iter()
        .map(|line| quote_line(line, false))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Python `_build_transcript_message` (`bot.py:176-191`), with the B10 fix: an empty summary renders
/// S8 instead of `Résumé : `.
pub fn build_message(transcript: &str, summary: &SummaryState) -> String {
    let mut out = block_quote(transcript);
    if let Some(line) = summary.line(false) {
        out.push('\n');
        out.push_str(&line);
    }
    out
}

/// One quoted line: empty or whitespace-only → `>`; else `py_rstrip("> " + line)`; with `spoiler`, a
/// non-empty line becomes `"> ||" + escape(py_rstrip(line)) + "||"`.
pub fn quote_line(line: &str, spoiler: bool) -> String {
    let content = py_rstrip(line);
    if content.is_empty() {
        ">".to_owned()
    } else {
        format_piece(content, spoiler)
    }
}

fn format_piece(content: &str, spoiler: bool) -> String {
    if spoiler {
        format!("> ||{}||", spoiler_escape(content))
    } else {
        format!("> {content}")
    }
}

fn piece_width(content: &str, spoiler: bool) -> usize {
    if spoiler {
        6 + spoiler_escaped_utf16_len(content)
    } else {
        2 + utf16_len(content)
    }
}

fn piece_overhead(spoiler: bool) -> usize {
    if spoiler {
        6
    } else {
        2
    }
}

fn char_width(c: char, spoiler: bool) -> usize {
    if spoiler && (c == '\\' || c == '|') {
        2
    } else {
        c.len_utf16()
    }
}

/// [`piece_width`] that stops counting past `cap`: a wider piece reports `cap + 1`. Each step of
/// `place_line` then reads at most one chunk's worth of the line, so a long single-line transcript
/// renders in linear time.
fn piece_width_capped(content: &str, spoiler: bool, cap: usize) -> usize {
    let mut width = piece_overhead(spoiler);
    for c in content.chars() {
        width += char_width(c, spoiler);
        if width > cap {
            return cap + 1;
        }
    }
    width
}

/// Longest prefix of `text` that ends right before a whitespace character and whose (escaped) width
/// fits `budget`. Returns `(piece_end, rest_start)` byte offsets; `None` when even the first word
/// does not fit.
fn cut_at_whitespace(text: &str, budget: usize, spoiler: bool) -> Option<(usize, usize)> {
    let mut width = 0usize;
    let mut last_word_end: Option<(usize, usize)> = None; // (byte end, width at that end)
    let mut best: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if crate::text::py_isspace(c) {
            if let Some((end, w)) = last_word_end {
                if w <= budget {
                    best = Some(end);
                }
            }
        } else {
            width += char_width(c, spoiler);
            if width > budget {
                break;
            }
            last_word_end = Some((i + c.len_utf8(), width));
            continue;
        }
        width += char_width(c, spoiler);
        if width > budget {
            break;
        }
    }
    let end = best?;
    let rest = text.get(end..).unwrap_or("");
    let rest_start = end + (rest.len() - py_lstrip(rest).len());
    Some((end, rest_start))
}

/// Largest code-point prefix of `text` whose (escaped) width fits `budget`; at least one character.
fn hard_cut(text: &str, budget: usize, spoiler: bool) -> usize {
    let mut width = 0usize;
    for (i, c) in text.char_indices() {
        let w = char_width(c, spoiler);
        if width + w > budget {
            return if i == 0 { c.len_utf8() } else { i };
        }
        width += w;
    }
    text.len()
}

/// Greedy line packer with a per-chunk limit.
struct Chunker {
    chunks: Vec<String>,
    cur: String,
    cur_units: usize,
    /// Limit for chunk `k` (0-based).
    limits: fn(usize, bool) -> usize,
    truncating: bool,
    /// Set once the last allowed chunk is closed (truncating pass only).
    stopped: bool,
}

impl Chunker {
    fn new(truncating: bool) -> Self {
        Self {
            chunks: Vec::new(),
            cur: String::new(),
            cur_units: 0,
            limits: chunk_limit,
            truncating,
            stopped: false,
        }
    }

    fn limit(&self, k: usize) -> usize {
        (self.limits)(k, self.truncating)
    }

    fn room(&self) -> usize {
        let limit = self.limit(self.chunks.len());
        if self.cur.is_empty() {
            limit
        } else {
            limit.saturating_sub(self.cur_units + 1)
        }
    }

    fn push(&mut self, line: &str, units: usize) {
        if !self.cur.is_empty() {
            self.cur.push('\n');
            self.cur_units += 1;
        }
        self.cur.push_str(line);
        self.cur_units += units;
    }

    fn flush(&mut self) {
        if self.cur.is_empty() {
            return;
        }
        self.chunks.push(std::mem::take(&mut self.cur));
        self.cur_units = 0;
        // The truncating pass keeps 8 chunks; the first pass only has to tell whether a 9th exists.
        let keep = if self.truncating {
            MAX_TRANSCRIPT_CHUNKS
        } else {
            MAX_TRANSCRIPT_CHUNKS + 1
        };
        if self.chunks.len() >= keep {
            self.stopped = true;
        }
    }

    /// Places one transcript line (raw, before quoting).
    fn place_line(&mut self, raw: &str, spoiler: bool) {
        if self.stopped {
            return;
        }
        let content = py_rstrip(raw);
        if content.is_empty() {
            if self.room() < 1 {
                self.flush();
                if self.stopped {
                    return;
                }
            }
            self.push(">", 1);
            return;
        }
        let mut rest = content;
        // Every iteration returns, flushes a non-empty chunk, or consumes at least one character.
        while !rest.is_empty() && !self.stopped {
            // Compared only with limits ≤ MESSAGE_LIMIT, so counting further is wasted work.
            let width = piece_width_capped(rest, spoiler, MESSAGE_LIMIT);
            if width <= self.room() {
                let piece = format_piece(rest, spoiler);
                self.push(&piece, width);
                return;
            }
            // Line boundaries first: a line that fits a fresh chunk starts one.
            if !self.cur.is_empty() && width <= self.limit(self.chunks.len() + 1) {
                self.flush();
                continue;
            }
            let budget = self.room().saturating_sub(piece_overhead(spoiler));
            if let Some((end, next)) = cut_at_whitespace(rest, budget, spoiler) {
                let head = rest.get(..end).unwrap_or("");
                let piece = format_piece(head, spoiler);
                let w = piece_width(head, spoiler);
                self.push(&piece, w);
                self.flush();
                rest = rest.get(next..).unwrap_or("");
                continue;
            }
            if !self.cur.is_empty() {
                self.flush();
                continue;
            }
            // The first word alone is longer than a whole chunk: hard split at a code-point boundary.
            let end = hard_cut(rest, budget, spoiler);
            let head = rest.get(..end).unwrap_or("");
            let piece = format_piece(head, spoiler);
            let w = piece_width(head, spoiler);
            self.push(&piece, w);
            self.flush();
            rest = py_lstrip(rest.get(end..).unwrap_or(""));
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.flush();
        self.chunks
    }
}

/// Units reserved in chunk 8 for `"\n" + N6` when the transcript is truncated.
fn truncation_reserve() -> usize {
    1 + utf16_len(N6_TRUNCATED)
}

fn chunk_limit(k: usize, truncating: bool) -> usize {
    if truncating && k + 1 == MAX_TRANSCRIPT_CHUNKS {
        MESSAGE_LIMIT - truncation_reserve()
    } else {
        MESSAGE_LIMIT
    }
}

fn chunk_transcript(transcript: &str, spoiler: bool, truncating: bool) -> Vec<String> {
    let lines = py_splitlines(transcript);
    let lines: Vec<&str> = if lines.is_empty() {
        vec![transcript]
    } else {
        lines
    };
    let mut chunker = Chunker::new(truncating);
    for line in lines {
        chunker.place_line(line, spoiler);
    }
    chunker.finish()
}

/// Renders the messages for one attachment (design §7.3, B1):
///
/// 1. `py_splitlines`, each line quoted (`>` for blank lines; spoiler-wrapped and escaped when `spoiler`);
/// 2. lines joined with `\n` into chunks of at most 2,000 UTF-16 units, line boundaries first; a line
///    longer than a chunk splits at the last whitespace that fits and continues as a new `> ` line in
///    the next chunk; a word longer than a chunk is hard-split at a code-point boundary;
/// 3. at most 8 transcript chunks: past that, chunk 8 ends with N6;
/// 4. the summary line (S7 or S8) joins the last chunk when it fits, else it is its own last message.
///
/// When everything fits in one message, the result equals [`build_message`] (non-spoiler case).
pub fn render_chunks(transcript: &str, summary: &SummaryState, spoiler: bool) -> Vec<String> {
    let mut chunks = chunk_transcript(transcript, spoiler, false);
    if chunks.len() > MAX_TRANSCRIPT_CHUNKS {
        chunks = chunk_transcript(transcript, spoiler, true);
        chunks.truncate(MAX_TRANSCRIPT_CHUNKS);
        if let Some(last) = chunks.last_mut() {
            last.push('\n');
            last.push_str(N6_TRUNCATED);
        }
    }
    if chunks.is_empty() {
        chunks.push(">".to_owned());
    }
    if let Some(line) = summary.line(spoiler) {
        let line = truncate_utf16(&line, MESSAGE_LIMIT).to_owned();
        let line_units = utf16_len(&line);
        match chunks.last_mut() {
            Some(last) if utf16_len(last) + 1 + line_units <= MESSAGE_LIMIT => {
                last.push('\n');
                last.push_str(&line);
            }
            _ => chunks.push(line),
        }
    }
    chunks
}

/// Summary post-processing: Python's `" ".join(text.strip().split())`, then one leading `Résumé :` /
/// `Résumé:` echo removed and masked links neutralised (`](` → `] (`). `None` when nothing is left (S8).
pub fn sanitize_summary(raw: &str) -> Option<String> {
    let collapsed = collapse_ws(raw);
    let mut s = collapsed.as_str();
    for echo in [
        "Résumé :",
        "Résumé:",
        "résumé :",
        "résumé:",
        "RÉSUMÉ :",
        "RÉSUMÉ:",
    ] {
        if let Some(rest) = s.strip_prefix(echo) {
            s = py_lstrip(rest);
            break;
        }
    }
    let cleaned = s.replace("](", "] (");
    (!cleaned.is_empty()).then_some(cleaned)
}
