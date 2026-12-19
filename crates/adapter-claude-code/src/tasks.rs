//! What a session's tool calls say about its own plan and wake-ups (the task and wake helpers
//! of `adapter.ts`): `TaskCreate`/`TaskUpdate` keep a task list, `ScheduleWakeup`/`CronCreate`/
//! `CronDelete` schedule work that holds the process.
use std::collections::HashMap;

use serde_json::Value;

use crate::cron::{CronMatch, next_cron_fire, parse_cron};

/// A wake-up the agent scheduled holds its process when due within this, never longer.
pub const WAKE_HOLD_MS: f64 = 60.0 * 60_000.0;
/// A wake-up past its time is waited for this long, then taken as gone.
pub const WAKE_GRACE_MS: f64 = 2.0 * 60_000.0;
pub const DAY_MS: f64 = 24.0 * 60.0 * 60_000.0;
pub const WAKE_TOOLS: &[&str] = &["ScheduleWakeup", "CronCreate", "CronDelete"];
/// A recurring task fires "until deleted or auto-expired after 7 days".
pub const CRON_EXPIRY_MS: f64 = 7.0 * DAY_MS;

/// A recurring task's expression, the CLI's offset past each match, and when it expires.
#[derive(Clone)]
pub struct CronRepeat {
    pub matches: CronMatch,
    pub offset: f64,
    pub until: f64,
}

pub struct WakeChange {
    pub key: String,
    /// `None`: the wake-up is gone.
    pub at: Option<f64>,
    pub repeat: Option<CronRepeat>,
}

fn time(v: Option<f64>) -> Option<f64> {
    v.filter(|v| v.is_finite() && *v > 0.0)
}

