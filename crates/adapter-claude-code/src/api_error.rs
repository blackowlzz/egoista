//! Claude Code reports a request the Anthropic API refused as `API Error: <status> <body>`,
//! the body being the API's raw JSON, sometimes with a hint of the CLI's after it
//! (`... · Please run /login`). The chat shows a sentence in its place: what happened and,
//! where waiting helps, to try again later. Any other text is returned as it came.
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

static API_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^API Error: ([0-9]{3})\b\s*(.*)$").expect("static regex"));

/// A run refused because the account is signed out or its sign-in ran out. There is no
/// /login here; the way back in is the agent's Sign in.
static SIGNED_OUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)/login\b|^API Error: 401\b").expect("static regex"));

pub const SIGNED_OUT_TEXT: &str = "Claude Code is signed out. Sign in again in Settings › Agents.";

fn first_line(text: &str) -> &str {
    text.trim().split('\n').next().unwrap_or("").trim()
}

/// Whether an error text says the account is signed out, by its first line.
pub fn signed_out_error(text: &str) -> bool {
    SIGNED_OUT.is_match(first_line(text))
}

pub fn readable_api_error(text: &str) -> String {
    if signed_out_error(text) {
        return SIGNED_OUT_TEXT.to_string();
    }
    let Some(captures) = API_ERROR.captures(text.trim()) else {
        return text.to_string();
    };
    let status: u32 = captures[1].parse().unwrap_or(0);
    let said = api_message(captures.get(2).map_or("", |m| m.as_str()));
    // A rate limit has more than one cause: the API's own words say which.
    if status == 429 {
        return match said {
            Some(said) => format!("Claude's rate limit was reached: {} Try again in a few minutes.", ended(&said)),
            None => "Claude's rate limit was reached. Try again in a few minutes.".to_string(),
        };
    }
    if status == 529 {
        return "Claude is overloaded right now. Try again in a few minutes.".to_string();
    }
    if status >= 500 {
        return format!("Claude's servers had a problem (error {status}). Try again in a few minutes.");
    }
    // A refused request: waiting does not help, and the API's own message says what does.
    match said {
        Some(said) => format!("Claude refused the request: {said}"),
        None => format!("Claude refused the request (error {status})."),
    }
}

/// The API's own message in an error body, with any hint the CLI put after the JSON, or
/// the body when it is plain text. Only the first line counts.
fn api_message(body: &str) -> Option<String> {
    let line = first_line(body);
    if line.is_empty() {
        return None;
    }
    if !line.starts_with('{') {
        return Some(ended(line));
    }
    let end = line.rfind('}')?;
    let parsed: Value = serde_json::from_str(&line[..=end]).ok()?;
    let message = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .filter(|m| !m.is_null())
        .or_else(|| parsed.get("message"));
    let hint = line[end + 1..].trim_start_matches(|c: char| c.is_whitespace() || "·:–-".contains(c)).trim();
    let message = message.and_then(Value::as_str).map(str::trim).unwrap_or("");
    let words: Vec<String> = [message, hint].into_iter().filter(|w| !w.is_empty()).map(ended).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// Words that end as a sentence does.
fn ended(words: &str) -> String {
    if words.ends_with(['.', '!', '?']) { words.to_string() } else { format!("{words}.") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_sign_in_error_from_any_other() {
        assert!(signed_out_error("Invalid API key · Please run /login"));
        assert!(signed_out_error(r#"API Error: 401 {"type":"error"}"#));
        assert!(!signed_out_error(r#"API Error: 529 {"type":"error","error":{"type":"overloaded_error"}}"#));
        assert!(!signed_out_error("Claude Code ended the turn without an answer."));
    }

    #[test]
    fn says_an_api_error_in_a_sentence() {
        let cases = [
            (
                r#"API Error: 429 {"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your rate limit."}}"#,
                "Claude's rate limit was reached: This request would exceed your rate limit. Try again in a few minutes.",
            ),
            (
                r#"API Error: 429 {"type":"error","error":{"type":"rate_limit_error"}}"#,
                "Claude's rate limit was reached. Try again in a few minutes.",
            ),
            ("API Error: 529 overloaded", "Claude is overloaded right now. Try again in a few minutes."),
            (
                r#"API Error: 500 {"type":"error","error":{"type":"api_error"}}"#,
                "Claude's servers had a problem (error 500). Try again in a few minutes.",
            ),
            (
                r#"API Error: 400 {"type":"error","error":{"type":"invalid_request_error","message":"Prompt is too long"}} · Run /compact first"#,
                "Claude refused the request: Prompt is too long. Run /compact first.",
            ),
            (
                "API Error: 400 {\"type\":\"error\",\"error\":{\"message\":\"First\"}}\nAPI Error: 400 {\"type\":\"error\",\"error\":{\"message\":\"Second\"}}",
                "Claude refused the request: First.",
            ),
            ("API Error: 413 Request too large", "Claude refused the request: Request too large."),
            (r#"API Error: 403 {"type":"error","error":{"type":"permission_error"}}"#, "Claude refused the request (error 403)."),
            (r#"API Error: 401 {"type":"error","#, SIGNED_OUT_TEXT),
            ("Invalid API key · Please run /login", SIGNED_OUT_TEXT),
        ];
        for (raw, sentence) in cases {
            assert_eq!(readable_api_error(raw), sentence, "{raw}");
        }
    }

    #[test]
    fn leaves_other_text_as_it_came() {
        for text in [
            "API Error: Request was aborted.",
            "Prompt is too long",
            "The answer, which mentions API Error: 429 in passing.",
            "",
        ] {
            assert_eq!(readable_api_error(text), text);
        }
    }
}
