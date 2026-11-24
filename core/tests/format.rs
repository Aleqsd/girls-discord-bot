//! `format` extras and the B1 chunking (design §7.3, §9.6 rows `format extras` and `chunk`).

use girls_core::format::{
    block_quote, build_message, prepare_transcript, render_chunks, sanitize_summary,
    summary_requested, SummaryState, MAX_TRANSCRIPT_CHUNKS, MESSAGE_LIMIT,
};
use girls_core::strings::{N6_TRUNCATED, S8_SUMMARY_UNAVAILABLE};
use girls_core::text::utf16_len;

/// Deterministic French-like text of at least `chars` characters, single spaces between words.
fn paragraph(chars: usize) -> String {
    let words = [
        "bonjour",
        "je",
        "serai",
        "en",
        "retard",
        "de",
        "dix",
        "minutes",
        "garde-moi",
        "une",
        "place",
        "près",
        "de",
        "la",
        "fenêtre",
        "s'il",
        "te",
        "plaît",
        "parce",
        "qu'il",
        "fait",
        "très",
        "chaud",
        "aujourd'hui",
    ];
    let mut out = String::new();
    let mut i = 0usize;
    while out.chars().count() < chars {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(words[i % words.len()]);
        i += 1;
    }
    out
}

/// Removes the quote prefix (and spoiler wrapping) of a rendered transcript line.
fn line_text(line: &str, spoiler: bool) -> String {
    let body = line
        .strip_prefix("> ")
        .unwrap_or(line.strip_prefix('>').unwrap_or(line));
    if !spoiler {
        return body.to_owned();
    }
    let inner = body
        .strip_prefix("||")
        .and_then(|b| b.strip_suffix("||"))
        .unwrap_or(body);
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

fn transcript_lines(chunks: &[String]) -> Vec<String> {
    chunks
        .iter()
        .flat_map(|c| c.split('\n'))
        .filter(|l| l.starts_with('>'))
        .map(str::to_owned)
        .collect()
}

// ------------------------------------------------------------------ format extras

#[test]
fn splitlines_separators() {
    assert_eq!(block_quote("a\u{0b}b"), "> a\n> b");
    assert_eq!(block_quote("a\u{1c}b"), "> a\n> b");
    assert_eq!(block_quote("a\u{1d}b\u{1e}c"), "> a\n> b\n> c");
    assert_eq!(block_quote("a\u{85}b"), "> a\n> b");
    assert_eq!(block_quote("a\u{2029}b"), "> a\n> b");
    assert_eq!(block_quote("a\n"), "> a");
    assert_eq!(block_quote("a\n\n"), "> a\n>");
    assert_eq!(block_quote("\n"), ">");
    assert_eq!(block_quote("a\r\n\r\nb"), "> a\n>\n> b");
}

#[test]
fn rstrip_with_nbsp() {
    assert_eq!(block_quote("a\u{a0}"), "> a");
    assert_eq!(block_quote("a \u{3000}\u{1f}"), "> a");
    assert_eq!(block_quote("\u{a0}\u{a0}"), ">");
}

#[test]
fn summary_threshold_code_points() {
    assert!(!summary_requested(&"é".repeat(400)));
    assert!(summary_requested(&"é".repeat(401)));
    // An emoji is one code point (two UTF-16 units).
    assert!(!summary_requested(&"\u{1F600}".repeat(400)));
    assert!(summary_requested(&"\u{1F600}".repeat(401)));
    assert!(!summary_requested(&"a".repeat(400)));
}

#[test]
fn transcript_is_stripped_before_measuring_and_quoting() {
    let raw = format!("  {}\n", "a".repeat(400));
    let t = prepare_transcript(&raw).unwrap();
    assert!(!summary_requested(&t));
    let out = build_message(&t, &SummaryState::NotRequested);
    assert_eq!(out, format!("> {}", "a".repeat(400)));
    assert!(out.starts_with("> a"));
    assert_eq!(prepare_transcript(" \n\t\u{a0}"), None);
    assert_eq!(prepare_transcript(" Bonjour.").as_deref(), Some("Bonjour."));
}

#[test]
fn summary_sanitising() {
    assert_eq!(
        sanitize_summary("Résumé : Elle arrive.").as_deref(),
        Some("Elle arrive.")
    );
    assert_eq!(
        sanitize_summary("Résumé: Elle arrive.").as_deref(),
        Some("Elle arrive.")
    );
    assert_eq!(
        sanitize_summary("  Résumé :\n Elle  arrive. ").as_deref(),
        Some("Elle arrive.")
    );
    // Only one echo is removed.
    assert_eq!(
        sanitize_summary("Résumé : Résumé : x").as_deref(),
        Some("Résumé : x")
    );
    assert_eq!(
        sanitize_summary("Voir [Nitro gratuit](https://example.com) vite").as_deref(),
        Some("Voir [Nitro gratuit] (https://example.com) vite")
    );
    assert_eq!(sanitize_summary("Résumé :"), None);
    assert_eq!(sanitize_summary(""), None);
}

// ------------------------------------------------------------------ chunk (B1)

#[test]
fn short_transcript_is_one_chunk_equal_to_build_message() {
    for (t, s) in [
        ("Salut", SummaryState::NotRequested),
        ("Salut\nça va", SummaryState::Ok("Une phrase.".to_owned())),
        ("Salut", SummaryState::Failed),
    ] {
        assert_eq!(render_chunks(t, &s, false), vec![build_message(t, &s)]);
    }
    let long_line = paragraph(1_900);
    let summary = SummaryState::Ok("Une phrase courte.".to_owned());
    let chunks = render_chunks(&long_line, &summary, false);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0], build_message(&long_line, &summary));
    // Exactly at the limit.
    let exact = "a".repeat(MESSAGE_LIMIT - 2);
    assert_eq!(
        render_chunks(&exact, &SummaryState::NotRequested, false),
        vec![format!("> {exact}")]
    );
}

