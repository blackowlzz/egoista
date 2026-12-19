//! Port of the storage half of `subagent-runs.ts`: the `subagent_runs` table
//! (what each chat started, and where its result stands).

use egoista_contracts::{Item, ItemStatus, ItemType, ProviderId, Subagent, SubagentState};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::PRODUCT_NAME;
use crate::error::Result;

/// The task as the row's tool call shows it, sent with every update.
const ROW_TASK_CHARACTERS: usize = 2_000;

pub fn restart_summary() -> String {
    format!("{PRODUCT_NAME} closed while this subagent ran.")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRunState {
    WaitingForApproval,
    Running,
    Completed,
    Failed,
    Stopped,
    Declined,
    Interrupted,
}

impl SubagentRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForApproval => "waiting_for_approval",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Declined => "declined",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(value.to_owned())).ok()
    }

    pub fn finished(self) -> bool {
        !matches!(self, Self::WaitingForApproval | Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredSubagentRun {
    /// The parent's `tool_call` item that shows the run.
    pub item_id: String,
    pub parent_thread_id: String,
    /// What the parent agent calls it, such as "a1"; unique within the parent.
    pub short_id: String,
    pub turn_id: String,
    pub thread_id: Option<String>,
    pub provider: ProviderId,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub name: Option<String>,
    pub task: String,
    pub state: SubagentRunState,
    pub snapshot: Subagent,
    pub result: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub delivered_at: Option<i64>,
    pub follow_up: Option<String>,
}

/// The fields `update` changes; the others keep their values.
#[derive(Clone, Debug, Default)]
pub struct SubagentRunChange {
    pub thread_id: Option<String>,
    pub model: Option<String>,
    pub state: Option<SubagentRunState>,
    pub snapshot: Option<Subagent>,
    pub result: Option<String>,
    pub finished_at: Option<i64>,
    pub delivered_at: Option<i64>,
}

/// Creates the table and its temp triggers on `db`.
pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(crate::schema::SUBAGENT_RUNS_SCHEMA)?;
    let has_follow_up = db
        .prepare("PRAGMA table_info(subagent_runs)")?
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|name| name == "follow_up");
    if !has_follow_up {
        db.execute_batch("ALTER TABLE subagent_runs ADD COLUMN follow_up TEXT")?;
    }
    Ok(())
}

fn to_run(row: &Row<'_>) -> rusqlite::Result<Option<StoredSubagentRun>> {
    let provider: String = row.get("provider")?;
    let state: String = row.get("state")?;
    let snapshot: String = row.get("snapshot_json")?;
    let (Ok(provider), Some(state), Ok(snapshot)) = (
        provider.parse::<ProviderId>(),
        SubagentRunState::parse(&state),
        serde_json::from_str::<Subagent>(&snapshot),
    ) else {
        return Ok(None);
    };
    Ok(Some(StoredSubagentRun {
        item_id: row.get("item_id")?,
        parent_thread_id: row.get("parent_thread_id")?,
        short_id: row.get("short_id")?,
        turn_id: row.get("turn_id")?,
        thread_id: row.get("thread_id")?,
        provider,
        agent: row.get("agent")?,
        model: row.get("model")?,
        name: row.get("name")?,
        task: row.get("task")?,
        state,
        snapshot,
        result: row.get("result_text")?,
        created_at: row.get("created_at")?,
        finished_at: row.get("finished_at")?,
        delivered_at: row.get("delivered_at")?,
        follow_up: row.get("follow_up")?,
    }))
}

fn runs(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<StoredSubagentRun>> {
    let mut statement = db.prepare_cached(sql)?;
    let rows = statement.query_map(params, to_run)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().flatten().collect())
}

pub(crate) fn add(db: &Connection, run: &StoredSubagentRun) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO subagent_runs
          (item_id, parent_thread_id, short_id, turn_id, thread_id, provider, agent, model, name,
           task, state, snapshot_json, result_text, created_at, finished_at, delivered_at, follow_up)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?
    .execute(params![
        run.item_id,
        run.parent_thread_id,
        run.short_id,
        run.turn_id,
        run.thread_id,
        run.provider.to_string(),
        run.agent,
        run.model,
        run.name,
        run.task,
        run.state.as_str(),
        serde_json::to_string(&run.snapshot)?,
        run.result,
        run.created_at,
        run.finished_at,
        run.delivered_at,
        run.follow_up,
    ])?;
    Ok(())
}

pub(crate) fn update(db: &Connection, item_id: &str, change: &SubagentRunChange) -> Result<()> {
    let mut columns: Vec<&str> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    use rusqlite::types::Value;
    if let Some(thread_id) = &change.thread_id {
        columns.push("thread_id = ?");
        values.push(Value::Text(thread_id.clone()));
    }
    if let Some(model) = &change.model {
        columns.push("model = ?");
        values.push(Value::Text(model.clone()));
    }
    if let Some(state) = change.state {
        columns.push("state = ?");
        values.push(Value::Text(state.as_str().into()));
    }
    if let Some(snapshot) = &change.snapshot {
        columns.push("snapshot_json = ?");
        values.push(Value::Text(serde_json::to_string(snapshot)?));
    }
    if let Some(result) = &change.result {
        columns.push("result_text = ?");
        values.push(Value::Text(result.clone()));
    }
    if let Some(at) = change.finished_at {
        columns.push("finished_at = ?");
        values.push(Value::Integer(at));
    }
    if let Some(at) = change.delivered_at {
        columns.push("delivered_at = ?");
        values.push(Value::Integer(at));
    }
    if columns.is_empty() {
        return Ok(());
    }
    values.push(Value::Text(item_id.to_owned()));
    db.prepare(&format!("UPDATE subagent_runs SET {} WHERE item_id = ?", columns.join(", ")))?
        .execute(rusqlite::params_from_iter(values))?;
    Ok(())
}

