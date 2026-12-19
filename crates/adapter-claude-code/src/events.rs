//! Claude Code stream-json envelope to domain events (port of `events.ts`).
//!
//! Typed by hand from observed output rather than from a published schema, so every field is
//! optional and anything unrecognised is skipped. The envelope stays a [`Value`]: only the
//! non-streamed `assistant`/`user` messages pass here, once per message, not per delta.
use std::{collections::HashMap, sync::LazyLock};

use egoista_contracts as c;
use regex::Regex;
use serde_json::{Map, Value, json};

/// Tools whose call is really a shell command, so it reads as one.
pub const SHELL_TOOLS: &[&str] = &["Bash", "PowerShell"];
/// Tools that write to disk.
pub const EDIT_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write", "NotebookEdit"];
/// The call that ends plan mode, carrying the plan.
pub const PLAN_TOOL: &str = "ExitPlanMode";

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// A bare item; callers set what they need.
pub fn new_item(id: String, turn_id: &str, type_: c::ItemType, status: c::ItemStatus, created_at: f64) -> c::Item {
    c::Item {
        attachments: vec![],
        command: None,
        created_at,
        duration_ms: None,
        exit_code: None,
        id,
        lines_added: None,
        lines_removed: None,
        notice: None,
        path: None,
        phase: None,
        role: None,
        status,
        subagent: None,
        text: None,
        turn_id: turn_id.to_owned(),
        type_,
    }
}

/// What a `tool_use` block contributes to its item.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolFields {
    Command { command: String },
    FileChange { path: String, text: Option<String>, lines_added: Option<f64>, lines_removed: Option<f64> },
    Plan { text: String },
    ToolCall { text: String },
}

impl ToolFields {
    pub fn apply(self, item: &mut c::Item) {
        match self {
            Self::Command { command } => {
                item.type_ = c::ItemType::Command;
                item.command = Some(command);
            }
            Self::FileChange { path, text, lines_added, lines_removed } => {
                item.type_ = c::ItemType::FileChange;
                item.path = Some(path);
                item.text = text;
                item.lines_added = lines_added;
                item.lines_removed = lines_removed;
            }
            Self::Plan { text } => {
                item.type_ = c::ItemType::Plan;
                item.text = Some(text);
            }
            Self::ToolCall { text } => {
                item.type_ = c::ItemType::ToolCall;
                item.text = Some(text);
            }
        }
    }
}

