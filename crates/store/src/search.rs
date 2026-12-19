//! Cross-session search helpers from `store.ts`: query terms, the FTS5 query,
//! snippets with highlights, opaque result ids and cursors.

use std::sync::LazyLock;

use aes::Aes256;
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use egoista_contracts::SearchSnippetPart;
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// A long command or tool result is found by its command, its opening output or
/// its final lines (UTF-16 code units, as the TS build measured them).
pub const SEARCH_OUTPUT_HEAD_CHARACTERS: usize = 12 * 1024;
pub const SEARCH_OUTPUT_TAIL_CHARACTERS: usize = 4 * 1024;
const ASCII_SNIPPET_SCAN_THRESHOLD: usize = 4_096;
const SEARCH_SNAPSHOT_REUSE_SCAN_LIMIT: usize = 16_384;

static SEARCH_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}][\p{L}\p{N}\p{M}_]*").expect("token pattern"));
static ASCII_COMPARABLE_SEARCH_TERM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_]*$").expect("term pattern"));
static ASCII_FTS_SEARCH_TERM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9]+$").expect("fts term"));
static ASCII_FTS_TEXT_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z0-9]+").expect("fts token"));
static SEARCH_COMBINING_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{M}").expect("marks"));

#[derive(Clone, Copy, Debug)]
struct SnippetToken {
    start: usize,
    end: usize,
    highlighted: bool,
}

/// Bound a long command or tool output to its head and tail.
pub fn bounded_search_text(text: &str) -> String {
    let units: usize = text.chars().map(char::len_utf16).sum();
    if units <= SEARCH_OUTPUT_HEAD_CHARACTERS + SEARCH_OUTPUT_TAIL_CHARACTERS {
        return text.to_owned();
    }
    let mut head_end = 0;
    let mut counted = 0;
    for (index, ch) in text.char_indices() {
        if counted + ch.len_utf16() > SEARCH_OUTPUT_HEAD_CHARACTERS {
            break;
        }
        counted += ch.len_utf16();
        head_end = index + ch.len_utf8();
    }
    let mut tail_start = text.len();
    let mut counted = 0;
    for (index, ch) in text.char_indices().rev() {
        if counted + ch.len_utf16() > SEARCH_OUTPUT_TAIL_CHARACTERS {
            break;
        }
        counted += ch.len_utf16();
        tail_start = index;
    }
    format!("{}\n…\n{}", &text[..head_end], &text[tail_start..])
}

/// The query's distinct search words, normalized as the index tokenizes them.
pub fn search_terms(query: &str) -> Vec<String> {
    let normalized: String = query.nfkc().collect::<String>().to_lowercase();
    let mut terms: Vec<String> = Vec::new();
    for found in SEARCH_TOKEN.find_iter(&normalized) {
        if !terms.iter().any(|term| term == found.as_str()) {
            terms.push(found.as_str().to_owned());
        }
    }
    terms
}

/// Exact words rank ahead of prefixes.
pub fn to_fts_query(terms: &[String]) -> String {
    terms.iter().map(|term| format!("(\"{term}\" OR \"{term}\"*)")).collect::<Vec<_>>().join(" AND ")
}

pub(crate) fn ascii_fts_text_tokens(value: &str) -> Option<Vec<String>> {
    if value.len() > SEARCH_SNAPSHOT_REUSE_SCAN_LIMIT || !value.is_ascii() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    Some(ASCII_FTS_TEXT_TOKEN.find_iter(&lower).map(|found| found.as_str().to_owned()).collect())
}

/// Whether a new indexed text certainly cannot match a retained ranking.
pub(crate) fn ascii_fts_tokens_definitely_miss(search: &[String], text: &[String]) -> bool {
    search
        .iter()
        .filter(|term| ASCII_FTS_SEARCH_TERM.is_match(term))
        .any(|term| !text.iter().any(|token| token.starts_with(term.as_str())))
}

pub fn comparable_search_token(value: &str) -> String {
    if value.is_ascii() {
        return value.to_ascii_lowercase();
    }
    let decomposed: String = value.nfkd().collect::<String>().to_lowercase();
    SEARCH_COMBINING_MARK.replace_all(&decomposed, "").into_owned()
}

/// Plain-text parts with the matched words highlighted; never HTML.
pub fn create_search_snippet(value: &str, terms: &[String]) -> Vec<SearchSnippetPart> {
    let comparable: Vec<String> = terms.iter().map(|term| comparable_search_token(term)).collect();
    create_search_snippet_with_comparable_terms(value, &comparable)
}

