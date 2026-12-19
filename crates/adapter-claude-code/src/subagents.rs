//! Follows the subagents a Claude turn starts. Their own conversation stays out of the
//! transcript; Claude's task messages become a snapshot on the spawning Agent call, keyed by
//! its tool_use id, which every send of that item carries (the store replaces items whole).
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use egoista_contracts as c;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

/// Claude Code's subagent launcher; releases before 2.1 named it Task.
fn is_agent_tool(name: &str) -> bool {
    name == "Agent" || name == "Task"
}

/// The id suffix the adapter gives a tool_use block's item.
const CALL_SUFFIX: &str = "-call";
/// Progress repeats the whole item, so a chatty subagent re-renders its row at most once a second.
const MIN_UPDATE: Duration = Duration::from_millis(1_000);
/// A finished agent's report can run to pages; the row needs only its start.
const SUMMARY_LIMIT: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq)]
struct TaskUsage {
    total_tokens: i64,
    tool_uses: i64,
    duration_ms: f64,
}

/// The task messages as claude 2.1.296 sends them (fixtures/subagent-claude-2.1.296.jsonl).
/// `task_started` carries `is_backgrounded`, and a progress `description` names the current
/// step ("Reading notes.txt"), not the task.
#[derive(Debug)]
enum TaskMessage {
    Started { task_id: String, tool_use_id: Option<String>, subagent_type: Option<String>, is_backgrounded: bool },
    Progress { task_id: String, description: Option<String>, usage: Option<TaskUsage>, last_tool_name: Option<String>, summary: Option<String> },
    Updated { task_id: String, status: Option<String>, is_backgrounded: bool },
    Notification { task_id: String, status: String, summary: Option<String>, usage: Option<TaskUsage> },
}

impl TaskMessage {
    fn task_id(&self) -> &str {
        match self {
            Self::Started { task_id, .. } | Self::Progress { task_id, .. } | Self::Updated { task_id, .. } | Self::Notification { task_id, .. } => task_id,
        }
    }
}

/// An optional string field: absent is fine, a value of another type fails the message.
fn opt_str(m: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match m.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

fn opt_bool(m: &Map<String, Value>, key: &str) -> Result<bool, ()> {
    match m.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(()),
    }
}

fn opt_usage(m: &Map<String, Value>) -> Result<Option<TaskUsage>, ()> {
    let Some(v) = m.get("usage") else { return Ok(None) };
    let u = v.as_object().ok_or(())?;
    let whole = |key: &str| u.get(key).and_then(Value::as_i64).filter(|n| *n >= 0).ok_or(());
    let duration = u.get("duration_ms").and_then(Value::as_f64).filter(|n| *n >= 0.0).ok_or(())?;
    Ok(Some(TaskUsage { total_tokens: whole("total_tokens")?, tool_uses: whole("tool_uses")?, duration_ms: duration }))
}

fn parse_task(message: &Value) -> Option<TaskMessage> {
    let m = message.as_object()?;
    let subtype = m.get("subtype")?.as_str()?;
    let task_id = m.get("task_id")?.as_str()?.to_string();
    let parsed: Result<TaskMessage, ()> = (|| {
        Ok(match subtype {
            "task_started" => TaskMessage::Started {
                task_id,
                tool_use_id: opt_str(m, "tool_use_id")?,
                subagent_type: opt_str(m, "subagent_type")?,
                is_backgrounded: opt_bool(m, "is_backgrounded")?,
            },
            "task_progress" => TaskMessage::Progress {
                task_id,
                description: opt_str(m, "description")?,
                usage: opt_usage(m)?,
                last_tool_name: opt_str(m, "last_tool_name")?,
                summary: opt_str(m, "summary")?,
            },
            "task_updated" => {
                let patch = m.get("patch").and_then(Value::as_object).ok_or(())?;
                TaskMessage::Updated { task_id, status: opt_str(patch, "status")?, is_backgrounded: opt_bool(patch, "is_backgrounded")? }
            }
            "task_notification" => TaskMessage::Notification {
                task_id,
                status: m.get("status").and_then(Value::as_str).ok_or(())?.to_string(),
                summary: opt_str(m, "summary")?,
                usage: opt_usage(m)?,
            },
            _ => return Err(()),
        })
    })();
    parsed.ok()
}