fn js_string(v: Option<&Value>, fallback: &str) -> String {
    match v {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Shell tools read as a command, edit tools as a file change carrying the edit as a unified
/// diff, everything else as a tool call whose text names the tool on the first line and
/// carries its input as one JSON line.
pub fn tool_use_item_fields(name: &str, input: &Map<String, Value>) -> ToolFields {
    // Plan mode hands its plan over as this call's input (claude 2.1.332); streamed, the call
    // starts with no input yet, and the full message carries the plan.
    if name == PLAN_TOOL {
        return ToolFields::Plan { text: input.get("plan").and_then(Value::as_str).unwrap_or_default().to_owned() };
    }
    if SHELL_TOOLS.contains(&name) {
        return ToolFields::Command { command: js_string(input.get("command"), name) };
    }
    if EDIT_TOOLS.contains(&name) {
        let path = js_string(input.get("file_path").filter(|v| !v.is_null()).or_else(|| input.get("notebook_path")), "");
        return match edit_diff(name, &path, input) {
            Some(diff) => {
                let added = diff.split('\n').filter(|l| l.starts_with('+') && !l.starts_with("+++ ")).count();
                let removed = diff.split('\n').filter(|l| l.starts_with('-') && !l.starts_with("--- ")).count();
                ToolFields::FileChange { path, text: Some(diff), lines_added: Some(added as f64), lines_removed: Some(removed as f64) }
            }
            None => ToolFields::FileChange { path, text: None, lines_added: None, lines_removed: None },
        };
    }
    if input.is_empty() {
        return ToolFields::ToolCall { text: name.to_owned() };
    }
    ToolFields::ToolCall { text: format!("{name}\n{}", Value::Object(input.clone())) }
}

fn lines(value: Option<&Value>) -> Vec<String> {
    match value.and_then(Value::as_str) {
        Some(s) => s.strip_suffix('\n').unwrap_or(s).split('\n').map(String::from).collect(),
        None => vec![],
    }
}

/// The edit tools describe a change as strings; the transcript wants a diff.
fn edit_diff(name: &str, path: &str, input: &Map<String, Value>) -> Option<String> {
    let mut hunks: Vec<(Vec<String>, Vec<String>)> = vec![];
    match name {
        "Write" => hunks.push((vec![], lines(input.get("content")))),
        "Edit" => hunks.push((lines(input.get("old_string")), lines(input.get("new_string")))),
        "MultiEdit" => {
            if let Some(edits) = input.get("edits").and_then(Value::as_array) {
                for e in edits {
                    hunks.push((lines(e.get("old_string")), lines(e.get("new_string"))));
                }
            }
        }
        "NotebookEdit" => {
            let added = if input.get("edit_mode").and_then(Value::as_str) == Some("delete") { vec![] } else { lines(input.get("new_source")) };
            hunks.push((vec![], added));
        }
        _ => {}
    }
    let range = |n: usize| if n > 0 { format!("1,{n}") } else { "0,0".to_owned() };
    let mut body: Vec<String> = vec![];
    for (removed, added) in hunks.iter().filter(|(r, a)| !r.is_empty() || !a.is_empty()) {
        body.push(format!("@@ -{} +{} @@", range(removed.len()), range(added.len())));
        body.extend(removed.iter().map(|l| format!("-{l}")));
        body.extend(added.iter().map(|l| format!("+{l}")));
    }
    if body.is_empty() {
        return None;
    }
    let mut out = vec![
        format!("diff --git a/{path} b/{path}"),
        if name == "Write" { "--- /dev/null".to_owned() } else { format!("--- a/{path}") },
        format!("+++ b/{path}"),
    ];
    out.extend(body);
    Some(out.join("\n"))
}

/// Tool results are sometimes a string, sometimes a content-block array.
pub fn flatten_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|p| match p {
                Value::String(s) => s.as_str(),
                other => other.get("text").and_then(Value::as_str).unwrap_or(""),
            })
            .collect::<String>()
            .trim()
            .to_owned(),
        _ => String::new(),
    }
}

/// A tool call whose result arrived: same item, finished, output attached.
fn completed_call(mut call: c::Item, output: &str, failed: bool) -> c::Item {
    // The plan is what the call carried. Its result only says whether plan mode ended, which a
    // plan turn refuses on purpose so the user decides: the plan stays as it was handed over.
    if call.type_ == c::ItemType::Plan {
        call.status = c::ItemStatus::Completed;
        return call;
    }
    call.status = if failed { c::ItemStatus::Failed } else { c::ItemStatus::Completed };
    match call.type_ {
        c::ItemType::Command => {
            if !output.is_empty() {
                call.text = Some(output.to_owned());
            }
        }
        c::ItemType::FileChange => {
            // The edit itself is the diff already on the item; a success message adds
            // nothing, but an error explains why the file did not change.
            if failed && !output.is_empty() {
                let text = [call.text.as_deref().unwrap_or(""), output].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
                call.text = Some(text);
            }
        }
        _ => {
            if !output.is_empty() {
                call.text = Some(format!("{}\n{output}", call.text.as_deref().unwrap_or("")));
            }
        }
    }
    call
}

const NEW_FILE_HEADER: &str = "\n--- /dev/null\n";

static UPDATED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^The file .+ has been updated successfully").unwrap());

/// A finished Write whose result says it replaced a file that was there: its diff then names
/// the old side as the file, not /dev/null, so the chat does not call it new.
pub fn written_over(mut item: c::Item, output: &str, result: Option<&Value>) -> c::Item {
    let Some(text) = item.text.as_deref().filter(|t| item.type_ == c::ItemType::FileChange && t.contains(NEW_FILE_HEADER)) else {
        return item;
    };
    let Some(path) = item.path.as_deref().filter(|p| !p.is_empty()) else { return item };
    let kind = result.and_then(|r| r.as_object()).and_then(|o| o.get("type"));
    let updated = match kind {
        Some(Value::String(k)) => k == "update",
        Some(_) => false,
        None => UPDATED_RE.is_match(output),
    };
    if !updated {
        return item;
    }
    let text = text.replacen(NEW_FILE_HEADER, &format!("\n--- a/{path}\n"), 1);
    item.text = Some(text);
    item
}