pub(crate) fn create_search_snippet_with_comparable_terms(value: &str, comparable_terms: &[String]) -> Vec<SearchSnippetPart> {
    if let Some(matcher) = ascii_snippet_matcher(value, comparable_terms) {
        return create_ascii_search_snippet(value, comparable_terms, &matcher);
    }
    const TOKEN_LIMIT: usize = 24;
    const RECENT_LIMIT: usize = TOKEN_LIMIT - 1;
    let mut recent: Vec<SnippetToken> = Vec::new();
    let mut first_tokens: Vec<SnippetToken> = Vec::new();
    let mut iterator = SEARCH_TOKEN.find_iter(value);
    let mut recent_start = 0;
    let mut token_count = 0;
    let mut first_match = 0usize;
    let mut selected_prior_count = 0;
    let mut preceding: Vec<SnippetToken> = Vec::new();
    let mut tokens: Option<Vec<SnippetToken>> = None;
    let mut ends_at_value_end = true;

    while let Some(found) = iterator.next() {
        let text = found.as_str();
        let token = SnippetToken {
            start: found.start(),
            end: found.end(),
            highlighted: {
                let comparable = comparable_search_token(text);
                comparable_terms.iter().any(|term| comparable.starts_with(term.as_str()))
            },
        };
        let token_index = token_count;
        token_count += 1;
        if let Some(selected) = tokens.as_mut() {
            selected.push(token);
            if selected.len() < TOKEN_LIMIT {
                continue;
            }
            ends_at_value_end = iterator.next().is_none();
            break;
        }
        if first_tokens.len() < TOKEN_LIMIT {
            first_tokens.push(token);
        }
        if token.highlighted {
            first_match = token_index;
            preceding = if recent_start == 0 {
                recent.clone()
            } else {
                recent[recent_start..].iter().chain(&recent[..recent_start]).copied().collect()
            };
            selected_prior_count = preceding.len().min(6);
            let mut selected: Vec<SnippetToken> = preceding[preceding.len() - selected_prior_count..].to_vec();
            selected.push(token);
            tokens = Some(selected);
            continue;
        }
        if recent.len() < RECENT_LIMIT {
            recent.push(token);
        } else {
            recent[recent_start] = token;
            recent_start = (recent_start + 1) % RECENT_LIMIT;
        }
    }

    if token_count == 0 {
        return vec![SearchSnippetPart { text: value.to_owned(), highlighted: false }];
    }
    let mut first_token = 0;
    let tokens = match tokens {
        None => {
            ends_at_value_end = token_count <= TOKEN_LIMIT;
            first_tokens
        }
        Some(mut selected) => {
            if ends_at_value_end && selected.len() < TOKEN_LIMIT {
                let unselected_prior_count = preceding.len() - selected_prior_count;
                let additional = (TOKEN_LIMIT - selected.len()).min(unselected_prior_count);
                if additional > 0 {
                    let end = preceding.len() - selected_prior_count;
                    let mut grown = preceding[end - additional..end].to_vec();
                    grown.append(&mut selected);
                    selected = grown;
                    selected_prior_count += additional;
                }
            }
            first_token = first_match - selected_prior_count;
            selected
        }
    };
    format_search_snippet(value, &tokens, first_token == 0, ends_at_value_end)
}

fn ascii_snippet_matcher(value: &str, comparable_terms: &[String]) -> Option<Regex> {
    if comparable_terms.is_empty() || !comparable_terms.iter().all(|term| ASCII_COMPARABLE_SEARCH_TERM.is_match(term)) {
        return None;
    }
    let matcher = Regex::new(&format!("(?i){}", comparable_terms.join("|"))).ok()?;
    if matcher.find(value).is_some_and(|found| found.start() < ASCII_SNIPPET_SCAN_THRESHOLD) {
        return None;
    }
    if !value.is_ascii() {
        return None;
    }
    Some(matcher)
}