/// What a call did to the session's wake-ups, read from its result: `ScheduleWakeup` sets the
/// dynamic loop's next one (`scheduledFor`) or ends the loop (`stopped`); `CronCreate` adds a
/// scheduled task, due at the `nextFireAt` newer CLIs report or else at the next match of its
/// cron expression, and again at each later match while a recurring one lives; `CronDelete`
/// drops one, and the loop's with it when it says so.
pub fn claude_wake_changes(name: &str, input: Option<&Value>, result: Option<&Value>, now: f64) -> Vec<WakeChange> {
    let obj = |v: Option<&Value>| v.and_then(Value::as_object).cloned();
    match name {
        "ScheduleWakeup" => {
            let Some(r) = obj(result) else { return vec![] };
            if r.get("stopped").and_then(Value::as_bool) == Some(true) {
                return vec![WakeChange { key: "loop".into(), at: None, repeat: None }];
            }
            match time(r.get("scheduledFor").and_then(Value::as_f64)) {
                Some(at) => vec![WakeChange { key: "loop".into(), at: Some(at), repeat: None }],
                None => vec![],
            }
        }
        "CronCreate" => {
            let Some(r) = obj(result) else { return vec![] };
            let Some(id) = r.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return vec![] };
            let key = format!("cron:{id}");
            let reported = time(r.get("nextFireAt").and_then(Value::as_f64));
            let input = obj(input);
            let expr = input.as_ref().and_then(|i| i.get("cron")).and_then(Value::as_str);
            let matches = expr.and_then(parse_cron);
            // An expression this cannot read leaves only the time the CLI reported.
            let (Some(input), Some(matches)) = (input, matches) else {
                return vec![WakeChange { key, at: reported, repeat: None }];
            };
            let until = now + CRON_EXPIRY_MS;
            let computed = next_cron_fire(&matches, now, until, 0.0);
            // A reported time includes "the scheduler's per-job offset"; later fires keep it.
            let offset = match (reported, computed) {
                (Some(rep), Some(comp)) if rep >= comp && rep - comp < WAKE_HOLD_MS => rep - comp,
                _ => 0.0,
            };
            let at = reported.or(computed);
            let recurring = r.get("recurring").and_then(Value::as_bool).or_else(|| input.get("recurring").and_then(Value::as_bool)).unwrap_or(true);
            vec![WakeChange { key, at, repeat: recurring.then_some(CronRepeat { matches, offset, until }) }]
        }
        "CronDelete" => {
            let r = obj(result);
            let id = r
                .as_ref()
                .and_then(|r| r.get("id").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .or_else(|| input.and_then(|i| i.get("id")).and_then(Value::as_str))
                .filter(|s| !s.is_empty());
            let Some(id) = id else { return vec![] };
            let mut out = vec![WakeChange { key: format!("cron:{id}"), at: None, repeat: None }];
            if r.as_ref().and_then(|r| r.get("endedLoopWakeup")).and_then(Value::as_bool) == Some(true) {
                out.push(WakeChange { key: "loop".into(), at: None, repeat: None });
            }
            out
        }
        _ => vec![],
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeTask {
    pub id: String,
    pub subject: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingTaskTool {
    Create,
    Update { subject: Option<String>, status: Option<String> },
}

pub fn claude_plan_status(status: &str) -> &'static str {
    match status {
        "completed" => "done",
        "in_progress" => "running",
        _ => "pending",
    }
}

/// `{text, status}` rows for `plan.updated`.
pub fn claude_plan_steps(tasks: &[ClaudeTask]) -> Vec<Value> {
    tasks
        .iter()
        .filter_map(|t| {
            let text = t.subject.trim();
            (!text.is_empty()).then(|| serde_json::json!({ "text": text, "status": claude_plan_status(&t.status) }))
        })
        .collect()
}

fn insert_task(tasks: &[ClaudeTask], id: &str, subject: &str) -> Option<Vec<ClaudeTask>> {
    let (id, text) = (id.trim(), subject.trim());
    if id.is_empty() || text.is_empty() {
        return None;
    }
    let mut next = tasks.to_vec();
    match next.iter().position(|t| t.id == id) {
        None => next.push(ClaudeTask { id: id.into(), subject: text.into(), status: "pending".into() }),
        Some(i) => {
            if next[i].subject == text {
                return None;
            }
            next[i].subject = text.into();
        }
    }
    Some(next)
}

fn change_task(tasks: &[ClaudeTask], id: &str, subject: Option<&str>, status: Option<&str>) -> Option<Vec<ClaudeTask>> {
    let i = tasks.iter().position(|t| t.id == id)?;
    if status == Some("deleted") {
        return Some(tasks.iter().filter(|t| t.id != id).cloned().collect());
    }
    let cur = &tasks[i];
    let text = subject.map(str::trim).filter(|s| !s.is_empty());
    let subject = text.unwrap_or(&cur.subject);
    let status = status.unwrap_or(&cur.status);
    if subject == cur.subject && status == cur.status {
        return None;
    }
    let mut next = tasks.to_vec();
    next[i] = ClaudeTask { id: cur.id.clone(), subject: subject.into(), status: status.into() };
    Some(next)
}

/// Remembers the `TaskCreate`/`TaskUpdate` calls of an assistant message until their results.
pub fn note_claude_task_tools(pending: &mut HashMap<String, PendingTaskTool>, event: &Value) {
    let Some(content) = event.pointer("/message/content").and_then(Value::as_array) else { return };
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let Some(id) = block.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        match block.get("name").and_then(Value::as_str) {
            Some("TaskCreate") => {
                pending.insert(id.into(), PendingTaskTool::Create);
            }
            Some("TaskUpdate") => {
                let input = block.get("input");
                let text = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str).map(String::from);
                pending.insert(id.into(), PendingTaskTool::Update { subject: text("subject"), status: text("status") });
            }
            _ => {}
        }
    }
}