fn assistant_block_id(event: &Value, block: &Value, index: usize, fallback: f64) -> String {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or_default();
    if kind == "tool_use"
        && let Some(id) = block.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return format!("{id}-call");
        }
    let base = event
        .pointer("/message/id")
        .and_then(Value::as_str)
        .or_else(|| event.get("uuid").and_then(Value::as_str))
        .map_or_else(|| fallback.to_string(), String::from);
    format!("{base}-{kind}-{index}")
}

fn block_to_item(block: &Value, id: String, turn_id: &str, at: f64) -> Option<c::Item> {
    let mut item = new_item(id, turn_id, c::ItemType::Message, c::ItemStatus::Completed, at);
    match block.get("type").and_then(Value::as_str)? {
        "text" => {
            let text = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())?;
            item.role = Some(c::ItemRole::Assistant);
            item.text = Some(text.to_owned());
        }
        "thinking" => {
            let text = block.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty())?;
            item.type_ = c::ItemType::Reasoning;
            item.text = Some(text.to_owned());
        }
        "tool_use" => {
            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
            let empty = Map::new();
            let input = block.get("input").and_then(Value::as_object).unwrap_or(&empty);
            tool_use_item_fields(name, input).apply(&mut item);
        }
        _ => return None,
    }
    Some(item)
}

fn completed(item: c::Item) -> c::DomainEvent {
    c::DomainEvent::ItemCompleted { item }
}

/// Translate one envelope into domain events. A single assistant message can carry text,
/// thinking and several tool calls at once.
///
/// `tools` remembers each call by its tool_use id so the result that follows lands on the same
/// item: the call turns from started into completed (or failed) with its output attached.
pub fn to_domain_events(event: &Value, turn_id: &str, mut tools: Option<&mut HashMap<String, c::Item>>) -> Vec<c::DomainEvent> {
    let at = now_ms();
    let kind = event.get("type").and_then(Value::as_str);
    let Some(content) = event.pointer("/message/content").and_then(Value::as_array) else { return vec![] };

    if kind == Some("assistant") {
        let mut out = Vec::with_capacity(content.len());
        for (index, block) in content.iter().enumerate() {
            let id = assistant_block_id(event, block, index, at);
            let Some(item) = block_to_item(block, id, turn_id, at) else { continue };
            let tool_id = block.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            if let (Some("tool_use"), Some(tool_id), Some(tools)) = (block.get("type").and_then(Value::as_str), tool_id, tools.as_deref_mut()) {
                tools.insert(tool_id.to_owned(), item.clone());
                let mut started = item;
                started.status = c::ItemStatus::Started;
                out.push(completed(started));
                continue;
            }
            out.push(completed(item));
        }
        return out;
    }

    if kind == Some("user") {
        // Tool results come back as user messages. They belong to the tool call that produced
        // them, not to a new exchange, so they are not rendered as the user speaking.
        let mut out = vec![];
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let text = flatten_content(block.get("content"));
            let tool_use_id = block.get("tool_use_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
            let call = tool_use_id.and_then(|id| tools.as_deref_mut().and_then(|t| t.remove(id)));
            if let Some(call) = call {
                let done = completed_call(call, &text, failed);
                out.push(completed(if failed { done } else { written_over(done, &text, event.get("tool_use_result")) }));
                continue;
            }
            if text.is_empty() {
                continue;
            }
            let id = format!("{}-result", tool_use_id.map_or_else(|| at.to_string(), String::from));
            let type_ = if failed { c::ItemType::Error } else { c::ItemType::ToolCall };
            let mut item = new_item(id, turn_id, type_, c::ItemStatus::Completed, at);
            item.text = Some(text);
            out.push(completed(item));
        }
        return out;
    }
    vec![]
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// What one request held in context: everything it read, cached or not, plus what it wrote.
pub fn context_tokens(usage: Option<&Value>) -> f64 {
    let Some(u) = usage else { return 0.0 };
    num(u, "input_tokens") + num(u, "cache_read_input_tokens") + num(u, "cache_creation_input_tokens") + num(u, "output_tokens")
}

static MODEL_ID_SUFFIXES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:\[1m\]|-\d{8})+$").unwrap());