#[test]
fn long_paragraph_splits_on_whitespace() {
    let text = paragraph(4_500);
    let chunks = render_chunks(&text, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 3, "{chunks:?}");
    for c in &chunks {
        assert!(utf16_len(c) <= MESSAGE_LIMIT);
        assert!(c.starts_with("> "));
        assert!(!c.ends_with(' '));
    }
    let rejoined: Vec<String> = transcript_lines(&chunks)
        .iter()
        .map(|l| line_text(l, false))
        .collect();
    assert_eq!(words(&rejoined.join(" ")), words(&text));
    // The first two chunks are filled close to the limit.
    assert!(utf16_len(&chunks[0]) > MESSAGE_LIMIT - 30);
}

#[test]
fn summary_joins_last_chunk_or_becomes_its_own_message() {
    let text = paragraph(4_500);
    let summary = SummaryState::Ok("Elle sera en retard.".to_owned());
    let chunks = render_chunks(&text, &summary, false);
    assert_eq!(chunks.len(), 3);
    assert!(chunks[2].ends_with("\nRésumé : Elle sera en retard."));

    // Last chunk full: the summary is its own (last) message.
    let full = "a".repeat(MESSAGE_LIMIT - 2);
    let chunks = render_chunks(&full, &SummaryState::Failed, false);
    assert_eq!(
        chunks,
        vec![format!("> {full}"), S8_SUMMARY_UNAVAILABLE.to_owned()]
    );
}

#[test]
fn word_longer_than_a_chunk_is_hard_split() {
    let word = "x".repeat(2_500);
    let chunks = render_chunks(&word, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0], format!("> {}", "x".repeat(MESSAGE_LIMIT - 2)));
    let joined: String = transcript_lines(&chunks)
        .iter()
        .map(|l| line_text(l, false))
        .collect();
    assert_eq!(joined, word);
}

#[test]
fn astral_emoji_count_two_units() {
    let fits = "\u{1F600}".repeat(999); // 1,998 units + "> "
    assert_eq!(
        render_chunks(&fits, &SummaryState::NotRequested, false).len(),
        1
    );
    let over = "\u{1F600}".repeat(1_000); // 2,000 units + "> " > limit
    let chunks = render_chunks(&over, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 2);
    for c in &chunks {
        assert!(utf16_len(c) <= MESSAGE_LIMIT);
        assert!(c.chars().count() <= MESSAGE_LIMIT);
    }
    let joined: String = transcript_lines(&chunks)
        .iter()
        .map(|l| line_text(l, false))
        .collect();
    assert_eq!(joined, over);
}

#[test]
fn line_boundaries_first() {
    let a = paragraph(1_500);
    let b = paragraph(1_000);
    let text = format!("{a}\n{b}");
    let chunks = render_chunks(&text, &SummaryState::NotRequested, false);
    assert_eq!(chunks, vec![format!("> {a}"), format!("> {b}")]);

    // Short lines pack together.
    let text = "un\ndeux\n\ntrois";
    assert_eq!(
        render_chunks(text, &SummaryState::NotRequested, false),
        vec!["> un\n> deux\n>\n> trois".to_owned()]
    );
}

#[test]
fn long_line_after_short_line_fills_the_current_chunk() {
    let short = "Coucou";
    let long = paragraph(3_000);
    let text = format!("{short}\n{long}");
    let chunks = render_chunks(&text, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 2);
    assert!(chunks[0].starts_with("> Coucou\n> "));
    let rejoined: Vec<String> = transcript_lines(&chunks)
        .iter()
        .map(|l| line_text(l, false))
        .collect();
    assert_eq!(words(&rejoined.join(" ")), words(&text));
}