pub(crate) fn get(db: &Connection, item_id: &str) -> Result<Option<StoredSubagentRun>> {
    Ok(db
        .prepare_cached("SELECT * FROM subagent_runs WHERE item_id = ?")?
        .query_row([item_id], to_run)
        .optional()?
        .flatten())
}

pub(crate) fn for_thread(db: &Connection, thread_id: &str) -> Result<Option<StoredSubagentRun>> {
    Ok(db
        .prepare_cached("SELECT * FROM subagent_runs WHERE thread_id = ?")?
        .query_row([thread_id], to_run)
        .optional()?
        .flatten())
}

/// The user prompted a finished run's chat: it runs again and has no result yet.
pub(crate) fn reopen(db: &Connection, item_id: &str, follow_up: Option<&str>) -> Result<()> {
    db.prepare_cached(
        "UPDATE subagent_runs
         SET state = 'running', result_text = NULL, finished_at = NULL, delivered_at = NULL,
             follow_up = ?
         WHERE item_id = ?",
    )?
    .execute(params![follow_up, item_id])?;
    Ok(())
}

/// A chat's runs, newest first.
pub(crate) fn of_parent(db: &Connection, parent_thread_id: &str) -> Result<Vec<StoredSubagentRun>> {
    runs(
        db,
        "SELECT * FROM subagent_runs WHERE parent_thread_id = ? ORDER BY created_at DESC, rowid DESC",
        [parent_thread_id],
    )
}

/// Settles every run a previous process left unfinished. Returns them settled.
pub(crate) fn interrupt_unfinished(db: &Connection, at: i64) -> Result<Vec<StoredSubagentRun>> {
    let unfinished = runs(
        db,
        "SELECT * FROM subagent_runs WHERE state IN ('waiting_for_approval', 'running') ORDER BY created_at",
        [],
    )?;
    let mut settled = Vec::with_capacity(unfinished.len());
    for mut run in unfinished {
        let mut snapshot = run.snapshot.clone();
        snapshot.state = SubagentState::Interrupted;
        snapshot.background = Some(false);
        snapshot.summary = Some(restart_summary());
        snapshot.attention = None;
        snapshot.last_tool = None;
        update(
            db,
            &run.item_id,
            &SubagentRunChange {
                state: Some(SubagentRunState::Interrupted),
                snapshot: Some(snapshot.clone()),
                finished_at: Some(at),
                ..Default::default()
            },
        )?;
        run.state = SubagentRunState::Interrupted;
        run.snapshot = snapshot;
        run.finished_at = Some(at);
        settled.push(run);
    }
    Ok(settled)
}

/// Removes the runs of a chat, as parent or as sub-agent.
pub(crate) fn delete_for(db: &Connection, thread_id: &str) -> Result<()> {
    db.prepare_cached("DELETE FROM subagent_runs WHERE parent_thread_id = ? OR thread_id = ?")?
        .execute(params![thread_id, thread_id])?;
    Ok(())
}

/// The parent's `tool_call` item that shows a run, carrying its stored snapshot.
pub fn subagent_run_item(run: &StoredSubagentRun) -> Item {
    let prompt = serde_json::json!({ "prompt": shorten(&run.task, ROW_TASK_CHARACTERS) });
    Item {
        attachments: Vec::new(),
        command: None,
        created_at: run.created_at as f64,
        duration_ms: None,
        exit_code: None,
        id: run.item_id.clone(),
        lines_added: None,
        lines_removed: None,
        notice: None,
        path: None,
        phase: None,
        role: None,
        status: if run.state == SubagentRunState::Failed { ItemStatus::Failed } else { ItemStatus::Completed },
        subagent: Some(run.snapshot.clone()),
        text: Some(format!("subagent\n{prompt}")),
        turn_id: run.turn_id.clone(),
        type_: ItemType::ToolCall,
    }
}

/// Keeps the start and the end, where a report puts its summary and its conclusion.
/// Counted in chars (the TS build counted UTF-16 code units).
pub fn shorten(text: &str, limit: usize) -> String {
    let length = text.chars().count();
    if length <= limit {
        return text.to_owned();
    }
    let marker = format!("\n\n[… shortened by {PRODUCT_NAME} …]\n\n");
    let keep = limit.saturating_sub(marker.chars().count());
    let head_chars = keep.div_ceil(2);
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text.chars().skip(length - (keep - head_chars)).collect();
    format!("{head}{marker}{tail}")
}