/// The context window of `model`, from a result's per-model usage. Keys can carry a `[1m]` or
/// snapshot-date suffix the message's model id lacks, so they are compared without one. A
/// result with a single model needs no match.
pub fn model_context_window(model_usage: Option<&Value>, model: Option<&str>) -> Option<f64> {
    let entries: Vec<(&String, &Value)> = model_usage.and_then(Value::as_object).map(|o| o.iter().collect()).unwrap_or_default();
    let base = model.map(|m| MODEL_ID_SUFFIXES.replace(m, "").into_owned());
    let matches: Vec<_> = match &base {
        Some(b) => entries.iter().filter(|(k, _)| MODEL_ID_SUFFIXES.replace(k, "") == b.as_str()).copied().collect(),
        None => vec![],
    };
    let candidates = if !matches.is_empty() {
        matches
    } else if entries.len() == 1 {
        entries
    } else {
        vec![]
    };
    candidates
        .iter()
        .filter_map(|(_, u)| u.get("contextWindow").and_then(Value::as_f64))
        .filter(|w| *w > 0.0)
        .fold(None, |acc: Option<f64>, w| Some(acc.map_or(w, |a| a.max(w))))
}

/// A context reading of its own: no accounting counters, so session totals never count it.
pub fn context_usage(tokens: f64, context_window: f64, model: Option<&str>) -> c::Usage {
    let mut v = json!({
        "inputTokens": 0, "cachedInputTokens": 0, "outputTokens": 0, "reasoningTokens": 0,
        "totalTokens": tokens, "contextWindow": context_window,
    });
    if let Some(m) = model {
        v["model"] = m.into();
    }
    serde_json::from_value(v).expect("usage shape")
}

/// The accounting counters of a result's `usage` (and `total_cost_usd`).
pub fn to_usage(usage: Option<&Value>, cost_usd: Option<f64>) -> Option<c::Usage> {
    let u = usage.filter(|u| u.is_object())?;
    let (input, output, cached) = (num(u, "input_tokens"), num(u, "output_tokens"), num(u, "cache_read_input_tokens"));
    let mut v = json!({
        "inputTokens": input,
        "cachedInputTokens": cached,
        "outputTokens": output,
        // Claude Code does not report reasoning tokens separately.
        "reasoningTokens": 0,
        "totalTokens": input + output + cached + num(u, "cache_creation_input_tokens"),
        "inputIncludesCached": false,
    });
    if let Some(cost) = cost_usd {
        v["costUsd"] = cost.into();
    }
    serde_json::from_value(v).ok()
}