#[test]
fn more_than_eight_chunks_truncates_with_n6() {
    let text = paragraph(20_000);
    let summary = SummaryState::Ok("Un long monologue.".to_owned());
    let chunks = render_chunks(&text, &summary, false);
    assert!(chunks.len() == MAX_TRANSCRIPT_CHUNKS || chunks.len() == MAX_TRANSCRIPT_CHUNKS + 1);
    for c in &chunks {
        assert!(utf16_len(c) <= MESSAGE_LIMIT, "{}", utf16_len(c));
    }
    let eighth = &chunks[MAX_TRANSCRIPT_CHUNKS - 1];
    let n6_pos = eighth.find(N6_TRUNCATED).unwrap();
    assert_eq!(&eighth[n6_pos - 1..n6_pos], "\n");
    // The summary still follows (joined to chunk 8 or as a 9th message).
    assert!(chunks
        .last()
        .unwrap()
        .ends_with("Résumé : Un long monologue."));
    // Nothing is lost before the truncation point: the words form a prefix of the input.
    let kept: Vec<String> = transcript_lines(&chunks)
        .iter()
        .filter(|l| l.as_str() != N6_TRUNCATED)
        .map(|l| line_text(l, false))
        .collect();
    let kept_words = words(&kept.join(" "));
    assert!(kept_words.len() > 1_000);
    assert_eq!(kept_words[..], words(&text)[..kept_words.len()]);
}

#[test]
fn exactly_eight_full_chunks_are_not_truncated() {
    // 8 lines that each fill a chunk.
    let line = "a".repeat(MESSAGE_LIMIT - 2);
    let text = vec![line.clone(); 8].join("\n");
    let chunks = render_chunks(&text, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 8);
    assert!(chunks.iter().all(|c| !c.contains(N6_TRUNCATED)));
    let text9 = vec![line; 9].join("\n");
    let chunks = render_chunks(&text9, &SummaryState::NotRequested, false);
    assert_eq!(chunks.len(), 8);
    assert!(chunks[7].ends_with(N6_TRUNCATED));
}

#[test]
fn spoiler_wrapping_and_escaping() {
    assert_eq!(
        render_chunks("Salut", &SummaryState::NotRequested, true),
        vec!["> ||Salut||".to_owned()]
    );
    assert_eq!(
        render_chunks("a || b \\ c\n\n  d", &SummaryState::Failed, true),
        vec![
            "> ||a \\|\\| b \\\\ c||\n>\n> ||  d||\nRésumé indisponible pour le moment.".to_owned()
        ]
    );
    assert_eq!(
        render_chunks("x", &SummaryState::Ok("a|b".to_owned()), true),
        vec!["> ||x||\nRésumé : ||a\\|b||".to_owned()]
    );
}

#[test]
fn spoiler_wrapping_with_splitting() {
    let base = paragraph(4_000);
    // Add pipes and backslashes, which take two units each once escaped.
    let text = base.replace("de ", "d|e ").replace("la ", "l\\a ");
    let chunks = render_chunks(&text, &SummaryState::NotRequested, true);
    assert!(chunks.len() >= 3);
    for c in &chunks {
        assert!(utf16_len(c) <= MESSAGE_LIMIT);
        for line in c.split('\n') {
            assert!(line.starts_with("> ||") && line.ends_with("||"), "{line}");
            // No unescaped pipe inside the spoiler.
            let inner = &line[4..line.len() - 2];
            let mut prev_backslash = false;
            for ch in inner.chars() {
                if ch == '|' {
                    assert!(prev_backslash, "unescaped pipe in {line}");
                }
                prev_backslash = ch == '\\' && !prev_backslash;
            }
        }
    }
    let rejoined: Vec<String> = transcript_lines(&chunks)
        .iter()
        .map(|l| line_text(l, true))
        .collect();
    assert_eq!(words(&rejoined.join(" ")), words(&text));
}

#[test]
fn long_single_line_transcripts_render_in_linear_time() {
    // OpenAI and Whisper return one paragraph without newlines; a 2 h upload is ~150k characters.
    // Each step reads at most one chunk of the line and the first pass stops at the 9th chunk, so
    // even 2M characters render quickly (the old rescan of the whole rest was quadratic).
    let text = "garde-moi une place près de la fenêtre s'il te plaît ".repeat(40_000);
    assert!(text.chars().count() > 2_000_000);
    let started = std::time::Instant::now();
    let chunks = render_chunks(&text, &SummaryState::Failed, false);
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs_f64() < 3.0, "{elapsed:?}");
    assert_eq!(chunks.len(), MAX_TRANSCRIPT_CHUNKS + 1); // 8 transcript chunks + the summary line
    assert!(chunks[MAX_TRANSCRIPT_CHUNKS - 1].ends_with(&format!("\n{N6_TRUNCATED}")));
    assert_eq!(chunks[MAX_TRANSCRIPT_CHUNKS], S8_SUMMARY_UNAVAILABLE);
    for c in &chunks {
        assert!(utf16_len(c) <= MESSAGE_LIMIT);
    }
    // The same text with a spoiler.
    let chunks = render_chunks(&text, &SummaryState::NotRequested, true);
    assert_eq!(chunks.len(), MAX_TRANSCRIPT_CHUNKS);
}
