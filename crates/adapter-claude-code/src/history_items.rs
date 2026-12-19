//! Claude Code's saved rows (`projects/<folder>/<session>.jsonl`) as typed [`Item`]s.
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use egoista_contracts as c;
use regex::Regex;
use serde_json::{Map, Value};

use crate::api_error::readable_api_error;
use crate::attached_files::split_attached_file_paths;
use crate::events::{new_item, tool_use_item_fields, written_over};

pub type SavedRecord = Map<String, Value>;
pub type Block<'a> = Cow<'a, SavedRecord>;

static EMPTY: LazyLock<SavedRecord> = LazyLock::new(Map::new);

/// `value` as a record, or an empty one when it is anything else.
pub fn object(value: Option<&Value>) -> &SavedRecord {
    value.and_then(Value::as_object).unwrap_or(&EMPTY)
}

pub fn string(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// JavaScript truthiness of a saved field.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `String(value)` as JavaScript spells a saved scalar.
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub fn content_blocks(row: &SavedRecord) -> Vec<Block<'_>> {
    match object(row.get("message")).get("content") {
        Some(Value::String(text)) => {
            let mut block = Map::new();
            block.insert("type".into(), "text".into());
            block.insert("text".into(), Value::String(text.clone()));
            vec![Cow::Owned(block)]
        }
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| match b {
                Value::Object(o) => Cow::Borrowed(o),
                _ => Cow::Owned(Map::new()),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn type_is(record: &SavedRecord, expected: &str) -> bool {
    string(record.get("type")) == Some(expected)
}

/// Claude Code saves a Stop as a user row holding only one of these texts, and shows that row
/// as a notice on the interrupted turn rather than as a prompt.
const INTERRUPT_MARKERS: [&str; 2] = ["[Request interrupted by user]", "[Request interrupted by user for tool use]"];

pub fn is_interrupt_marker(row: &SavedRecord) -> bool {
    let blocks = content_blocks(row);
    let mut rest = blocks.iter().filter(|b| !type_is(b, "tool_result")).peekable();
    type_is(row, "user")
        && rest.peek().is_some()
        && rest.all(|b| type_is(b, "text") && INTERRUPT_MARKERS.contains(&string(b.get("text")).unwrap_or("")))
}

fn tag_regex(tag: &str) -> Regex {
    Regex::new(&format!(r"(?s)<{tag}>(.*?)</{tag}>")).expect("static regex")
}

static COMMAND_TAGS: LazyLock<[(&str, Regex); 3]> =
    LazyLock::new(|| ["command-name", "command-message", "command-args"].map(|t| (t, tag_regex(t))));
/// What a local command printed, saved as a user row of its own after the command.
static COMMAND_OUTPUT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    ["local-command-stdout", "local-command-stderr", "command-stdout", "command-stderr"]
        .map(|t| Regex::new(&format!(r"(?s)^\s*<{t}>(.*)</{t}>\s*$")).expect("static regex"))
        .to_vec()
});
static LEADING_REMINDERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*(?:<system-reminder>.*?</system-reminder>\s*)+").expect("static regex"));

/// The only text of a user row, or `None` when it holds anything else.
fn sole_text(row: &SavedRecord) -> Option<String> {
    if !type_is(row, "user") {
        return None;
    }
    let blocks = content_blocks(row);
    match blocks.as_slice() {
        [block] if type_is(block, "text") => string(block.get("text")).map(str::to_string),
        _ => None,
    }
}

/// `/name args` for a saved slash-command row: what the user typed and the app sent. Claude
/// Code saves the command as tags (`<command-name>`, `<command-message>`, `<command-args>`).
pub fn slash_command_prompt(row: &SavedRecord) -> Option<String> {
    let text = sole_text(row)?;
    if !text.trim_start().starts_with("<command-") {
        return None;
    }
    let mut values: HashMap<&str, String> = HashMap::new();
    let mut rest = text;
    // The row must be these tags and nothing else, so a prompt that only quotes one stays text.
    for (tag, regex) in COMMAND_TAGS.iter() {
        if let Some(last) = regex.captures_iter(&rest).last() {
            values.insert(tag, last[1].to_string());
        }
        rest = regex.replace_all(&rest, "").into_owned();
    }
    let name = values.get("command-name")?.trim().to_string();
    if !rest.trim().is_empty() || name.is_empty() {
        return None;
    }
    let command = if name.starts_with('/') { name } else { format!("/{name}") };
    let args = values.get("command-args").map(|a| a.trim().to_string()).unwrap_or_default();
    Some(if args.is_empty() { command } else { format!("{command} {args}") })
}

/// What a local command printed, from a row Claude Code saved after the command.
pub fn slash_command_output(row: &SavedRecord) -> Option<String> {
    let text = sole_text(row)?;
    COMMAND_OUTPUT.iter().find_map(|re| re.captures(&text).map(|c| c[1].to_string()))
}

/// A prompt's text blocks joined as the user wrote them: reminders a client put in front of a
/// block are left out, and so is a block that held nothing else. A prompt of only reminders
/// keeps them, so it does not turn into an empty message.
pub fn prompt_text(parts: &[String], separator: &str) -> String {
    let written: Vec<String> = parts
        .iter()
        .map(|part| LEADING_REMINDERS.replace(part, "").into_owned())
        .enumerate()
        .filter(|(index, part)| !part.is_empty() || parts[*index].is_empty())
        .map(|(_, part)| part)
        .collect();
    if written.concat().trim().is_empty() { parts.join(separator) } else { written.join(separator) }
}

pub fn is_prompt(row: &SavedRecord) -> bool {
    type_is(row, "user")
        && !truthy(row.get("isMeta"))
        && !truthy(row.get("isCompactSummary"))
        && content_blocks(row).iter().any(|b| !type_is(b, "tool_result"))
        && !is_interrupt_marker(row)
        && slash_command_output(row).is_none()
}

fn attachment(block: &SavedRecord) -> Option<String> {
    let source = object(block.get("source"));
    let file_path = string(block.get("file_path"))
        .or_else(|| string(block.get("path")))
        .or_else(|| string(source.get("path")));
    if let Some(path) = file_path.filter(|p| !p.is_empty()) {
        return Some(path.to_string());
    }
    match string(source.get("type")) {
        Some("url") => string(source.get("url")).map(str::to_string),
        Some("base64") => {
            let data = string(source.get("data"))?;
            let media_type = string(source.get("media_type")).unwrap_or("application/octet-stream");
            Some(format!("data:{media_type};base64,{data}"))
        }
        _ => None,
    }
}

fn block_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part {
                Value::String(s) => s.clone(),
                other => {
                    let block = object(Some(other));
                    match string(block.get("text")) {
                        Some(text) => text.to_string(),
                        None if attachment(block).is_some() => String::new(),
                        None => pretty(block),
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None | Some(Value::Null) => String::new(),
        Some(other) => pretty(other),
    }
}

fn base_item(turn_id: &str, at: f64, id: String, type_: c::ItemType) -> c::Item {
    new_item(id, turn_id, type_, c::ItemStatus::Completed, at)
}

/// Keep each tool's result on its own typed item, including failed command output.
pub fn history_items(row: &SavedRecord, turn_id: &str, at: f64, tools: &mut HashMap<String, c::Item>) -> Vec<c::Item> {
    let blocks = content_blocks(row);
    let row_id = js_string(row.get("uuid"));
    let is_user = type_is(row, "user");
    let mut items = Vec::new();
    if is_user && is_prompt(row) {
        let command = slash_command_prompt(row);
        // A file that is no image went as a path at the end of the text; it is an attachment
        // again here, so the prompt reads as it was written.
        let (text, files) = match command {
            Some(command) => (command, Vec::new()),
            None => {
                let parts: Vec<String> = blocks
                    .iter()
                    .filter(|b| !type_is(b, "tool_result") && attachment(b).is_none())
                    .map(|b| string(b.get("text")).map_or_else(|| Value::Object((**b).clone()).to_string(), str::to_string))
                    .collect();
                let split = split_attached_file_paths(&prompt_text(&parts, "\n"));
                (split.text, split.files)
            }
        };
        let mut item = base_item(turn_id, at, row_id.clone(), c::ItemType::Message);
        item.role = Some(c::ItemRole::User);
        item.text = Some(text);
        item.attachments = blocks.iter().filter_map(|b| attachment(b)).chain(files).collect();
        items.push(item);
    }
    // The CLI shows a local command's output as assistant-style text, never as a prompt.
    if let Some(output) = slash_command_output(row).map(|o| o.trim().to_string()).filter(|o| !o.is_empty()) {
        let mut item = base_item(turn_id, at, row_id.clone(), c::ItemType::Message);
        item.role = Some(c::ItemRole::Assistant);
        item.text = Some(output);
        items.push(item);
    }
    for (index, block) in blocks.iter().enumerate() {
        let kind = string(block.get("type")).unwrap_or("");
        if is_user && kind != "tool_result" {
            continue;
        }
        let mut item = base_item(turn_id, at, format!("{row_id}:{index}"), c::ItemType::Unknown);
        match kind {
            "text" => {
                let api_error = truthy(row.get("isApiErrorMessage"));
                let text = string(block.get("text")).unwrap_or("");
                item.type_ = if api_error { c::ItemType::Error } else { c::ItemType::Message };
                item.role = Some(c::ItemRole::Assistant);
                item.text = Some(if api_error { readable_api_error(text) } else { text.to_string() });
            }
            "thinking" | "redacted_thinking" => {
                item.type_ = c::ItemType::Reasoning;
                item.text = Some(
                    string(block.get("thinking")).unwrap_or("Thinking is not available in this saved conversation.").to_string(),
                );
            }
            "tool_use" | "server_tool_use" => {
                item.status = c::ItemStatus::Started;
                let name = string(block.get("name")).unwrap_or("tool");
                tool_use_item_fields(name, object(block.get("input"))).apply(&mut item);
                if let Some(id) = string(block.get("id")).filter(|i| !i.is_empty()) {
                    tools.insert(id.to_string(), item.clone());
                }
            }
            _ if kind == "tool_result" || kind.ends_with("_tool_result") => {
                let tool_use_id = string(block.get("tool_use_id")).unwrap_or("");
                let call = tools.get(tool_use_id).cloned();
                let result = object(row.get("toolUseResult"));
                let number = |key: &str| result.get(key).and_then(Value::as_f64);
                let exit_code = number("exitCode").or_else(|| number("code"));
                let text = block_text(block.get("content"));
                // The transcript never shows a tool's attachments, and the live item carries
                // none. An inline image here was only stored and sent on every open.
                let attachments: Vec<String> = match block.get("content") {
                    Some(Value::Array(parts)) => {
                        parts.iter().filter_map(|p| attachment(object(Some(p)))).filter(|r| !r.starts_with("data:")).collect()
                    }
                    _ => Vec::new(),
                };
                let failed = truthy(block.get("is_error"));
                // A finished edit keeps its diff alone, as the live item does.
                let edited = call.as_ref().is_some_and(|c| c.type_ == c::ItemType::FileChange) && !failed;
                // A plan keeps what its call carried: the result only says whether plan mode ended.
                let planned = call.as_ref().is_some_and(|c| c.type_ == c::ItemType::Plan);
                let had_call = call.is_some();
                if let Some(call) = call.clone() {
                    let (id, turn, created) = (call.id.clone(), call.turn_id.clone(), call.created_at);
                    item = call;
                    item.id = id;
                    item.turn_id = turn;
                    item.created_at = created;
                } else {
                    item.type_ = c::ItemType::ToolCall;
                }
                item.status = if failed && !planned { c::ItemStatus::Failed } else { c::ItemStatus::Completed };
                if !(edited || planned) {
                    item.text = Some(match item.text.as_deref().filter(|t| !t.is_empty()) {
                        Some(call_text) => format!("{call_text}\n\n{text}"),
                        None => text.clone(),
                    });
                }
                if !attachments.is_empty() {
                    item.attachments = attachments;
                }
                if let Some(code) = exit_code {
                    item.exit_code = Some(code);
                }
                if let Some(ms) = number("durationMs") {
                    item.duration_ms = Some(ms);
                }
                // A Write over a file that was there reads as a change, as it does live.
                if edited {
                    item = written_over(item, &text, row.get("toolUseResult"));
                }
                if had_call {
                    tools.insert(tool_use_id.to_string(), item.clone());
                }
            }
            _ => match attachment(block) {
                Some(reference) => {
                    item.type_ = c::ItemType::Message;
                    item.role = Some(c::ItemRole::Assistant);
                    item.attachments = vec![reference];
                }
                None => item.text = Some(pretty(&**block)),
            },
        }
        items.push(item);
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(value: Value) -> SavedRecord {
        value.as_object().cloned().unwrap()
    }

    fn user(content: Value) -> SavedRecord {
        row(json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": content}}))
    }

    #[test]
    fn shows_a_saved_slash_command_as_the_prompt_the_user_sent() {
        let tags = user(json!("<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args> the diff </command-args>"));
        assert_eq!(slash_command_prompt(&tags).as_deref(), Some("/review the diff"));
        let bare = user(json!("<command-name>init</command-name>"));
        assert_eq!(slash_command_prompt(&bare).as_deref(), Some("/init"));
        // A prompt that only quotes a tag stays text.
        let quoted = user(json!("<command-name>x</command-name> and more words"));
        assert_eq!(slash_command_prompt(&quoted), None);
        let output = user(json!("<local-command-stdout>done</local-command-stdout>"));
        assert_eq!(slash_command_output(&output).as_deref(), Some("done"));
        assert!(!is_prompt(&output));
        let mut tools = HashMap::new();
        let items = history_items(&output, "t", 1.0, &mut tools);
        assert_eq!((items.len(), items[0].role, items[0].text.as_deref()), (1, Some(c::ItemRole::Assistant), Some("done")));
    }

    #[test]
    fn leaves_out_reminders_a_client_put_ahead_of_a_prompt() {
        let parts = ["<system-reminder>scratch</system-reminder>".to_string(), "<system-reminder>a</system-reminder>\nfix it".to_string()];
        assert_eq!(prompt_text(&parts, "\n"), "fix it");
        let only = ["<system-reminder>scratch</system-reminder>".to_string()];
        assert_eq!(prompt_text(&only, "\n"), only[0]);
    }

    #[test]
    fn ends_nothing_on_a_stop_marker_and_reads_it_as_no_prompt() {
        let stop = user(json!([{"type": "text", "text": "[Request interrupted by user]"}]));
        assert!(is_interrupt_marker(&stop) && !is_prompt(&stop));
        assert!(is_prompt(&user(json!("hello"))));
    }

    #[test]
    fn keeps_tool_identity_when_a_result_arrives() {
        let mut tools = HashMap::new();
        let call = row(json!({"type": "assistant", "uuid": "a1", "message": {"content": [
            {"type": "tool_use", "id": "tool-1", "name": "Bash", "input": {"command": "ls"}}]}}));
        let started = history_items(&call, "turn", 5.0, &mut tools);
        assert_eq!((started[0].type_, started[0].status), (c::ItemType::Command, c::ItemStatus::Started));
        let result = row(json!({"type": "user", "uuid": "u2", "toolUseResult": {"exitCode": 2, "durationMs": 7},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tool-1", "is_error": true, "content": "boom"}]}}));
        let done = history_items(&result, "turn", 6.0, &mut tools);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, "a1:0");
        assert_eq!((done[0].status, done[0].exit_code, done[0].duration_ms), (c::ItemStatus::Failed, Some(2.0), Some(7.0)));
        assert_eq!(done[0].command.as_deref(), Some("ls"));
    }

    #[test]
    fn keeps_only_the_diff_on_a_finished_edit_and_reads_a_write_over_a_file_as_a_change() {
        let mut tools = HashMap::new();
        let call = row(json!({"type": "assistant", "uuid": "a1", "message": {"content": [
            {"type": "tool_use", "id": "w", "name": "Write", "input": {"file_path": "/r/a.txt", "content": "x\ny"}}]}}));
        let started = history_items(&call, "turn", 5.0, &mut tools);
        assert_eq!((started[0].lines_added, started[0].lines_removed), (Some(2.0), Some(0.0)));
        assert!(started[0].text.as_deref().unwrap().contains("\n--- /dev/null\n"));
        let result = row(json!({"type": "user", "uuid": "u2", "toolUseResult": {"type": "update"},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "w", "content": "The file /r/a.txt has been updated successfully."}]}}));
        let done = history_items(&result, "turn", 6.0, &mut tools);
        let text = done[0].text.as_deref().unwrap();
        assert!(text.contains("\n--- a//r/a.txt\n") && !text.contains("updated successfully"));
    }

    #[test]
    fn a_plan_keeps_what_its_call_carried() {
        let mut tools = HashMap::new();
        let call = row(json!({"type": "assistant", "uuid": "a1", "message": {"content": [
            {"type": "tool_use", "id": "p", "name": "ExitPlanMode", "input": {"plan": "1. do it"}}]}}));
        history_items(&call, "turn", 5.0, &mut tools);
        let result = row(json!({"type": "user", "uuid": "u2", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "p", "is_error": true, "content": "User rejected"}]}}));
        let done = history_items(&result, "turn", 6.0, &mut tools);
        assert_eq!((done[0].type_, done[0].status, done[0].text.as_deref()), (c::ItemType::Plan, c::ItemStatus::Completed, Some("1. do it")));
    }

    #[test]
    fn reads_a_prompt_with_a_file_back_as_its_words_and_the_file() {
        let sent = crate::attached_files::with_attached_file_paths("Look", &["/work/n.md".to_string()]);
        let items = history_items(&user(json!([{"type": "text", "text": sent}])), "t", 1.0, &mut HashMap::new());
        assert_eq!((items[0].text.as_deref(), items[0].attachments.clone()), (Some("Look"), vec!["/work/n.md".to_string()]));
    }
}