struct Run {
    subagent: c::Subagent,
    /// The newest item sent for the spawning call, without its snapshot.
    item: Option<c::Item>,
    /// Set once Claude started the agent as a task, whose own messages then settle it.
    task_id: Option<String>,
    /// Nothing more will change the snapshot: Claude sent its final report, or cannot any more.
    reported: bool,
    sent_at: Option<Instant>,
    timer: Option<(u64, JoinHandle<()>)>,
}

#[derive(Default)]
struct State {
    runs: HashMap<String, Run>,
    /// task_id -> tool_use id, for task messages that name only the task.
    tasks: HashMap<String, String>,
    generation: u64,
}

type Emit = Arc<dyn Fn(c::DomainEvent) + Send + Sync>;

pub struct ClaudeSubagents {
    emit: Emit,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn new_subagent(id: &str) -> Option<c::Subagent> {
    Some(c::Subagent {
        account_id: None,
        agent: None,
        attention: None,
        background: None,
        description: None,
        duration_ms: None,
        id: c::SubagentId::try_from(id).ok()?,
        last_tool: None,
        model: None,
        name: None,
        provider: None,
        state: c::SubagentState::Running,
        summary: None,
        thread_id: None,
        tokens: None,
        tool_uses: None,
        transcript_id: None,
    })
}

impl ClaudeSubagents {
    pub fn new(emit: Arc<dyn Fn(c::DomainEvent) + Send + Sync>) -> Self {
        Self { emit, state: Arc::new(Mutex::new(State::default())) }
    }