fn create_ascii_search_snippet(value: &str, comparable_terms: &[String], matcher: &Regex) -> Vec<SearchSnippetPart> {
    let bytes = value.as_bytes();
    let first_match = matcher.find_iter(value).map(|found| found.start()).find(|&index| is_ascii_token_start(bytes, index));
    let Some(first_match) = first_match else {
        let tokens = next_ascii_tokens(bytes, 0, 25);
        let shown = &tokens[..tokens.len().min(24)];
        return format_search_snippet(value, &highlight_ascii(value, shown, comparable_terms), true, tokens.len() <= 24);
    };
    let Some(matched) = next_ascii_token(bytes, first_match) else {
        return vec![SearchSnippetPart { text: value.to_owned(), highlighted: false }];
    };
    let mut previous = Vec::new();
    let mut cursor = matched.start;
    while previous.len() < 24 {
        let Some(token) = previous_ascii_token(bytes, cursor) else { break };
        cursor = token.start;
        previous.push(token);
    }
    let following = next_ascii_tokens(bytes, matched.end, 24);
    let selected_following_count = following.len().min(17);
    let selected_prior_count = (23 - selected_following_count).min(previous.len());
    let mut selected: Vec<SnippetToken> = previous[..selected_prior_count].iter().rev().copied().collect();
    selected.push(matched);
    selected.extend(following.iter().take(23 - selected_prior_count).copied());
    let selected_following = selected.len() - selected_prior_count - 1;
    format_search_snippet(
        value,
        &highlight_ascii(value, &selected, comparable_terms),
        previous.len() <= selected_prior_count,
        following.len() <= selected_following,
    )
}

fn is_ascii_token_initial(code: u8) -> bool {
    code.is_ascii_alphanumeric()
}

fn is_ascii_token_continuation(code: u8) -> bool {
    code == b'_' || is_ascii_token_initial(code)
}

fn is_ascii_token_start(bytes: &[u8], index: usize) -> bool {
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'_' {
        cursor -= 1;
    }
    cursor == 0 || !is_ascii_token_initial(bytes[cursor - 1])
}

fn next_ascii_tokens(bytes: &[u8], from: usize, limit: usize) -> Vec<SnippetToken> {
    let mut tokens = Vec::new();
    let mut cursor = from;
    while tokens.len() < limit {
        let Some(token) = next_ascii_token(bytes, cursor) else { break };
        cursor = token.end;
        tokens.push(token);
    }
    tokens
}

fn next_ascii_token(bytes: &[u8], from: usize) -> Option<SnippetToken> {
    let mut start = from;
    while start < bytes.len() && !is_ascii_token_initial(bytes[start]) {
        start += 1;
    }
    if start >= bytes.len() {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ascii_token_continuation(bytes[end]) {
        end += 1;
    }
    Some(SnippetToken { start, end, highlighted: false })
}

fn previous_ascii_token(bytes: &[u8], before: usize) -> Option<SnippetToken> {
    let mut end = before;
    while end > 0 {
        let mut cursor = end as isize - 1;
        while cursor >= 0 && !is_ascii_token_continuation(bytes[cursor as usize]) {
            cursor -= 1;
        }
        if cursor < 0 {
            return None;
        }
        let token_end = cursor as usize + 1;
        while cursor >= 0 && is_ascii_token_continuation(bytes[cursor as usize]) {
            cursor -= 1;
        }
        let run_start = (cursor + 1) as usize;
        let mut start = run_start;
        while start < token_end && !is_ascii_token_initial(bytes[start]) {
            start += 1;
        }
        if start < token_end {
            return Some(SnippetToken { start, end: token_end, highlighted: false });
        }
        end = run_start;
    }
    None
}

fn highlight_ascii(value: &str, tokens: &[SnippetToken], comparable_terms: &[String]) -> Vec<SnippetToken> {
    tokens
        .iter()
        .map(|token| {
            let lower = value[token.start..token.end].to_ascii_lowercase();
            SnippetToken { highlighted: comparable_terms.iter().any(|term| lower.starts_with(term.as_str())), ..*token }
        })
        .collect()
}

fn format_search_snippet(
    value: &str,
    tokens: &[SnippetToken],
    starts_at_value_start: bool,
    ends_at_value_end: bool,
) -> Vec<SearchSnippetPart> {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return vec![SearchSnippetPart { text: value.to_owned(), highlighted: false }];
    };
    let start = if starts_at_value_start { 0 } else { first.start };
    let end = if ends_at_value_end { value.len() } else { last.end };
    let mut parts: Vec<SearchSnippetPart> = Vec::new();
    let mut append = |text: &str, highlighted: bool| {
        if text.is_empty() {
            return;
        }
        match parts.last_mut() {
            Some(previous) if previous.highlighted == highlighted => previous.text.push_str(text),
            _ => parts.push(SearchSnippetPart { text: text.to_owned(), highlighted }),
        }
    };
    if start > 0 {
        append("… ", false);
    }
    let mut cursor = start;
    for token in tokens {
        append(&value[cursor..token.start], false);
        append(&value[token.start..token.end], token.highlighted);
        cursor = token.end;
    }
    append(&value[cursor..end], false);
    if end < value.len() {
        append(" …", false);
    }
    if parts.is_empty() {
        vec![SearchSnippetPart { text: value.to_owned(), highlighted: false }]
    } else {
        parts
    }
}