/// The task list after a user message's `TaskCreate`/`TaskUpdate` result, or `None` when the
/// message changed nothing.
pub fn apply_claude_task_result(tasks: &[ClaudeTask], pending: &mut HashMap<String, PendingTaskTool>, event: &Value) -> Option<Vec<ClaudeTask>> {
    let content = event.pointer("/message/content").and_then(Value::as_array)?;
    let mut results = content.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
    let block = results.next().filter(|_| results.next().is_none())?;
    let tool_use_id = block.get("tool_use_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let noted = pending.remove(tool_use_id)?;
    if block.get("is_error").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let raw = event.get("tool_use_result")?;
    match noted {
        PendingTaskTool::Create => {
            let task = raw.get("task")?;
            insert_task(tasks, task.get("id")?.as_str()?, task.get("subject")?.as_str()?)
        }
        PendingTaskTool::Update { subject, status } => {
            if raw.get("success").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let task_id = raw.get("taskId")?.as_str()?.trim().to_owned();
            let fields = raw.get("updatedFields").and_then(Value::as_array);
            let mentioned = |f: &str| fields.is_none_or(|a| a.iter().any(|v| v.as_str() == Some(f)));
            let status = raw.pointer("/statusChange/to").and_then(Value::as_str).map(String::from).or_else(|| if mentioned("status") { status } else { None });
            let subject = if mentioned("subject") { subject } else { None };
            change_task(tasks, &task_id, subject.as_deref(), status.as_deref())
        }
    }
}

/// `{todos: [{content, status}]}` of a `TodoWrite` call as plan steps.
pub fn todo_steps(input: &Value) -> Option<Vec<Value>> {
    let todos = input.get("todos")?.as_array()?;
    let mut steps = vec![];
    for todo in todos {
        let content = match todo.get("content")? {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let text = content.trim();
        if text.is_empty() {
            continue;
        }
        let status = todo.get("status").and_then(Value::as_str).unwrap_or("pending");
        steps.push(serde_json::json!({ "text": text, "status": claude_plan_status(status) }));
    }
    Some(steps)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn created(id: &str, subject: &str) -> Value {
        json!({"type":"user","tool_use_result":{"task":{"id":id,"subject":subject}},"message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]}})
    }

    #[test]
    fn task_create_then_update() {
        let mut pending = HashMap::new();
        note_claude_task_tools(&mut pending, &json!({"message":{"content":[{"type":"tool_use","id":"c1","name":"TaskCreate","input":{}}]}}));
        let tasks = apply_claude_task_result(&[], &mut pending, &created("1", " Write tests ")).unwrap();
        assert_eq!(tasks, vec![ClaudeTask { id: "1".into(), subject: "Write tests".into(), status: "pending".into() }]);
        assert!(pending.is_empty());

        note_claude_task_tools(&mut pending, &json!({"message":{"content":[{"type":"tool_use","id":"u1","name":"TaskUpdate","input":{"status":"in_progress"}}]}}));
        let ev = json!({"type":"user","tool_use_result":{"success":true,"taskId":"1","updatedFields":["status"]},"message":{"content":[{"type":"tool_result","tool_use_id":"u1"}]}});
        let tasks = apply_claude_task_result(&tasks, &mut pending, &ev).unwrap();
        assert_eq!(claude_plan_steps(&tasks), vec![json!({"text":"Write tests","status":"running"})]);
    }

    #[test]
    fn deleted_status_drops_the_task() {
        let tasks = vec![ClaudeTask { id: "1".into(), subject: "a".into(), status: "pending".into() }];
        assert_eq!(change_task(&tasks, "1", None, Some("deleted")), Some(vec![]));
        assert_eq!(change_task(&tasks, "1", None, Some("pending")), None);
    }

    #[test]
    fn wake_results() {
        let w = claude_wake_changes("ScheduleWakeup", None, Some(&json!({"scheduledFor": 5000})), 0.0);
        assert_eq!((w[0].key.as_str(), w[0].at), ("loop", Some(5000.0)));
        let w = claude_wake_changes("ScheduleWakeup", None, Some(&json!({"stopped": true})), 0.0);
        assert_eq!(w[0].at, None);
        let w = claude_wake_changes("CronDelete", Some(&json!({"id":"x"})), Some(&json!({"endedLoopWakeup": true})), 0.0);
        assert_eq!(w.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["cron:x", "loop"]);
        let w = claude_wake_changes("CronCreate", Some(&json!({"cron":"nonsense"})), Some(&json!({"id":"a","nextFireAt":9000})), 0.0);
        assert_eq!((w[0].key.as_str(), w[0].at, w[0].repeat.is_none()), ("cron:a", Some(9000.0), true));
    }

    #[test]
    fn todo_write() {
        let steps = todo_steps(&json!({"todos":[{"content":"a","status":"completed"},{"content":" "},{"content":"b"}]})).unwrap();
        assert_eq!(steps, vec![json!({"text":"a","status":"done"}), json!({"text":"b","status":"pending"})]);
    }
}