    /// Records a tool_use block when it starts a subagent; later calls fill in the input.
    pub fn spawn(&mut self, tool_use_id: &str, name: &str, input: &Map<String, Value>) {
        if !is_agent_tool(name) {
            return;
        }
        let mut state = lock(&self.state);
        if !state.runs.contains_key(tool_use_id) {
            let Some(subagent) = new_subagent(tool_use_id) else { return };
            state.runs.insert(
                tool_use_id.to_string(),
                Run { subagent, item: None, task_id: None, reported: false, sent_at: None, timer: None },
            );
        }
        let run = state.runs.get_mut(tool_use_id).expect("inserted above");
        // The input is read as a whole: a field of the wrong type leaves it all unread.
        let text = |key: &str| match input.get(key) {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.as_str())),
            Some(_) => None,
        };
        let background = match input.get("run_in_background") {
            None => Some(false),
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => None,
        };
        if let (Some(kind), Some(description), Some(background)) = (text("subagent_type"), text("description"), background) {
            if let Some(name) = kind.filter(|k| !k.is_empty()).and_then(|k| c::SubagentName::try_from(k).ok()) {
                run.subagent.name = Some(name);
            }
            if let Some(d) = description.filter(|d| !d.is_empty()) {
                run.subagent.description = Some(d.to_string());
            }
            if background {
                run.subagent.background = Some(true);
            }
        }
    }

    /// The item with its subagent's current snapshot, remembered for later updates.
    pub fn with_snapshot(&self, item: c::Item) -> c::Item {
        let mut state = lock(&self.state);
        if state.runs.is_empty() || item.type_ != c::ItemType::ToolCall || !item.id.ends_with(CALL_SUFFIX) {
            return item;
        }
        let tool_use_id = item.id[..item.id.len() - CALL_SUFFIX.len()].to_string();
        let Some(run) = state.runs.get_mut(&tool_use_id) else { return item };
        let mut plain = item.clone();
        plain.subagent = None;
        run.item = Some(plain.clone());
        // A call that ended before Claude started a task for it has no task messages to follow.
        if item.status != c::ItemStatus::Started && run.task_id.is_none() && run.subagent.state == c::SubagentState::Running {
            if item.status == c::ItemStatus::Failed {
                settle(run, c::SubagentState::Failed);
            } else if run.subagent.background != Some(true) {
                settle(run, c::SubagentState::Completed);
            }
        }
        // This send carries the newest snapshot, so a pending progress update has nothing to add.
        cancel_timer(run);
        run.sent_at = Some(Instant::now());
        let mut snapshot = plain;
        snapshot.subagent = Some(run.subagent.clone());
        if finished(run) {
            forget(&mut state, &tool_use_id);
        }
        snapshot
    }

    /// Consumes a task_* system message; false for any other message.
    pub fn on_task_message(&mut self, message: &Value) -> bool {
        let Some(task) = parse_task(message) else { return false };
        let mut state = lock(&self.state);
        let tool_use_id = match &task {
            TaskMessage::Started { tool_use_id, .. } => tool_use_id.clone(),
            other => state.tasks.get(other.task_id()).cloned(),
        };
        // Background shell commands and workflows are tasks too, but not subagents.
        if let Some(id) = tool_use_id.filter(|id| state.runs.contains_key(id)) {
            self.apply(&mut state, &id, &task);
        }
        true
    }

    /// Child snapshots also identify the saved sidechain when a launcher omits task_started.
    pub fn on_child_message(&mut self, message: &Value) {
        let (Some(parent), Some(agent)) = (
            message.get("parent_tool_use_id").and_then(Value::as_str),
            message.get("agent_id").and_then(Value::as_str),
        ) else {
            return;
        };
        let mut state = lock(&self.state);
        let Some(run) = state.runs.get(parent) else { return };
        if run.subagent.transcript_id.as_deref().map(String::as_str) == Some(agent) {
            return;
        }
        let Ok(transcript) = c::SubagentTranscriptId::try_from(agent) else { return };
        let parent = parent.to_string();
        state.runs.get_mut(&parent).expect("checked").subagent.transcript_id = Some(transcript);
        self.schedule(&mut state, &parent);
    }

    /// The turn ended: an agent it waited on cannot report any more.
    pub fn end_turn(&mut self, ended: c::SubagentState) {
        let mut state = lock(&self.state);
        let ids: Vec<String> = state.runs.keys().cloned().collect();
        for id in ids {
            let run = state.runs.get_mut(&id).expect("listed");
            if run.subagent.background == Some(true) || run.subagent.state != c::SubagentState::Running {
                continue;
            }
            settle(run, ended);
            self.flush(run);
            if finished(run) {
                forget(&mut state, &id);
            }
        }
    }

    /// The Claude process is gone, and every agent it ran, background ones included, with it.
    pub fn end_session(&mut self) {
        let mut state = lock(&self.state);
        for run in state.runs.values_mut() {
            if run.subagent.state == c::SubagentState::Running {
                settle(run, c::SubagentState::Interrupted);
                self.flush(run);
            } else if run.timer.is_some() {
                // A terminal task update may still be waiting for the progress throttle.
                self.flush(run);
            }
        }
        state.runs.clear();
        state.tasks.clear();
    }

    fn apply(&self, state: &mut State, tool_use_id: &str, task: &TaskMessage) {
        let run = state.runs.get_mut(tool_use_id).expect("checked");
        let before = run.subagent.clone();
        match task {
            TaskMessage::Started { task_id, subagent_type, is_backgrounded, .. } => {
                run.task_id = Some(task_id.clone());
                state.tasks.insert(task_id.clone(), tool_use_id.to_string());
                let run = state.runs.get_mut(tool_use_id).expect("checked");
                run.subagent.transcript_id = c::SubagentTranscriptId::try_from(task_id.as_str()).ok();
                if run.subagent.name.is_none()
                    && let Some(kind) = subagent_type.as_deref().filter(|k| !k.is_empty())
                {
                    run.subagent.name = c::SubagentName::try_from(kind).ok();
                }
                if *is_backgrounded {
                    run.subagent.background = Some(true);
                }
            }
            TaskMessage::Progress { description, usage, last_tool_name, summary, .. } => {
                let summary = summary.as_ref().or(description.as_ref()).filter(|s| !s.is_empty());
                usage_fields(&mut run.subagent, usage.as_ref());
                if let Some(tool) = last_tool_name.as_deref().filter(|t| !t.is_empty()) {
                    run.subagent.last_tool = c::SubagentLastTool::try_from(tool).ok();
                }
                if let Some(s) = summary {
                    run.subagent.summary = Some(short_summary(s));
                }
            }
            TaskMessage::Updated { status, is_backgrounded, .. } => {
                if let Some(s) = updated_state(status.as_deref()) {
                    run.subagent.state = s;
                }
                if *is_backgrounded {
                    run.subagent.background = Some(true);
                }
            }
            TaskMessage::Notification { status, summary, usage, .. } => {
                run.reported = true;
                run.subagent.state = notified_state(status);
                usage_fields(&mut run.subagent, usage.as_ref());
                if let Some(s) = summary.as_ref().filter(|s| !s.is_empty()) {
                    run.subagent.summary = Some(short_summary(s));
                }
            }
        }
        let run = state.runs.get_mut(tool_use_id).expect("checked");
        if before != run.subagent {
            // The final report is worth a render at once; everything else waits for the throttle.
            if run.reported {
                self.flush(run);
            } else {
                self.schedule(state, tool_use_id);
            }
        }
        let run = &state.runs[tool_use_id];
        if finished(run) {
            forget(state, tool_use_id);
        }
    }

    fn schedule(&self, state: &mut State, tool_use_id: &str) {
        let generation = {
            state.generation += 1;
            state.generation
        };
        let Some(run) = state.runs.get_mut(tool_use_id) else { return };
        if run.timer.is_some() {
            return;
        }
        let wait = run.sent_at.map_or(Duration::ZERO, |at| (at + MIN_UPDATE).saturating_duration_since(Instant::now()));
        let handle = (!wait.is_zero()).then(|| tokio::runtime::Handle::try_current().ok()).flatten();
        let Some(handle) = handle else {
            self.send(run);
            return;
        };
        let (shared, emit, key) = (self.state.clone(), self.emit.clone(), tool_use_id.to_string());
        let task = handle.spawn(async move {
            tokio::time::sleep(wait).await;
            let mut state = lock(&shared);
            let Some(run) = state.runs.get_mut(&key) else { return };
            if run.timer.as_ref().map(|(g, _)| *g) != Some(generation) {
                return;
            }
            run.timer = None;
            send(&emit, run);
        });
        run.timer = Some((generation, task));
    }

    fn flush(&self, run: &mut Run) {
        cancel_timer(run);
        self.send(run);
    }

    fn send(&self, run: &mut Run) {
        send(&self.emit, run);
    }
}