/// `sr1_` ids: each event seq encrypted under the profile's own key, so results
/// are distinguishable without exposing where they came from.
pub(crate) fn encode_search_result_ids(key: &[u8; 32], event_seqs: &[i64]) -> Vec<String> {
    let cipher = Aes256::new(GenericArray::from_slice(key));
    event_seqs
        .iter()
        .map(|&seq| {
            let mut block = [0u8; 16];
            block[0] = 1;
            block[8..].copy_from_slice(&(seq as u64).to_be_bytes());
            let mut block = GenericArray::from(block);
            cipher.encrypt_block(&mut block);
            format!("sr1_{}", URL_SAFE_NO_PAD.encode(block))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SearchCursor {
    #[serde(rename = "snapshotId")]
    pub snapshot_id: String,
    pub position: i64,
}

pub(crate) fn encode_cursor(cursor: &SearchCursor) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(cursor).expect("cursor serializes"))
}

/// A malformed cursor reads as a fresh search.
pub(crate) fn decode_cursor(cursor: Option<&str>) -> Option<SearchCursor> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor?.trim_end_matches('=')).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let snapshot_id = value.get("snapshotId")?.as_str().filter(|id| !id.is_empty())?;
    let position = value.get("position")?.as_f64()?;
    if position.fract() != 0.0 || !(1.0..=9_007_199_254_740_991.0).contains(&position) {
        return None;
    }
    Some(SearchCursor { snapshot_id: snapshot_id.to_owned(), position: position as i64 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(parts: &[SearchSnippetPart]) -> Vec<(String, bool)> {
        parts.iter().map(|part| (part.text.clone(), part.highlighted)).collect()
    }

    #[test]
    fn returns_structured_plain_text_highlights_without_adding_html() {
        let parts = create_search_snippet("Use <b>alpha</b> carefully", &["alpha".into()]);
        assert_eq!(
            text(&parts),
            vec![("Use <b>".into(), false), ("alpha".into(), true), ("</b> carefully".into(), false)]
        );
    }

    #[test]
    fn highlights_prefix_and_diacritic_insensitive_matches() {
        let parts = create_search_snippet("Ünïcode café rocks", &search_terms("cafe uni"));
        let highlighted: Vec<String> = parts.into_iter().filter(|part| part.highlighted).map(|part| part.text).collect();
        assert_eq!(highlighted, vec!["Ünïcode".to_string(), "café".to_string()]);
    }

    #[test]
    fn cuts_long_text_around_the_first_match() {
        let long = format!("{} needle {}", "word ".repeat(2_000), "tail ".repeat(50));
        let parts = create_search_snippet(&long, &["needle".into()]);
        let joined: String = parts.iter().map(|part| part.text.as_str()).collect();
        assert!(joined.starts_with("… "));
        assert!(joined.ends_with(" …"));
        assert!(parts.iter().any(|part| part.highlighted && part.text == "needle"));
    }

    #[test]
    fn terms_are_unique_and_normalized_and_punctuation_only_is_empty() {
        assert_eq!(search_terms("Foo foo BAR"), vec!["foo".to_string(), "bar".to_string()]);
        assert!(search_terms("!!! ---").is_empty());
        assert_eq!(to_fts_query(&["a".into(), "b".into()]), "(\"a\" OR \"a\"*) AND (\"b\" OR \"b\"*)");
    }

    #[test]
    fn bounds_long_output_to_head_and_tail() {
        let long = "x".repeat(20_000);
        let bounded = bounded_search_text(&long);
        assert_eq!(bounded.chars().count(), 12 * 1024 + 4 * 1024 + 3);
        assert_eq!(bounded_search_text("short"), "short");
    }

    #[test]
    fn result_ids_are_stable_per_key_and_distinct_per_seq() {
        let key = [7u8; 32];
        let ids = encode_search_result_ids(&key, &[1, 2, u32::MAX as i64 + 5]);
        assert_eq!(ids, encode_search_result_ids(&key, &[1, 2, u32::MAX as i64 + 5]));
        assert!(ids.iter().all(|id| id.starts_with("sr1_") && id.len() == 26));
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[0], encode_search_result_ids(&[8u8; 32], &[1])[0]);
    }

    #[test]
    fn cursors_round_trip_and_malformed_ones_read_as_none() {
        let cursor = SearchCursor { snapshot_id: "s".into(), position: 3 };
        assert_eq!(decode_cursor(Some(&encode_cursor(&cursor))), Some(cursor));
        assert_eq!(decode_cursor(Some("garbage")), None);
        assert_eq!(decode_cursor(None), None);
    }
}