/// `usage` with the reported model set.
pub fn with_model(mut usage: c::Usage, model: &str) -> c::Usage {
    if let Ok(m) = model.parse() {
        usage.model = Some(m);
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(v: Value) -> Vec<Value> {
        to_domain_events(&v, "t1", None).into_iter().map(|e| serde_json::to_value(e).unwrap()).collect()
    }

    #[test]
    fn text_thinking_and_tools() {
        let out = ev(json!({"type":"assistant","message":{"id":"m1","content":[
            {"type":"thinking","thinking":"hm"},
            {"type":"text","text":"hello"},
            {"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"ls"}},
            {"type":"tool_use","id":"tu2","name":"Read","input":{"file_path":"/a","limit":3}},
            {"type":"text","text":""},
        ]}}));
        assert_eq!(out.len(), 4);
        assert_eq!(out[0]["item"]["id"], "m1-thinking-0");
        assert_eq!(out[0]["item"]["type"], "reasoning");
        assert_eq!(out[1]["item"]["id"], "m1-text-1");
        assert_eq!(out[1]["item"]["role"], "assistant");
        assert_eq!(out[2]["item"]["id"], "tu1-call");
        assert_eq!(out[2]["item"]["command"], "ls");
        assert_eq!(out[3]["item"]["text"], "Read\n{\"file_path\":\"/a\",\"limit\":3}");
    }

    #[test]
    fn tool_result_lands_on_its_call() {
        let mut tools = HashMap::new();
        let started = to_domain_events(
            &json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"tu","name":"Bash","input":{"command":"ls"}}]}}),
            "t",
            Some(&mut tools),
        );
        assert!(matches!(&started[0], c::DomainEvent::ItemCompleted { item } if item.status == c::ItemStatus::Started));
        let done = to_domain_events(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu","content":"a\nb"}]}}),
            "t",
            Some(&mut tools),
        );
        let c::DomainEvent::ItemCompleted { item } = &done[0] else { panic!() };
        assert_eq!((item.id.as_str(), item.status, item.text.as_deref()), ("tu-call", c::ItemStatus::Completed, Some("a\nb")));
        assert!(tools.is_empty());
        // A result with no known call stands alone, an error as an error item.
        let alone = ev(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":[{"type":"text","text":"boom"}],"is_error":true}]}}));
        assert_eq!(alone[0]["item"]["type"], "error");
        assert_eq!(alone[0]["item"]["id"], "x-result");
    }

    #[test]
    fn edits_become_diffs() {
        let f = tool_use_item_fields("Edit", json!({"file_path":"/a.rs","old_string":"x\ny","new_string":"z"}).as_object().unwrap());
        let ToolFields::FileChange { text: Some(t), lines_added, lines_removed, .. } = f else { panic!() };
        assert_eq!(t, "diff --git a//a.rs b//a.rs\n--- a//a.rs\n+++ b//a.rs\n@@ -1,2 +1,1 @@\n-x\n-y\n+z");
        assert_eq!((lines_added, lines_removed), (Some(1.0), Some(2.0)));
        let w = tool_use_item_fields("Write", json!({"file_path":"/n","content":"a\n"}).as_object().unwrap());
        assert!(matches!(w, ToolFields::FileChange { text: Some(t), .. } if t.contains("\n--- /dev/null\n") && t.ends_with("@@ -0,0 +1,1 @@\n+a")));
    }

    #[test]
    fn write_over_existing_file() {
        let mut tools = HashMap::new();
        to_domain_events(
            &json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"w","name":"Write","input":{"file_path":"/f","content":"a"}}]}}),
            "t",
            Some(&mut tools),
        );
        let done = to_domain_events(
            &json!({"type":"user","tool_use_result":{"type":"update"},"message":{"content":[{"type":"tool_result","tool_use_id":"w","content":"The file /f has been updated successfully"}]}}),
            "t",
            Some(&mut tools),
        );
        let c::DomainEvent::ItemCompleted { item } = &done[0] else { panic!() };
        assert!(item.text.as_deref().unwrap().contains("\n--- a//f\n"));
    }

    #[test]
    fn plan_call_keeps_its_plan() {
        let f = tool_use_item_fields(PLAN_TOOL, json!({"plan":"do it"}).as_object().unwrap());
        assert_eq!(f, ToolFields::Plan { text: "do it".into() });
        let call = {
            let mut i = new_item("p-call".into(), "t", c::ItemType::Plan, c::ItemStatus::Started, 0.0);
            i.text = Some("do it".into());
            i
        };
        let done = completed_call(call, "refused", true);
        assert_eq!((done.status, done.text.as_deref()), (c::ItemStatus::Completed, Some("do it")));
    }

    #[test]
    fn usage_and_context() {
        let u = to_usage(Some(&json!({"input_tokens":3,"output_tokens":4,"cache_read_input_tokens":5,"cache_creation_input_tokens":6})), Some(0.5)).unwrap();
        assert_eq!((u.input_tokens, u.total_tokens, u.cost_usd), (3.0, 18.0, Some(0.5)));
        assert_eq!(context_tokens(Some(&json!({"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3}))), 6.0);
        let mu = json!({"claude-opus-5-5[1m]":{"contextWindow":1000000},"claude-sonnet-5-5":{"contextWindow":200000}});
        assert_eq!(model_context_window(Some(&mu), Some("claude-opus-5-5-20260101")), Some(1_000_000.0));
        assert_eq!(model_context_window(Some(&mu), Some("other")), None);
        assert_eq!(model_context_window(Some(&json!({"x":{"contextWindow":7}})), None), Some(7.0));
    }
}