fn send(emit: &Emit, run: &mut Run) {
    // Before its call is on screen, the snapshot rides along with the call's first item.
    let Some(item) = &run.item else { return };
    let mut item = item.clone();
    item.subagent = Some(run.subagent.clone());
    run.sent_at = Some(Instant::now());
    emit(c::DomainEvent::ItemCompleted { item });
}

fn cancel_timer(run: &mut Run) {
    if let Some((_, handle)) = run.timer.take() {
        handle.abort();
    }
}

fn settle(run: &mut Run, state: c::SubagentState) {
    run.subagent.state = state;
    run.reported = true;
}

fn finished(run: &Run) -> bool {
    run.reported && run.item.as_ref().is_some_and(|i| i.status != c::ItemStatus::Started)
}

fn forget(state: &mut State, tool_use_id: &str) {
    if let Some(mut run) = state.runs.remove(tool_use_id) {
        cancel_timer(&mut run);
        if let Some(task) = run.task_id {
            state.tasks.remove(&task);
        }
    }
}

fn usage_fields(subagent: &mut c::Subagent, usage: Option<&TaskUsage>) {
    if let Some(u) = usage {
        subagent.tokens = Some(u.total_tokens);
        subagent.tool_uses = Some(u.tool_uses);
        subagent.duration_ms = Some(u.duration_ms);
    }
}

fn updated_state(status: Option<&str>) -> Option<c::SubagentState> {
    match status? {
        "completed" => Some(c::SubagentState::Completed),
        "failed" => Some(c::SubagentState::Failed),
        "killed" => Some(c::SubagentState::Interrupted),
        "pending" | "running" | "paused" => Some(c::SubagentState::Running),
        _ => None,
    }
}

fn notified_state(status: &str) -> c::SubagentState {
    match status {
        "failed" => c::SubagentState::Failed,
        "stopped" | "killed" => c::SubagentState::Interrupted,
        _ => c::SubagentState::Completed,
    }
}

