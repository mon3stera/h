//! Bilingual (ASCII + CJK) pre-tokenizer for SQLite FTS5.
//!
//! SQLite's built-in `unicode61` tokenizer does not segment unspaced Chinese or
//! Japanese text. By emitting lowercase ASCII/Unicode words alongside CJK
//! character unigrams and bigrams into the FTS5 shadow table (and applying the
//! same tokenization to queries), both single-character and multi-character CJK
//! queries match cleanly with BM25 ranking and zero external tokenizer plugins.

/// Produces space-separated tokens for indexing in `memories_fts`.
pub fn tokenize_for_fts(text: &str) -> String {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    for ch in text.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut tokens);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut tokens);
            for lower in ch.to_lowercase() {
                word.push(lower);
            }
        } else {
            flush_word(&mut word, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }

    flush_word(&mut word, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);

    tokens.join(" ")
}

/// Builds a safe FTS5 `MATCH` expression (OR-joined quoted terms so partial
/// overlap ranks via BM25 instead of returning zero hits on one extra term).
pub fn fts_query(raw: &str) -> Option<String> {
    let mut terms = Vec::new();
    let mut word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    for ch in raw.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut terms);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_cjk_query(&mut cjk_run, &mut terms);
            for lower in ch.to_lowercase() {
                word.push(lower);
            }
        } else {
            flush_word(&mut word, &mut terms);
            flush_cjk_query(&mut cjk_run, &mut terms);
        }
    }

    flush_word(&mut word, &mut terms);
    flush_cjk_query(&mut cjk_run, &mut terms);

    terms.sort();
    terms.dedup();

    if terms.is_empty() {
        return None;
    }

    let expr = terms
        .into_iter()
        .map(|term| {
            let escaped = term.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" OR ");

    Some(expr)
}

fn flush_word(word: &mut String, out: &mut Vec<String>) {
    if !word.is_empty() {
        out.push(std::mem::take(word));
    }
}

fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }

    // Emit unigrams for 1-char lookups and bigrams for precise multi-char BM25.
    for &ch in run.iter() {
        out.push(ch.to_string());
    }
    for pair in run.windows(2) {
        let mut s = String::with_capacity(8);
        s.push(pair[0]);
        s.push(pair[1]);
        out.push(s);
    }

    run.clear();
}

fn flush_cjk_query(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }

    if run.len() == 1 {
        out.push(run[0].to_string());
    } else {
        for pair in run.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(pair[0]);
            s.push(pair[1]);
            out.push(s);
        }
    }

    run.clear();
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}