fn short_summary(text: &str) -> String {
    let trimmed = text.trim();
    // The limit counts UTF-16 units, as the original does.
    if trimmed.encode_utf16().count() <= SUMMARY_LIMIT {
        return trimmed.to_string();
    }
    let mut kept = String::new();
    let mut units = 0;
    for ch in trimmed.chars() {
        units += ch.len_utf16();
        if units > SUMMARY_LIMIT - 1 {
            break;
        }
        kept.push(ch);
    }
    kept.push('…');
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type Sent = Arc<Mutex<Vec<c::Item>>>;

    fn tracker() -> (ClaudeSubagents, Sent) {
        let sent: Sent = Arc::default();
        let sink = sent.clone();
        let emit: Emit = Arc::new(move |event| {
            if let c::DomainEvent::ItemCompleted { item } = event {
                sink.lock().unwrap().push(item);
            }
        });
        (ClaudeSubagents::new(emit), sent)
    }

    fn call(id: &str, status: c::ItemStatus) -> c::Item {
        serde_json::from_value(json!({
            "id": format!("{id}-call"), "turnId": "t", "type": "tool_call", "status": match status {
                c::ItemStatus::Started => "started", c::ItemStatus::Failed => "failed", _ => "completed" },
            "createdAt": 1, "text": "Agent"
        }))
        .unwrap()
    }

    fn input(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn other_tools_start_no_agent() {
        let (mut agents, _) = tracker();
        agents.spawn("x", "Bash", &input(json!({})));
        let item = call("x", c::ItemStatus::Started);
        assert!(agents.with_snapshot(item.clone()).subagent.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreground_agent_reports_identity_progress_and_result() {
        let (mut agents, sent) = tracker();
        agents.spawn("toolu_1", "Agent", &input(json!({"subagent_type": "Explore", "description": "Read notes"})));
        let first = agents.with_snapshot(call("toolu_1", c::ItemStatus::Started));
        let sub = first.subagent.unwrap();
        assert_eq!((sub.state, sub.name.as_deref().map(String::as_str), sub.description.as_deref()), (c::SubagentState::Running, Some("Explore"), Some("Read notes")));

        assert!(agents.on_task_message(&json!({"subtype": "task_started", "task_id": "agent-a", "tool_use_id": "toolu_1"})));
        // Not a task message at all.
        assert!(!agents.on_task_message(&json!({"subtype": "init"})));
        // Throttled once a second: the first change after a send waits.
        assert!(sent.lock().unwrap().is_empty());
        assert!(agents.on_task_message(&json!({"subtype": "task_notification", "task_id": "agent-a", "status": "completed",
            "summary": "Done", "usage": {"total_tokens": 10, "tool_uses": 2, "duration_ms": 5}})));
        let sent = sent.lock().unwrap();
        let last = sent.last().expect("the final report is sent at once").subagent.clone().unwrap();
        assert_eq!((last.state, last.tokens, last.tool_uses, last.summary.as_deref()), (c::SubagentState::Completed, Some(10), Some(2), Some("Done")));
        assert_eq!(last.transcript_id.as_deref().map(String::as_str), Some("agent-a"));
    }

    #[test]
    fn a_malformed_usage_makes_the_message_no_task_message() {
        let (mut agents, _) = tracker();
        assert!(!agents.on_task_message(&json!({"subtype": "task_progress", "task_id": "a", "usage": {"total_tokens": -1, "tool_uses": 0, "duration_ms": 1}})));
    }

    #[test]
    fn a_call_that_ended_before_claude_started_it_fails_with_it() {
        let (mut agents, _) = tracker();
        agents.spawn("toolu_2", "Task", &input(json!({})));
        let done = agents.with_snapshot(call("toolu_2", c::ItemStatus::Failed));
        assert_eq!(done.subagent.unwrap().state, c::SubagentState::Failed);
    }

    #[test]
    fn ending_a_turn_settles_a_foreground_agent_but_not_a_background_one() {
        let (mut agents, sent) = tracker();
        agents.spawn("fg", "Agent", &input(json!({})));
        agents.spawn("bg", "Agent", &input(json!({"run_in_background": true})));
        agents.with_snapshot(call("fg", c::ItemStatus::Started));
        agents.with_snapshot(call("bg", c::ItemStatus::Started));
        agents.end_turn(c::SubagentState::Interrupted);
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].subagent.as_ref().unwrap().state, c::SubagentState::Interrupted);
        }
        agents.end_session();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].id.starts_with("bg") && sent[1].subagent.as_ref().unwrap().state == c::SubagentState::Interrupted);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_progress_at_most_once_a_second_then_the_latest_numbers() {
        let (mut agents, sent) = tracker();
        agents.spawn("toolu_3", "Agent", &input(json!({})));
        agents.with_snapshot(call("toolu_3", c::ItemStatus::Started));
        let progress = |tokens: i64| json!({"subtype": "task_progress", "task_id": "a", "usage": {"total_tokens": tokens, "tool_uses": 1, "duration_ms": 1}});
        agents.on_task_message(&json!({"subtype": "task_started", "task_id": "a", "tool_use_id": "toolu_3"}));
        for tokens in 1..=3 {
            agents.on_task_message(&progress(tokens));
        }
        assert!(sent.lock().unwrap().is_empty(), "the call was just sent; progress waits");
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].subagent.as_ref().unwrap().tokens, Some(3));
    }
}
