//! Claude Code's saved conversations: `<config>/projects/<folder>/<session>.jsonl`.
//!
//! Lists them, reads one back as domain events, and reads a native sub-agent's transcript.
//! The TS version asked the Agent SDK's `getSessionMessages` which rows make the visible
//! conversation; there is no SDK here, so [`conversation`] resolves the branch itself
//! (newest leaf, parent links, compaction boundaries, parallel tool results).
//!
//! Everything here blocks on the file system; [`ClaudeHistorySource`] runs it on the
//! blocking pool. A transcript of 16 MiB or more is read behind a process-wide permit, one at
//! a time, as the TS worker thread was (each read holds a heap the size of the whole file).
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use base64::Engine;
use egoista_contracts as c;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::attached_files::split_attached_file_paths;
use crate::events::to_usage;
use crate::history_items::{
    SavedRecord, content_blocks, history_items, is_interrupt_marker, is_prompt, js_string, object, prompt_text,
    slash_command_prompt, string, truthy,
};
use crate::inline_data::without_inline_data;
use crate::live_sessions::{ProviderLiveSession, claude_project_folder, live_claude_sessions, mtime_ms, now_ms};
use crate::permission_mode::approval_for;

// A listing stats only new transcripts and those changed within a day; the rest, which a busy
// machine counts in tens of thousands and which almost never change, every ten minutes.
const RECENT_TRANSCRIPT_MS: f64 = 24.0 * 60.0 * 60_000.0;
const FULL_LISTING_MS: f64 = 10.0 * 60_000.0;
/// Reading a transcript resolves compaction and branches over all of its rows; from this size
/// reads queue behind one another.
const BIG_READ_BYTES: u64 = 16 * 1024 * 1024;
const READ_CHUNK: usize = 1024 * 1024;
const SIDECHAIN_FILES: usize = 8;
const SIDECHAIN_AGENT_IDS: usize = 256;

static SESSION_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.jsonl$").expect("static regex")
});
static AGENT_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]+$").expect("static regex"));
static META_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^agent-([a-zA-Z0-9_-]+)\.meta\.json$").expect("static regex"));
static BIG_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("Claude history was closed")]
    Closed,
    /// The validated file was read but has no complete turn yet (TS code `INCOMPLETE_PROVIDER_HISTORY`).
    #[error("Saved provider chat is incomplete")]
    Incomplete,
    #[error("{0}")]
    Contract(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Local provider history record; never carries credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderHistorySession {
    pub id: String,
    pub workspace_path: String,
    pub title: String,
    /// `title` is a name the provider or its user gave the session, not its first prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named: Option<bool>,
    pub created_at: f64,
    pub updated_at: f64,
    /// Changes whenever the saved transcript changes.
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    /// The access level the session last ran with, when its transcript records one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<c::ApprovalMode>,
}

/// What the server knows about a locator at a revision.
#[derive(Debug, Clone)]
pub enum CachedSession {
    /// Nothing is known; the source must read it.
    Unknown,
    /// The source reported that it lists no session for it.
    NoSession,
    Session(ProviderHistorySession),
}

type CachedFn = Arc<dyn Fn(&str, &str) -> CachedSession + Send + Sync>;
type RememberFn = Arc<dyn Fn(&str, &str, Option<&ProviderHistorySession>) + Send + Sync>;

/// Metadata the server keeps between refreshes and restarts, so a source can skip re-reading
/// transcripts that did not change. Sources that ignore it keep working; they only re-read more.
#[derive(Clone, Default)]
pub struct ProviderHistoryListOptions {
    pub cached: Option<CachedFn>,
    pub remember: Option<RememberFn>,
}

#[derive(Clone, Default)]
pub struct ClaudeHistoryOptions {
    /// Claude Code's config directory, containing projects/. Never reads credentials.
    pub config_dir: Option<PathBuf>,
    /// The clock (ms since the epoch) that decides which transcripts are recent; tests pass their own.
    pub now: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
}

fn claude_projects_root(options: &ClaudeHistoryOptions) -> PathBuf {
    let base = options
        .config_dir
        .clone()
        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
        .unwrap_or_default();
    std::path::absolute(base).unwrap_or_default().join("projects")
}

// ---------------------------------------------------------------------------------------
// Reading rows
// ---------------------------------------------------------------------------------------

/// Splits a byte stream into lines as readline does: at LF, at CRLF and at a lone CR. It holds
/// only the line not ended yet, and whether the last byte was a CR whose LF may come next.
pub struct LineReader<R: Read> {
    inner: BufReader<R>,
    after_return: bool,
}

impl<R: Read> LineReader<R> {
    pub fn new(reader: R) -> Self {
        Self { inner: BufReader::with_capacity(READ_CHUNK, reader), after_return: false }
    }
}

impl<R: Read> Iterator for LineReader<R> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        use io::BufRead;
        let mut line = Vec::new();
        let mut any = false;
        loop {
            let buf = match self.inner.fill_buf() {
                Ok(buf) => buf,
                Err(error) => return Some(Err(error)),
            };
            if buf.is_empty() {
                self.after_return = false;
                return any.then_some(Ok(line));
            }
            let mut start = 0;
            if self.after_return {
                self.after_return = false;
                if buf[0] == b'\n' {
                    start = 1;
                }
            }
            match buf[start..].iter().position(|&b| b == b'\n' || b == b'\r') {
                Some(at) => {
                    let end = start + at;
                    line.extend_from_slice(&buf[start..end]);
                    self.after_return = buf[end] == b'\r';
                    self.inner.consume(end + 1);
                    return Some(Ok(line));
                }
                None => {
                    any |= buf.len() > start;
                    line.extend_from_slice(&buf[start..]);
                    let n = buf.len();
                    self.inner.consume(n);
                }
            }
        }
    }
}

/// A row of a transcript; `None` for a line that is no JSON object with a string `type`
/// (concurrent writes can leave the final record incomplete).
pub fn parse_record(line: &[u8]) -> Option<SavedRecord> {
    match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(row)) if row.get("type").is_some_and(Value::is_string) => Some(row),
        Ok(_) => None,
        // The TS read decoded each line as UTF-8 first, replacing bad bytes.
        Err(_) => match serde_json::from_str::<Value>(&String::from_utf8_lossy(line)) {
            Ok(Value::Object(row)) if row.get("type").is_some_and(Value::is_string) => Some(row),
            _ => None,
        },
    }
}

/// Every row of a transcript.
pub fn records(file: &Path) -> io::Result<Vec<SavedRecord>> {
    let mut rows = Vec::new();
    for line in LineReader::new(File::open(file)?) {
        if let Some(row) = parse_record(&line?) {
            rows.push(row);
        }
    }
    Ok(rows)
}

fn visible(row: &SavedRecord) -> bool {
    !truthy(row.get("isSidechain"))
        && !truthy(row.get("teamName"))
        && !truthy(row.get("isMeta"))
        && string(object(row.get("origin")).get("kind")) != Some("task-notification")
}

fn is_message(row: &SavedRecord) -> bool {
    matches!(string(row.get("type")), Some("user" | "assistant"))
}

fn is_compact_boundary(row: &SavedRecord) -> bool {
    string(row.get("type")) == Some("system") && string(row.get("subtype")) == Some("compact_boundary")
}

fn timestamp(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|d| d.timestamp_millis() as f64)
            .ok()
            .or_else(|| {
                chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|d| d.and_utc().timestamp_millis() as f64)
            }),
        _ => None,
    }
}

fn is_claude_session_file(projects: &Path, locator: &Path) -> bool {
    let Ok(relative) = locator.strip_prefix(projects) else { return false };
    if relative.components().count() != 2
        || !locator.file_name().and_then(|n| n.to_str()).is_some_and(|n| SESSION_FILE.is_match(n))
    {
        return false;
    }
    let (Ok(root), Ok(file)) = (fs::canonicalize(projects), fs::canonicalize(locator)) else { return false };
    file.strip_prefix(&root).is_ok()
}

/// A session's transcript, the newest when several project folders hold one.
pub fn find_claude_session_file(session_id: &str, options: &ClaudeHistoryOptions) -> Option<PathBuf> {
    if !SESSION_FILE.is_match(&format!("{session_id}.jsonl")) {
        return None;
    }
    let projects = claude_projects_root(options);
    let mut newest: Option<(PathBuf, f64)> = None;
    for directory in fs::read_dir(&projects).ok()?.flatten() {
        if !directory.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let file = directory.path().join(format!("{session_id}.jsonl"));
        let Ok(info) = fs::metadata(&file) else { continue };
        if !info.is_file() || !is_claude_session_file(&projects, &file) {
            continue;
        }
        let mtime = mtime_ms(&info);
        if newest.as_ref().is_none_or(|(path, best)| mtime > *best || (mtime == *best && file < *path)) {
            newest = Some((file, mtime));
        }
    }
    newest.map(|(file, _)| file)
}

/// The rows of a session's transcript (empty when there is none), read on the blocking pool.
pub async fn read_claude_session_records(session_id: &str, config_dir: &Path) -> Vec<Value> {
    let options = ClaudeHistoryOptions { config_dir: Some(config_dir.to_path_buf()), now: None };
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        find_claude_session_file(&session_id, &options)
            .and_then(|file| records(&file).ok())
            .unwrap_or_default()
            .into_iter()
            .map(Value::Object)
            .collect()
    })
    .await
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// The visible conversation
// ---------------------------------------------------------------------------------------

const GRAPH_TYPES: [&str; 5] = ["user", "assistant", "progress", "system", "attachment"];

fn tool_result_only(row: &SavedRecord) -> bool {
    if string(row.get("type")) != Some("user") {
        return false;
    }
    let blocks = content_blocks(row);
    !blocks.is_empty() && blocks.iter().all(|b| string(b.get("type")) == Some("tool_result"))
}

fn message_id(row: &SavedRecord) -> Option<&str> {
    string(object(row.get("message")).get("id")).filter(|id| !id.is_empty())
}

fn tool_use_ids(row: &SavedRecord) -> Vec<String> {
    if string(row.get("type")) != Some("assistant") {
        return Vec::new();
    }
    content_blocks(row)
        .iter()
        .filter(|b| matches!(string(b.get("type")), Some("tool_use" | "server_tool_use")))
        .filter_map(|b| string(b.get("id")).map(str::to_string))
        .collect()
}

fn tool_result_ids(row: &SavedRecord) -> Vec<String> {
    content_blocks(row).iter().filter_map(|b| string(b.get("tool_use_id")).map(str::to_string)).collect()
}

/// The rows of the branch that ends at the newest leaf of `prefix` (indices into `rows`, file
/// positions below some limit), root first, boundaries included. Rows other than messages and
/// compaction boundaries (progress, attachments, system notes) are links the branch passes
/// through. Parallel tool calls save one assistant row per call and one result row per call,
/// each result a child of its own call: the results off the branch are put back after the
/// calls they answer.
fn branch(rows: &[SavedRecord], prefix: &[usize]) -> Vec<usize> {
    let mut graph: HashMap<&str, usize> = HashMap::new();
    for &index in prefix {
        let row = &rows[index];
        if let (Some(uuid), Some(kind)) = (string(row.get("uuid")), string(row.get("type")))
            && GRAPH_TYPES.contains(&kind)
        {
            graph.insert(uuid, index);
        }
    }
    let node = |index: usize| is_message(&rows[index]) || is_compact_boundary(&rows[index]);
    // The nearest message or boundary above a row, skipping the links between.
    let parent_of = |index: usize| -> Option<usize> {
        let mut at = index;
        for _ in 0..=graph.len() {
            let parent = string(rows[at].get("parentUuid"))?;
            let next = *graph.get(parent)?;
            if node(next) {
                return (next != index).then_some(next);
            }
            at = next;
        }
        None
    };
    let mut parents: HashMap<usize, Option<usize>> = HashMap::new();
    let mut has_child: HashSet<usize> = HashSet::new();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for &index in graph.values() {
        if !node(index) {
            continue;
        }
        let parent = parent_of(index);
        parents.insert(index, parent);
        if let Some(parent) = parent {
            has_child.insert(parent);
            children.entry(parent).or_default().push(index);
        }
    }
    let mut leaves: Vec<usize> = parents.keys().copied().filter(|i| is_message(&rows[*i]) && !has_child.contains(i)).collect();
    leaves.sort_unstable_by(|a, b| b.cmp(a));
    // A result row written last must not hide the rest of its parallel calls: skip a result
    // whose call has a sibling call of the same API message that goes on.
    let sibling_result = |leaf: usize| {
        let Some(Some(parent)) = parents.get(&leaf).copied() else { return false };
        tool_result_only(&rows[leaf])
            && message_id(&rows[parent]).is_some_and(|id| {
                children.get(&parent).is_some_and(|kids| {
                    kids.iter().any(|&k| k != leaf && string(rows[k].get("type")) == Some("assistant") && message_id(&rows[k]) == Some(id))
                })
            })
    };
    let Some(leaf) = leaves.iter().copied().find(|&l| !sibling_result(l)).or_else(|| leaves.first().copied()) else {
        return Vec::new();
    };
    let mut chain = vec![leaf];
    let mut on_chain: HashSet<usize> = HashSet::from([leaf]);
    let mut at = leaf;
    while let Some(Some(parent)) = parents.get(&at).copied() {
        if !on_chain.insert(parent) {
            break;
        }
        chain.push(parent);
        at = parent;
    }
    chain.reverse();
    recover_parallel_results(rows, prefix, &graph, &parents, &mut chain, &mut on_chain);
    chain
}

fn recover_parallel_results(
    rows: &[SavedRecord],
    prefix: &[usize],
    graph: &HashMap<&str, usize>,
    parents: &HashMap<usize, Option<usize>>,
    chain: &mut Vec<usize>,
    on_chain: &mut HashSet<usize>,
) {
    let answered: HashSet<String> = chain.iter().flat_map(|&i| tool_use_ids(&rows[i])).collect();
    if answered.is_empty() {
        return;
    }
    for &index in prefix {
        let row = &rows[index];
        let in_graph = string(row.get("uuid")).and_then(|u| graph.get(u)) == Some(&index);
        if on_chain.contains(&index) || !in_graph || !tool_result_only(row) {
            continue;
        }
        let ids = tool_result_ids(row);
        let parent = parents.get(&index).copied().flatten();
        if ids.is_empty() || !ids.iter().all(|id| answered.contains(id)) || !parent.is_some_and(|p| on_chain.contains(&p)) {
            continue;
        }
        let Some(call) = chain.iter().position(|&i| tool_use_ids(&rows[i]).contains(&ids[0])) else { continue };
        let mut end = call;
        while end + 1 < chain.len()
            && string(rows[chain[end + 1]].get("type")) == Some("assistant")
            && message_id(&rows[chain[end + 1]]).is_some()
            && message_id(&rows[chain[end + 1]]) == message_id(&rows[chain[call]])
        {
            end += 1;
        }
        let group: Vec<String> = chain[call..=end].iter().flat_map(|&i| tool_use_ids(&rows[i])).collect();
        let order = |ids: &[String]| ids.iter().filter_map(|id| group.iter().position(|g| g == id)).min().unwrap_or(usize::MAX);
        let mine = order(&ids);
        let mut at = end + 1;
        while at < chain.len() && tool_result_only(&rows[chain[at]]) && order(&tool_result_ids(&rows[chain[at]])) < mine {
            at += 1;
        }
        chain.insert(at, index);
        on_chain.insert(index);
    }
}

/// The visible conversation of a transcript: indices into `rows`, in reading order. A
/// compaction ends the model's context but not the chat, so the rows before it are read from
/// the row it says it continues (`logicalParentUuid`) or from the rows right before it.
pub fn conversation(rows: &[SavedRecord]) -> Vec<usize> {
    let by_id: HashMap<&str, usize> =
        rows.iter().enumerate().filter_map(|(i, row)| string(row.get("uuid")).map(|u| (u, i))).collect();
    let main: Vec<usize> =
        (0..rows.len()).filter(|&i| !truthy(rows[i].get("isSidechain")) && !truthy(rows[i].get("teamName"))).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut result = Vec::new();
    collect(rows, &main, rows.len(), &by_id, &mut seen, &mut result);
    result
}

fn collect<'a>(
    rows: &'a [SavedRecord],
    main: &[usize],
    limit: usize,
    by_id: &HashMap<&str, usize>,
    seen: &mut HashSet<&'a str>,
    result: &mut Vec<usize>,
) {
    let cut = main.partition_point(|&i| i < limit);
    for index in branch(rows, &main[..cut]) {
        let row = &rows[index];
        let Some(uuid) = string(row.get("uuid")) else { continue };
        if !seen.insert(uuid) {
            continue;
        }
        if is_compact_boundary(row) {
            // A compacted model context is shorter than the conversation the user saw.
            // Recover the earlier visible chain, without replaying discarded branches.
            let end = string(row.get("logicalParentUuid")).and_then(|id| by_id.get(id)).map_or(index as isize - 1, |&i| i as isize);
            if end >= 0 && (end as usize) < index {
                collect(rows, main, end as usize + 1, by_id, seen, result);
            }
        }
        if visible(row) && !truthy(row.get("isCompactSummary")) {
            result.push(index);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Listing metadata
// ---------------------------------------------------------------------------------------

/// What a listing needs from a transcript, folded from its rows in file order.
#[derive(Debug, Default, Clone)]
struct Digest {
    message: bool,
    first_at: Option<Value>,
    last_at: Option<Value>,
    cwd: Option<String>,
    /// The first prompt, already shaped as a title.
    prompt: Option<String>,
    relocated_cwd: Option<Value>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    approval: Option<c::ApprovalMode>,
}

fn title_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut units = 0;
    let mut out = String::new();
    for ch in collapsed.chars() {
        units += ch.len_utf16();
        if units > 200 {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn observe(digest: &mut Digest, row: &SavedRecord) {
    if !visible(row) {
        return;
    }
    if is_message(row) {
        if !digest.message {
            digest.first_at = row.get("timestamp").cloned();
        }
        digest.message = true;
        digest.last_at = row.get("timestamp").cloned();
        if digest.cwd.is_none()
            && let Some(cwd) = string(row.get("cwd"))
        {
            digest.cwd = Some(cwd.to_string());
        }
        if digest.prompt.is_none() && is_prompt(row) {
            digest.prompt = Some(title_text(&slash_command_prompt(row).unwrap_or_else(|| {
                // The paths of attached files are not part of what the user wrote.
                let parts: Vec<String> = content_blocks(row)
                    .iter()
                    .map(|b| split_attached_file_paths(string(b.get("text")).unwrap_or("")).text)
                    .collect();
                prompt_text(&parts, " ")
            })));
        }
    }
    if string(row.get("type")) == Some("relocated") {
        digest.relocated_cwd = row.get("relocatedCwd").cloned();
    }
    if let Some(title) = string(row.get("customTitle")) {
        digest.custom_title = Some(title.to_string());
    }
    if let Some(title) = string(row.get("aiTitle")) {
        digest.ai_title = Some(title.to_string());
    }
    // Each prompt saves the mode it was sent in, and a CLI saves a change of mode as a row of
    // its own. Plan mode is not an access level, so the one before it stays.
    if let Some(approval) = string(row.get("permissionMode")).and_then(approval_for) {
        digest.approval = Some(approval);
    }
}

fn read_digest(file: &Path) -> io::Result<Digest> {
    let mut digest = Digest::default();
    for line in LineReader::new(File::open(file)?) {
        let line = line?;
        if let Some(row) = parse_record(&line) {
            observe(&mut digest, &row);
        }
    }
    Ok(digest)
}

fn metadata(digest: &Digest, id: &str, locator: &str, revision: &str, mtime: f64, index: &SavedRecord) -> Option<ProviderHistorySession> {
    if !digest.message {
        return None;
    }
    let workspace_path = digest
        .relocated_cwd
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| digest.cwd.clone())
        .or_else(|| string(index.get("projectPath")).map(str::to_string))?;
    // The index's summary is a name Claude wrote, like an ai-title; its first prompt is not.
    let name = digest.custom_title.clone().or_else(|| digest.ai_title.clone()).or_else(|| string(index.get("summary")).map(str::to_string));
    let label = name.clone().or_else(|| string(index.get("firstPrompt")).map(str::to_string));
    let title = match &label {
        None => digest.prompt.clone().unwrap_or_default(),
        Some(label) => title_text(label),
    };
    let named = name.as_deref().is_some_and(|n| !n.is_empty() && !title_text(n).is_empty());
    Some(ProviderHistorySession {
        id: id.to_string(),
        workspace_path,
        title: if title.is_empty() { "Claude Code conversation".to_string() } else { title },
        named: named.then_some(true),
        created_at: timestamp(digest.first_at.as_ref()).or_else(|| timestamp(index.get("created"))).unwrap_or(mtime),
        updated_at: mtime.max(timestamp(digest.last_at.as_ref()).unwrap_or(0.0)),
        revision: revision.to_string(),
        internal: None,
        archived: None,
        locator: Some(locator.to_string()),
        approval: digest.approval,
    })
}

/// A short digest of the sessions index fields `metadata` reads.
fn fingerprint_index(index: &SavedRecord) -> String {
    let field = |key: &str| index.get(key).cloned().unwrap_or(Value::Null);
    let text = Value::Array(vec![field("projectPath"), field("summary"), field("firstPrompt"), field("created")]).to_string();
    let digest = Sha256::digest(text.as_bytes());
    let mut out = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    out.truncate(16);
    out
}

// ---------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------

struct HistoryProjection {
    session_id: String,
    events: Vec<c::DomainEvent>,
    tools: HashMap<String, c::Item>,
    usage_order: Vec<(String, Option<c::Usage>)>,
    usage_index: HashMap<String, usize>,
    turn_id: Option<String>,
    last_at: f64,
    completed: bool,
    failed: bool,
}

fn usage_from_message(message: &SavedRecord) -> Option<c::Usage> {
    let usage = object(message.get("usage"));
    let counts: Map<String, Value> = [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .filter_map(|k| usage.get(*k).filter(|v| v.is_number()).map(|v| (k.to_string(), v.clone())))
    .collect();
    if counts.is_empty() { None } else { to_usage(Some(&Value::Object(counts)), None) }
}

impl HistoryProjection {
    fn new(session: &ProviderHistorySession) -> Result<Self, HistoryError> {
        let thread: c::Thread = serde_json::from_value(json!({
            "id": session.id, "provider": "claude-code", "workspacePath": session.workspace_path,
            "title": session.title, "createdAt": session.created_at,
        }))
        .map_err(|e| HistoryError::Contract(e.to_string()))?;
        Ok(Self {
            session_id: session.id.clone(),
            events: vec![c::DomainEvent::ThreadStarted { thread }],
            tools: HashMap::new(),
            usage_order: Vec::new(),
            usage_index: HashMap::new(),
            turn_id: None,
            last_at: session.created_at,
            completed: false,
            failed: false,
        })
    }

    fn finish(&mut self) {
        let Some(turn_id) = self.turn_id.take() else { return };
        for (_, usage) in self.usage_order.drain(..) {
            if let Some(usage) = usage {
                self.events.push(c::DomainEvent::UsageUpdated { usage });
            }
        }
        self.usage_index.clear();
        let status = if self.failed {
            c::DomainEventStatus::Failed
        } else if self.completed {
            c::DomainEventStatus::Completed
        } else {
            c::DomainEventStatus::Interrupted
        };
        self.events.push(c::DomainEvent::TurnCompleted { completed_at: Some(self.last_at), status, turn_id });
    }

    fn append(&mut self, row: &SavedRecord) -> Result<(), HistoryError> {
        if !is_message(row) {
            return Ok(());
        }
        let at = timestamp(row.get("timestamp")).unwrap_or(self.last_at);
        if is_interrupt_marker(row) {
            // A Stop ends the turn it interrupted instead of starting one of its own; a tool
            // result saved beside it still belongs to that turn.
            if self.turn_id.is_none() {
                return Ok(());
            }
            self.completed = false;
        }
        if is_prompt(row) {
            self.finish();
        }
        if self.turn_id.is_none() {
            let id = format!("{}:{}", self.session_id, js_string(row.get("uuid")));
            self.completed = false;
            self.failed = false;
            let turn: c::Turn = serde_json::from_value(
                json!({"id": id, "threadId": self.session_id, "status": "running", "createdAt": at}),
            )
            .map_err(|e| HistoryError::Contract(e.to_string()))?;
            self.events.push(c::DomainEvent::TurnStarted { turn });
            self.turn_id = Some(id);
        }
        self.last_at = at;
        let message = object(row.get("message"));
        if string(row.get("type")) == Some("assistant") {
            if let Some(usage) = usage_from_message(message) {
                let key = string(message.get("id")).map_or_else(|| js_string(row.get("uuid")), str::to_string);
                match self.usage_index.get(&key) {
                    Some(&slot) => self.usage_order[slot].1 = Some(usage),
                    None => {
                        self.usage_index.insert(key.clone(), self.usage_order.len());
                        self.usage_order.push((key, Some(usage)));
                    }
                }
            }
            self.completed = matches!(string(message.get("stop_reason")), Some("end_turn" | "stop_sequence" | "max_tokens"));
            self.failed |= row.get("isApiErrorMessage") == Some(&Value::Bool(true));
        }
        let turn_id = self.turn_id.clone().unwrap_or_default();
        for item in history_items(row, &turn_id, at, &mut self.tools) {
            self.events.push(if item.status == c::ItemStatus::Started {
                c::DomainEvent::ItemStarted { item }
            } else {
                c::DomainEvent::ItemCompleted { item }
            });
        }
        Ok(())
    }
}

fn events_for(rows: &[SavedRecord], chain: &[usize], session: &ProviderHistorySession) -> Result<Vec<c::DomainEvent>, HistoryError> {
    let mut projection = HistoryProjection::new(session)?;
    for &index in chain {
        projection.append(&rows[index])?;
    }
    projection.finish();
    // Discovery saw a conversation. A lone thread marker can mean the file was truncated since.
    Ok(if projection.events.len() == 1 { Vec::new() } else { projection.events })
}

/// A transcript's events, read whole: compaction and branches are resolved over every row.
pub fn transcript_events(locator: &Path, session: &ProviderHistorySession) -> Result<Vec<c::DomainEvent>, HistoryError> {
    let rows = records(locator)?;
    let chain = conversation(&rows);
    events_for(&rows, &chain, session)
}

// ---------------------------------------------------------------------------------------
// Sub-agent transcripts
// ---------------------------------------------------------------------------------------

/// One of an agent's rows as a main-chain row, without inline file data.
fn sidechain_row(row: SavedRecord, agent_id: &str) -> Option<SavedRecord> {
    if row.get("agentId").is_some_and(|v| v.as_str() != Some(agent_id)) {
        return None;
    }
    let mut out = row;
    out.insert("isSidechain".into(), Value::Bool(false));
    // History items read only these; the rest repeats the content, screenshots included.
    let result = object(out.get("toolUseResult"));
    let kept: Map<String, Value> =
        ["exitCode", "code", "durationMs"].iter().filter_map(|k| result.get(*k).filter(|v| v.is_number()).map(|v| (k.to_string(), v.clone()))).collect();
    out.insert("toolUseResult".into(), Value::Object(kept));
    if let Some(Value::Object(message)) = out.get_mut("message")
        && let Some(Value::Array(content)) = message.get_mut("content")
    {
        *content = content.iter().map(without_inline_data).collect();
    }
    Some(out)
}

#[derive(Clone)]
struct SidechainRead {
    session_id: String,
    created_at: f64,
    size: u64,
    mtime_ms: f64,
    items: Arc<Vec<c::Item>>,
}

#[derive(Default)]
struct SubagentCache {
    /// The last read of each sidechain file, by real path, least recently used last.
    files: Vec<(PathBuf, SidechainRead)>,
    /// Agent ids looked up for snapshots that lack one, by parent file and spawning call. A
    /// miss holds while the parent keeps its size and time, so polling does not rescan it.
    agents: Vec<(String, Option<String>, u64, f64)>,
}

fn remember_file(cache: &mut SubagentCache, file: PathBuf, read: SidechainRead) {
    cache.files.retain(|(f, _)| *f != file);
    cache.files.push((file, read));
    while cache.files.len() > SIDECHAIN_FILES {
        cache.files.remove(0);
    }
}

fn agent_id_for(parent: &Path, session_id: &str, tool_use_id: &str) -> Option<String> {
    let folder = parent.parent()?.join(session_id).join("subagents");
    for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(captures) = META_FILE.captures(&name) else { continue };
        let meta = fs::read_to_string(entry.path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if meta.as_ref().and_then(|m| m.get("toolUseId")).and_then(Value::as_str) == Some(tool_use_id) {
            return Some(captures[1].to_string());
        }
    }
    // The parent can be hundreds of megabytes: read it a line at a time, parse only lines
    // naming this call and an agent id, and stop at the first match.
    let needle = tool_use_id.as_bytes();
    let has = |line: &[u8], needle: &[u8]| !needle.is_empty() && line.windows(needle.len()).any(|w| w == needle);
    for line in LineReader::new(File::open(parent).ok()?) {
        let line = line.ok()?;
        if !has(&line, needle) || !has(&line, b"\"agentId\"") {
            continue;
        }
        let Some(row) = parse_record(&line) else { continue };
        let agent_id = string(object(row.get("toolUseResult")).get("agentId")).filter(|a| !a.is_empty());
        if let Some(agent_id) = agent_id
            && !truthy(row.get("isSidechain"))
            && content_blocks(&row).iter().any(|b| {
                string(b.get("type")) == Some("tool_result") && string(b.get("tool_use_id")) == Some(tool_use_id)
            })
        {
            return Some(agent_id.to_string());
        }
    }
    None
}

fn read_sidechain(file: &Path, agent_id: &str, session: &ProviderHistorySession) -> Result<Vec<c::Item>, HistoryError> {
    let mut rows = Vec::new();
    for line in LineReader::new(File::open(file)?) {
        if let Some(row) = parse_record(&line?).and_then(|r| sidechain_row(r, agent_id)) {
            rows.push(row);
        }
    }
    let chain = conversation(&rows);
    let mut projection = HistoryProjection::new(session)?;
    for &index in &chain {
        projection.append(&rows[index])?;
    }
    // The newest version of each item, in the order they first appeared.
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, c::Item> = HashMap::new();
    for event in projection.events {
        if let c::DomainEvent::ItemStarted { item } | c::DomainEvent::ItemCompleted { item } = event {
            if !latest.contains_key(&item.id) {
                order.push(item.id.clone());
            }
            latest.insert(item.id.clone(), item);
        }
    }
    Ok(order.into_iter().filter_map(|id| latest.remove(&id)).collect())
}

// ---------------------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------------------

struct CachedListing {
    key: String,
    session: Option<ProviderHistorySession>,
    mtime_ms: f64,
}

#[derive(Default)]
struct ListingState {
    cache: HashMap<PathBuf, CachedListing>,
    /// Each project's sessions index, parsed again only when its size or time changed.
    indexes: HashMap<PathBuf, (String, Vec<SavedRecord>)>,
    last_full_listing: Option<f64>,
}

struct Inner {
    options: ClaudeHistoryOptions,
    projects: PathBuf,
    listing: Mutex<ListingState>,
    subagents: Mutex<SubagentCache>,
    disposed: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(unix)]
fn ctime_ms(meta: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    meta.ctime() as f64 * 1000.0 + meta.ctime_nsec() as f64 / 1e6
}

#[cfg(not(unix))]
fn ctime_ms(meta: &fs::Metadata) -> f64 {
    meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

impl Inner {
    fn now(&self) -> f64 {
        self.options.now.as_ref().map_or_else(now_ms, |now| now())
    }

    fn check_open(&self) -> Result<(), HistoryError> {
        if self.disposed.load(Ordering::SeqCst) { Err(HistoryError::Closed) } else { Ok(()) }
    }

    fn list(&self, options: &ProviderHistoryListOptions) -> Vec<ProviderHistorySession> {
        let mut state = locked(&self.listing);
        let state = &mut *state;
        let mut sessions: HashMap<String, ProviderHistorySession> = HashMap::new();
        let mut present: HashSet<PathBuf> = HashSet::new();
        let mut folders: HashSet<PathBuf> = HashSet::new();
        let listed_at = self.now();
        let full = state.last_full_listing.is_none_or(|last| listed_at - last >= FULL_LISTING_MS);
        if full {
            state.last_full_listing = Some(listed_at);
        }
        let keep = |sessions: &mut HashMap<String, ProviderHistorySession>, session: &ProviderHistorySession| {
            if sessions.get(&session.id).is_none_or(|known| session.updated_at >= known.updated_at) {
                sessions.insert(session.id.clone(), session.clone());
            }
        };
        let Ok(directories) = fs::read_dir(&self.projects) else {
            state.cache.clear();
            state.indexes.clear();
            return Vec::new();
        };
        for directory in directories.flatten() {
            if !directory.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let project = directory.path();
            folders.insert(project.clone());
            let files: Vec<fs::DirEntry> = fs::read_dir(&project).into_iter().flatten().flatten().collect();
            let mut entries: Vec<SavedRecord> = Vec::new();
            let index_file = project.join("sessions-index.json");
            match fs::metadata(&index_file) {
                Ok(info) => {
                    let key = format!("{}:{}", info.len(), mtime_ms(&info));
                    match state.indexes.get(&project) {
                        // A rewrite that kept both is caught by the full listing every ten minutes.
                        Some((known, cached)) if !full && *known == key => entries = cached.clone(),
                        _ => {
                            let parsed = fs::read_to_string(&index_file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
                            match parsed {
                                Some(index) => {
                                    if let Some(Value::Array(list)) = index.get("entries") {
                                        entries = list.iter().map(|e| object(Some(e)).clone()).collect();
                                    }
                                    state.indexes.insert(project.clone(), (key, entries.clone()));
                                }
                                None => {
                                    state.indexes.remove(&project);
                                }
                            }
                        }
                    }
                }
                // The index is optional and can be stale. Scan transcript files as well.
                Err(_) => {
                    state.indexes.remove(&project);
                }
            }
            let by_id: HashMap<&str, &SavedRecord> =
                entries.iter().filter_map(|e| string(e.get("sessionId")).map(|id| (id, e))).collect();
            let transcripts: Vec<PathBuf> = files
                .iter()
                .filter(|f| f.file_type().is_ok_and(|t| t.is_file()) && f.file_name().to_str().is_some_and(|n| SESSION_FILE.is_match(n)))
                .map(fs::DirEntry::path)
                .collect();
            for locator in transcripts {
                present.insert(locator.clone());
                let known = state.cache.get(&locator);
                // A transcript that was listed before and has not changed for a day keeps its
                // listing until the next full listing; new and recent ones are checked every time.
                let due = full || known.is_none_or(|k| listed_at - k.mtime_ms < RECENT_TRANSCRIPT_MS);
                let locator_text = locator.to_string_lossy().into_owned();
                if !due && let Some(known) = known {
                    // Asking for every transcript also tells the server which ones still exist.
                    if let (Some(cached), Some(remember)) = (&options.cached, &options.remember)
                        && matches!(cached(&locator_text, &known.key), CachedSession::Unknown)
                    {
                        remember(&locator_text, &known.key, known.session.as_ref());
                    }
                    if let Some(session) = &known.session {
                        keep(&mut sessions, session);
                    }
                    continue;
                }
                // A transcript removed since the folder was read is simply not listed.
                let Ok(info) = fs::metadata(&locator) else { continue };
                let mtime = mtime_ms(&info);
                // Reimport saved transcripts that previously exposed machine notifications or
                // Stop markers, were listed without their access level, or showed a slash
                // command as raw command tags beside the prompt it echoes.
                let revision = format!("5:{}:{}:{}", info.len(), mtime, ctime_ms(&info));
                let id = locator.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
                let index = by_id.get(id.as_str()).copied();
                // A sessions index entry can name a session without its transcript changing.
                let key = index.map_or_else(|| revision.clone(), |i| format!("{revision}:{}", fingerprint_index(i)));
                let stored = options.cached.as_ref().map_or(CachedSession::Unknown, |cached| cached(&locator_text, &key));
                let remember = |session: Option<&ProviderHistorySession>| {
                    if let Some(remember) = &options.remember {
                        remember(&locator_text, &key, session);
                    }
                };
                let session = if let Some(cached) = state.cache.get_mut(&locator).filter(|c| c.key == key) {
                    cached.mtime_ms = mtime;
                    if matches!(stored, CachedSession::Unknown) {
                        remember(cached.session.as_ref());
                    }
                    cached.session.clone()
                } else {
                    let session = match stored {
                        // Listed by an earlier run; a transcript that grows later is read whole once.
                        CachedSession::NoSession => None,
                        CachedSession::Session(s) if s.id == id && s.locator.as_deref() == Some(&locator_text) && s.revision == revision => Some(s),
                        _ => {
                            // One locked, removed or malformed transcript must not hide the others.
                            let Ok(digest) = read_digest(&locator) else { continue };
                            let session = metadata(&digest, &id, &locator_text, &revision, mtime, index.unwrap_or(&Map::new()));
                            remember(session.as_ref());
                            session
                        }
                    };
                    state.cache.insert(locator.clone(), CachedListing { key: key.clone(), session: session.clone(), mtime_ms: mtime });
                    session
                };
                if let Some(session) = &session {
                    keep(&mut sessions, session);
                }
            }
        }
        state.cache.retain(|file, _| present.contains(file));
        state.indexes.retain(|project, _| folders.contains(project));
        let mut sorted: Vec<ProviderHistorySession> = sessions.into_values().collect();
        sorted.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
        sorted
    }

    fn live(&self) -> Vec<ProviderLiveSession> {
        let config_dir = self.projects.parent().unwrap_or(Path::new("")).to_path_buf();
        let transcripts = |id: &str, cwd: Option<&str>| -> Vec<PathBuf> {
            if !SESSION_FILE.is_match(&format!("{id}.jsonl")) {
                return Vec::new();
            }
            let mut files: Vec<PathBuf> =
                cwd.map(|cwd| vec![self.projects.join(claude_project_folder(cwd)).join(format!("{id}.jsonl"))]).unwrap_or_default();
            // A session resumed from another folder keeps its transcript where it began.
            for (locator, known) in &locked(&self.listing).cache {
                if known.session.as_ref().is_some_and(|s| s.id == id) && !files.contains(locator) {
                    files.push(locator.clone());
                }
            }
            files
        };
        live_claude_sessions(&config_dir, &transcripts, self.now())
    }

    fn read(&self, session: &ProviderHistorySession) -> Result<Vec<c::DomainEvent>, HistoryError> {
        let Some(locator) = session.locator.as_deref().map(PathBuf::from) else { return Ok(Vec::new()) };
        if locator.file_name().and_then(|n| n.to_str()) != Some(&format!("{}.jsonl", session.id)) || !is_claude_session_file(&self.projects, &locator) {
            return Ok(Vec::new());
        }
        self.check_open()?;
        let events = transcript_events(&locator, session)?;
        self.check_open()?;
        // The validated file was read, but has no complete turn yet.
        if events.is_empty() {
            return Err(HistoryError::Incomplete);
        }
        Ok(events)
    }

    fn subagent_transcript(&self, session: &ProviderHistorySession, item: &c::Item) -> Vec<c::Item> {
        self.try_subagent_transcript(session, item).unwrap_or_default()
    }

    fn try_subagent_transcript(&self, session: &ProviderHistorySession, item: &c::Item) -> Option<Vec<c::Item>> {
        let subagent = item.subagent.as_ref()?;
        let session_id = session.id.strip_prefix("claude-").unwrap_or(&session.id);
        let parent = match &session.locator {
            Some(locator) => PathBuf::from(locator),
            None => find_claude_session_file(session_id, &self.options)?,
        };
        if parent.file_name().and_then(|n| n.to_str()) != Some(&format!("{session_id}.jsonl")) || !is_claude_session_file(&self.projects, &parent) {
            return None;
        }
        let agent_id = match &subagent.transcript_id {
            Some(id) => id.to_string(),
            None => self.cached_agent_id(&parent, session_id, &subagent.id)?,
        };
        if !AGENT_ID.is_match(&agent_id) {
            return None;
        }
        let project = fs::canonicalize(parent.parent()?).ok()?;
        let relative = Path::new(session_id).join("subagents").join(format!("agent-{agent_id}.jsonl"));
        // A saved reference must never turn into a path outside this session, including
        // through a symlink or junction in the sidechain directory.
        let file = fs::canonicalize(project.join(&relative)).ok()?;
        if file.strip_prefix(&project).ok()? != relative {
            return None;
        }
        let info = fs::metadata(&file).ok()?;
        let (size, mtime) = (info.len(), mtime_ms(&info));
        if let Some((_, read)) = locked(&self.subagents).files.iter().find(|(f, _)| *f == file)
            && read.session_id == session.id
            && read.created_at == session.created_at
            && read.size == size
            && read.mtime_ms == mtime
        {
            return Some(read.items.to_vec());
        }
        // A new sidechain may not have been written yet, or may have been removed.
        let items = Arc::new(read_sidechain(&file, &agent_id, session).ok()?);
        remember_file(
            &mut locked(&self.subagents),
            file,
            SidechainRead { session_id: session.id.clone(), created_at: session.created_at, size, mtime_ms: mtime, items: items.clone() },
        );
        Some(items.to_vec())
    }

    fn cached_agent_id(&self, parent: &Path, session_id: &str, tool_use_id: &str) -> Option<String> {
        let key = format!("{}\0{tool_use_id}", parent.display());
        let known = locked(&self.subagents).agents.iter().find(|a| a.0 == key).cloned();
        if let Some((_, Some(agent_id), ..)) = &known {
            return Some(agent_id.clone());
        }
        let info = fs::metadata(parent).ok()?;
        let (size, mtime) = (info.len(), mtime_ms(&info));
        if known.as_ref().is_some_and(|k| k.2 == size && k.3 == mtime) {
            return None;
        }
        let agent_id = agent_id_for(parent, session_id, tool_use_id);
        let mut cache = locked(&self.subagents);
        cache.agents.retain(|a| a.0 != key);
        cache.agents.push((key, agent_id.clone(), size, mtime));
        while cache.agents.len() > SIDECHAIN_AGENT_IDS {
            cache.agents.remove(0);
        }
        agent_id
    }
}

/// The Claude Code side of the server's provider history source.
#[derive(Clone)]
pub struct ClaudeHistorySource {
    inner: Arc<Inner>,
}

impl ClaudeHistorySource {
    pub fn new(options: ClaudeHistoryOptions) -> Self {
        let projects = claude_projects_root(&options);
        Self {
            inner: Arc::new(Inner {
                options,
                projects,
                listing: Mutex::default(),
                subagents: Mutex::default(),
                disposed: AtomicBool::new(false),
            }),
        }
    }

    /// Older adapter thread ids (`claude-<uuid>`) to the native saved-session id.
    pub fn resolve_session_id(&self, thread_id: &str) -> String {
        thread_id.strip_prefix("claude-").unwrap_or(thread_id).to_string()
    }

    pub async fn list(&self, options: ProviderHistoryListOptions) -> Vec<ProviderHistorySession> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.list(&options)).await.unwrap_or_default()
    }

    /// Use `session.id` as the thread id. A missing locator is unavailable (empty); a read
    /// that finds no complete turn is [`HistoryError::Incomplete`].
    pub async fn read(&self, session: &ProviderHistorySession) -> Result<Vec<c::DomainEvent>, HistoryError> {
        self.inner.check_open()?;
        let size = session.locator.as_deref().and_then(|l| fs::metadata(l).ok()).map_or(0, |m| m.len());
        let _permit = if size >= BIG_READ_BYTES {
            let permit = BIG_READS.acquire().await.map_err(|_| HistoryError::Closed)?;
            self.inner.check_open()?;
            Some(permit)
        } else {
            None
        };
        let (inner, session) = (self.inner.clone(), session.clone());
        tokio::task::spawn_blocking(move || inner.read(&session))
            .await
            .map_err(|e| HistoryError::Io(io::Error::other(e.to_string())))?
    }

    /// A native sub-agent's conversation, without launching a provider. The caller supplies
    /// its stored parent item, never a client-provided path. Missing transcripts are empty.
    pub async fn read_subagent_transcript(&self, session: &ProviderHistorySession, item: &c::Item) -> Vec<c::Item> {
        let (inner, session, item) = (self.inner.clone(), session.clone(), item.clone());
        tokio::task::spawn_blocking(move || inner.subagent_transcript(&session, &item)).await.unwrap_or_default()
    }

    /// Sessions with a turn running right now outside the app (a terminal or Claude's own app).
    pub async fn live(&self) -> Vec<ProviderLiveSession> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.live()).await.unwrap_or_default()
    }

    /// Later reads fail with [`HistoryError::Closed`]; caches are dropped.
    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        {
            let mut listing = locked(&self.inner.listing);
            listing.cache.clear();
            listing.indexes.clear();
        }
        let mut subagents = locked(&self.inner.subagents);
        subagents.files.clear();
        subagents.agents.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    const AT: f64 = 1_789_466_400_000.0; // 2026-09-15T10:00:00Z

    fn iso(ms: f64) -> String {
        chrono::DateTime::from_timestamp_millis(ms as i64).unwrap().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    }

    fn row(uuid: &str, kind: &str, content: Value, parent: Option<&str>, extra: Value) -> Value {
        let mut row = json!({
            "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": SESSION, "cwd": "/workspace",
            "timestamp": iso(AT), "message": {"role": kind, "content": content},
        });
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            row[k] = v;
        }
        row
    }

    fn text(value: &str) -> Value {
        json!([{"type": "text", "text": value}])
    }

    struct Fixture {
        config: tempfile::TempDir,
        project: PathBuf,
        file: PathBuf,
        source: ClaudeHistorySource,
    }

    fn fixture(rows: &[Value]) -> Fixture {
        let config = tempfile::tempdir().unwrap();
        let project = config.path().join("projects").join("-fixture");
        fs::create_dir_all(&project).unwrap();
        let file = project.join(format!("{SESSION}.jsonl"));
        fs::write(&file, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let source = ClaudeHistorySource::new(ClaudeHistoryOptions { config_dir: Some(config.path().to_path_buf()), now: None });
        Fixture { config, project, file, source }
    }

    fn append(file: &Path, rows: &[Value]) {
        let mut f = fs::OpenOptions::new().append(true).open(file).unwrap();
        for r in rows {
            writeln!(f, "{r}").unwrap();
        }
    }

    fn items(events: &[c::DomainEvent]) -> Vec<c::Item> {
        events
            .iter()
            .filter_map(|e| match e {
                c::DomainEvent::ItemCompleted { item } => Some(item.clone()),
                _ => None,
            })
            .collect()
    }

    fn session_for(rows_file: &Path, created_at: f64) -> ProviderHistorySession {
        ProviderHistorySession {
            id: SESSION.into(),
            workspace_path: "/workspace".into(),
            title: "Fixture".into(),
            named: None,
            created_at,
            updated_at: created_at,
            revision: "r".into(),
            internal: None,
            archived: None,
            locator: Some(rows_file.to_string_lossy().into_owned()),
            approval: None,
        }
    }

    /// Every event, one line each: what it is and what it shows.
    fn lines(events: &[c::DomainEvent], base: f64) -> Vec<String> {
        events
            .iter()
            .map(|e| match e {
                c::DomainEvent::ThreadStarted { .. } => "thread.started".to_string(),
                c::DomainEvent::TurnStarted { turn } => format!("turn {} at {}", turn.id.split(':').nth(1).unwrap(), turn.created_at - base),
                c::DomainEvent::TurnCompleted { status, completed_at, .. } => format!("end {status} at {}", completed_at.unwrap() - base),
                c::DomainEvent::ItemStarted { item } => format!("start {} {}", item.id, item.type_),
                c::DomainEvent::ItemCompleted { item } => format!(
                    "item {} {}{} {:?}",
                    item.id,
                    item.type_,
                    item.role.as_ref().map(|r| format!(":{r}")).unwrap_or_default(),
                    item.text.clone().unwrap_or_default()
                ),
                _ => "other".to_string(),
            })
            .collect()
    }

    // ---- reading a transcript, as history-read.test.ts ----

    fn read_rows(raw: &str) -> Vec<c::DomainEvent> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("{SESSION}.jsonl"));
        fs::write(&file, raw).unwrap();
        transcript_events(&file, &session_for(&file, AT)).unwrap()
    }

    struct Clock(i64);
    impl Clock {
        fn row(&mut self, uuid: &str, kind: &str, content: Value, parent: Option<&str>, extra: Value) -> Value {
            self.0 += 1;
            let mut r = row(uuid, kind, content, parent, extra);
            r["timestamp"] = json!(iso(AT + self.0 as f64 * 1000.0));
            if kind == "assistant" && r["message"].get("id").is_none() {
                r["message"]["id"] = json!(format!("msg-{uuid}"));
                r["message"]["stop_reason"] = json!("end_turn");
            }
            r
        }
        fn exchange(&mut self, id: &str, parent: Option<&str>) -> Vec<Value> {
            vec![
                self.row(&format!("{id}-u"), "user", json!(format!("Prompt {id}")), parent, json!({})),
                self.row(&format!("{id}-a"), "assistant", text(&format!("Answer {id}")), Some(&format!("{id}-u")), json!({})),
            ]
        }
        fn compaction(&mut self, id: &str, logical: Option<&str>, preserved: &[&str]) -> Vec<Value> {
            self.0 += 1;
            let summary = format!("{id}-summary");
            let mut boundary = json!({
                "type": "system", "subtype": "compact_boundary", "uuid": id, "parentUuid": null, "sessionId": SESSION,
                "timestamp": iso(AT + self.0 as f64 * 1000.0),
                "compactMetadata": {"trigger": "auto", "preservedMessages": {"uuids": preserved, "anchorUuid": summary}},
            });
            if let Some(l) = logical {
                boundary["logicalParentUuid"] = json!(l);
            }
            vec![boundary, self.row(&summary, "user", json!("Synthetic compact summary"), Some(id), json!({"isCompactSummary": true}))]
        }
    }

    fn raw(rows: &[Value], end: &str, tail: &str) -> String {
        rows.iter().map(|r| format!("{r}{end}")).collect::<String>() + tail
    }

    fn turns(events: &[c::DomainEvent]) -> Vec<String> {
        lines(events, AT).into_iter().filter(|l| l.starts_with("turn ")).collect()
    }

    #[test]
    fn keeps_every_segment_of_a_transcript_compacted_three_times_in_order_without_summaries() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.extend(k.exchange("two", Some("one-a")));
        rows.extend(k.compaction("c1", Some("two-a"), &["two-u", "two-a"]));
        rows.extend(k.exchange("three", Some("c1-summary")));
        rows.extend(k.compaction("c2", Some("three-a"), &["three-u", "three-a"]));
        rows.extend(k.exchange("four", Some("c2-summary")));
        rows.extend(k.exchange("five", Some("four-a")));
        rows.extend(k.compaction("c3", Some("five-a"), &["five-a"]));
        rows.extend(k.exchange("six", Some("c3-summary")));
        let events = read_rows(&raw(&rows, "\n", ""));
        assert_eq!(
            turns(&events),
            ["turn one-u at 1000", "turn two-u at 3000", "turn three-u at 7000", "turn four-u at 11000", "turn five-u at 13000", "turn six-u at 17000"]
        );
        let shown: Vec<_> = items(&events).iter().filter(|i| i.type_ == c::ItemType::Message).map(|i| i.text.clone().unwrap()).collect();
        assert_eq!(shown.len(), 12);
        assert!(!shown.iter().any(|t| t.contains("Synthetic")));
    }

    #[test]
    fn reads_a_compaction_without_a_logical_parent_or_with_one_that_is_not_saved_from_the_rows_before_it() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.extend(k.compaction("c1", None, &["one-a"]));
        rows.extend(k.exchange("two", Some("c1-summary")));
        rows.extend(k.compaction("c2", Some("missing"), &["two-u"]));
        rows.extend(k.exchange("three", Some("c2-summary")));
        assert_eq!(turns(&read_rows(&raw(&rows, "\n", ""))), ["turn one-u at 1000", "turn two-u at 5000", "turn three-u at 9000"]);
    }

    #[test]
    fn recovers_parallel_tool_results_and_drops_an_abandoned_branch_after_a_compaction() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.extend(k.compaction("c1", Some("one-a"), &["one-a"]));
        let tool = |k: &mut Clock, id: &str, parent: &str, call: &str| {
            let mut r = k.row(id, "assistant", json!([{"type": "tool_use", "id": call, "name": "Bash", "input": {"command": call}}]), Some(parent), json!({}));
            r["message"]["id"] = json!("shared-message");
            r["message"]["stop_reason"] = json!("tool_use");
            r
        };
        let result = |k: &mut Clock, id: &str, parent: &str, call: &str| {
            k.row(id, "user", json!([{"type": "tool_result", "tool_use_id": call, "content": format!("{call} output")}]), Some(parent), json!({}))
        };
        rows.push(k.row("two-u", "user", json!("Run both"), Some("c1-summary"), json!({})));
        rows.push(tool(&mut k, "t1", "two-u", "first"));
        rows.push(tool(&mut k, "t2", "t1", "second"));
        rows.push(result(&mut k, "r1", "t1", "first"));
        rows.push(result(&mut k, "r2", "t2", "second"));
        rows.push(k.row("old", "assistant", text("Abandoned answer"), Some("r2"), json!({})));
        rows.push(k.row("new", "assistant", text("Current answer"), Some("r2"), json!({})));
        let shown = lines(&read_rows(&raw(&rows, "\n", "")), AT);
        let tail: Vec<&str> = shown.iter().skip(5).map(String::as_str).collect();
        assert_eq!(
            tail,
            [
                "turn two-u at 5000",
                "item two-u message:user \"Run both\"",
                "start t1:0 command",
                "start t2:0 command",
                "item t1:0 command \"first output\"",
                "item t2:0 command \"second output\"",
                "item new:0 message:assistant \"Current answer\"",
                "end completed at 11000",
            ]
        );
    }

    #[test]
    fn a_parallel_result_written_last_does_not_hide_the_rest_of_the_turn() {
        let mut k = Clock(0);
        let rows = vec![
            k.row("u", "user", json!("go"), None, json!({})),
            k.row("t1", "assistant", json!([{"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "a"}}]), Some("u"), json!({"message": {"id": "m", "content": [{"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "a"}}]}})),
            k.row("t2", "assistant", json!([{"type": "tool_use", "id": "b", "name": "Bash", "input": {"command": "b"}}]), Some("t1"), json!({"message": {"id": "m", "content": [{"type": "tool_use", "id": "b", "name": "Bash", "input": {"command": "b"}}]}})),
            k.row("r2", "user", json!([{"type": "tool_result", "tool_use_id": "b", "content": "B"}]), Some("t2"), json!({})),
            k.row("done", "assistant", text("Both done"), Some("r2"), json!({})),
            k.row("r1", "user", json!([{"type": "tool_result", "tool_use_id": "a", "content": "A"}]), Some("t1"), json!({})),
        ];
        let events = read_rows(&raw(&rows, "\n", ""));
        let ids: Vec<String> = items(&events).iter().map(|i| i.id.clone()).collect();
        assert_eq!(ids, ["u", "t1:0", "t2:0", "done:0"]);
    }

    #[test]
    fn follows_a_conversation_rewound_to_before_its_last_compaction() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.extend(k.exchange("two", Some("one-a")));
        rows.extend(k.compaction("c1", Some("two-a"), &["two-a"]));
        rows.extend(k.exchange("three", Some("c1-summary")));
        rows.extend(k.compaction("c2", Some("three-a"), &["three-a"]));
        rows.extend(k.exchange("four", Some("c2-summary")));
        rows.extend(k.exchange("rewound", Some("one-a")));
        assert_eq!(turns(&read_rows(&raw(&rows, "\n", ""))), ["turn one-u at 1000", "turn rewound-u at 13000"]);
    }

    #[test]
    fn leaves_out_sidechain_and_team_rows_also_where_they_share_ids_with_the_main_chain() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.push(k.row("side-1", "assistant", text("Subagent says"), Some("one-a"), json!({"isSidechain": true})));
        rows.extend(k.compaction("c1", Some("one-a"), &["one-a"]));
        rows.push(k.row("team-1", "user", json!("Teammate prompt"), Some("c1-summary"), json!({"teamName": "crew"})));
        rows.extend(k.exchange("two", Some("c1-summary")));
        rows.push(k.row("side-2", "assistant", text("Subagent again"), Some("two-a"), json!({"isSidechain": true})));
        let events = read_rows(&raw(&rows, "\n", ""));
        assert_eq!(turns(&events), ["turn one-u at 1000", "turn two-u at 7000"]);
        assert!(!lines(&events, AT).iter().any(|l| l.contains("Subagent") || l.contains("Teammate")));
    }

    #[test]
    fn reads_crlf_line_ends_unknown_and_untyped_rows_bad_json_and_a_torn_last_line() {
        let mut k = Clock(0);
        let mut rows = k.exchange("one", None);
        rows.push(json!({"type": "frame-link", "uuid": "frame", "parentUuid": "one-a", "sessionId": SESSION}));
        rows.push(json!({"uuid": "untyped", "parentUuid": "one-a"}));
        rows.push(json!("[\"not\", \"a\", \"row\"]"));
        rows.extend(k.compaction("c1", Some("one-a"), &["one-a"]));
        rows.extend(k.exchange("two", Some("c1-summary")));
        let torn = row("torn", "user", json!("Half written"), Some("two-a"), json!({})).to_string()[..40].to_string();
        let body = |end: &str| {
            let mut out = String::new();
            for (i, r) in rows.iter().enumerate() {
                out.push_str(&if r.is_string() { r.as_str().unwrap().to_string() } else { r.to_string() });
                out.push_str(end);
                if i == 4 {
                    out.push_str(&format!("{{\"type\": \"user\", \"uuid\": \"broken\"{end}{end}"));
                }
            }
            out + &torn
        };
        let lf = read_rows(&body("\n"));
        assert_eq!(turns(&lf), ["turn one-u at 1000", "turn two-u at 5000"]);
        for end in ["\r\n", "\r", "\r\r\n"] {
            assert_eq!(read_rows(&body(end)), lf, "{end:?}");
        }
    }

    #[test]
    fn splits_lines_as_readline_does() {
        let split = |bytes: &[u8]| -> Vec<String> { LineReader::new(Cursor::new(bytes.to_vec())).map(|l| String::from_utf8(l.unwrap()).unwrap()).collect() };
        assert_eq!(split(b"a\nb\r\nc\rd"), ["a", "b", "c", "d"]);
        assert_eq!(split(b"a\r\r\nb\n"), ["a", "", "b"]);
        assert_eq!(split(b""), Vec::<String>::new());
        // A CR at the end of one read and its LF at the start of the next end a line once.
        struct OneByte(Vec<u8>);
        impl Read for OneByte {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0.remove(0);
                Ok(1)
            }
        }
        let lines: Vec<_> = LineReader::new(OneByte(b"x\r\ny\r\n".to_vec())).map(Result::unwrap).collect();
        assert_eq!(lines, [b"x".to_vec(), b"y".to_vec()]);
    }

    // ---- the source, as history.test.ts ----

    #[test]
    fn maps_legacy_thread_ids_to_native_session_ids() {
        let source = ClaudeHistorySource::new(ClaudeHistoryOptions::default());
        assert_eq!(source.resolve_session_id(&format!("claude-{SESSION}")), SESSION);
        assert_eq!(source.resolve_session_id("11111111-1111-4111-8111-111111111111111"), "11111111-1111-4111-8111-111111111111111");
    }

    #[tokio::test]
    async fn finds_sessions_without_an_index_respects_native_titles_and_notices_updates() {
        let f = fixture(&[row("u1", "user", json!("First **prompt**"), None, json!({})), json!({"type": "ai-title", "sessionId": SESSION, "aiTitle": "Native title"})]);
        fs::write(
            f.project.join("sessions-index.json"),
            json!({"entries": [{"sessionId": "22222222-2222-4222-8222-222222222222", "firstPrompt": "Stale missing file", "projectPath": "/missing"}]}).to_string(),
        )
        .unwrap();
        let first = f.source.list(Default::default()).await;
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].id.as_str(), first[0].title.as_str(), first[0].named, first[0].created_at), (SESSION, "Native title", Some(true), AT));
        let before = fs::read_to_string(&f.file).unwrap();
        f.source.read(&first[0]).await.unwrap();
        assert_eq!(fs::read_to_string(&f.file).unwrap(), before);
        append(&f.file, &[json!({"type": "custom-title", "customTitle": "Renamed", "sessionId": SESSION})]);
        let next = f.source.list(Default::default()).await;
        assert_eq!(next[0].title, "Renamed");
        assert_ne!(next[0].revision, first[0].revision);
        // Listed again without a change: served from memory, the same.
        assert_eq!(f.source.list(Default::default()).await, next);
    }

    #[tokio::test]
    async fn lists_the_access_level_the_session_last_ran_with() {
        let mode = |m: &str| json!({"type": "permission-mode", "permissionMode": m, "sessionId": SESSION});
        let prompt = |uuid: &str, m: &str, extra: Value| row(uuid, "user", json!(format!("Prompt {uuid}")), None, {
            let mut e = extra;
            e["permissionMode"] = json!(m);
            e
        });
        let f = fixture(&[mode("bypassPermissions"), prompt("u1", "bypassPermissions", json!({}))]);
        let approval = || async { f.source.list(Default::default()).await[0].approval };
        assert_eq!(approval().await, Some(c::ApprovalMode::Full));
        // A later prompt counts, not a subagent's own prompt after it.
        append(&f.file, &[prompt("u2", "acceptEdits", json!({})), row("a2", "assistant", json!("x".repeat(2000)), None, json!({})), prompt("side", "default", json!({"isSidechain": true}))]);
        assert_eq!(approval().await, Some(c::ApprovalMode::Auto));
        // Plan mode is no access level; a change of mode after the last answer is.
        append(&f.file, &[prompt("u3", "plan", json!({})), row("a4", "assistant", json!("Planned"), None, json!({}))]);
        assert_eq!(approval().await, Some(c::ApprovalMode::Auto));
        append(&f.file, &[mode("auto")]);
        assert_eq!(approval().await, Some(c::ApprovalMode::AutoReview));
        let unknown = fixture(&[row("u1", "user", json!("No mode saved"), None, json!({})), row("a1", "assistant", json!("Hi"), None, json!({}))]);
        assert_eq!(unknown.source.list(Default::default()).await[0].approval, None);
    }

    #[tokio::test]
    async fn lists_from_the_metadata_a_server_kept_without_reading_transcripts() {
        let f = fixture(&[row("u1", "user", json!("Prompt"), None, json!({}))]);
        let known = f.source.list(Default::default()).await;
        let stored = known[0].clone();
        let fresh = ClaudeHistorySource::new(ClaudeHistoryOptions { config_dir: Some(f.config.path().to_path_buf()), now: None });
        let reported = Arc::new(Mutex::new(Vec::new()));
        let sink = reported.clone();
        let options = ProviderHistoryListOptions {
            cached: Some(Arc::new(move |_, _| CachedSession::Session(ProviderHistorySession { title: "From the server".into(), ..stored.clone() }))),
            remember: Some(Arc::new(move |locator, _, _| sink.lock().unwrap().push(locator.to_string()))),
        };
        let listed = fresh.list(options).await;
        assert_eq!(listed[0].title, "From the server");
        assert!(reported.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reads_a_prompt_sent_with_a_file_back_as_its_words_and_the_file() {
        let sent = crate::attached_files::with_attached_file_paths("Look at this", &["/work/notes.md".to_string()]);
        let f = fixture(&[row("u1", "user", json!([{"type": "text", "text": sent}]), None, json!({}))]);
        let session = f.source.list(Default::default()).await.remove(0);
        let saved = items(&f.source.read(&session).await.unwrap());
        assert_eq!((saved[0].text.as_deref(), saved[0].attachments.clone()), (Some("Look at this"), vec!["/work/notes.md".to_string()]));
        // A prompt that only mentions attached file paths stays whole.
        let quoted = "Use this in the README:\n\nAttached file paths:\n- \"docs/example.md\"";
        let f = fixture(&[row("u1", "user", json!(quoted), None, json!({}))]);
        let session = f.source.list(Default::default()).await.remove(0);
        assert_eq!(items(&f.source.read(&session).await.unwrap())[0].text.as_deref(), Some(quoted));
    }

    #[tokio::test]
    async fn preserves_markdown_reasoning_typed_tool_output_native_times_and_distinct_turns() {
        let prompt = "  Keep whitespace\n\n```ts\nconst x = 1\n```\n";
        let answer = "## Done\n\n| a | b |\n";
        let f = fixture(&[
            row("u1", "user", json!([{"type": "text", "text": prompt}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]), None, json!({})),
            row("a1", "assistant", json!([]), Some("u1"), json!({"message": {"id": "msg1", "content": [
                {"type": "thinking", "thinking": "  Think\n"},
                {"type": "tool_use", "id": "tool1", "name": "Bash", "input": {"command": "node --version"}}],
                "stop_reason": "tool_use", "usage": {"input_tokens": 10, "output_tokens": 5}}})),
            row("r1", "user", json!([{"type": "tool_result", "tool_use_id": "tool1", "content": "  v22\n", "is_error": true}]), Some("a1"),
                json!({"toolUseResult": {"code": 1, "durationMs": 12}, "timestamp": iso(AT + 1000.0)})),
            row("a2", "assistant", json!([]), Some("r1"), json!({"message": {"id": "msg2", "content": [{"type": "text", "text": answer}], "stop_reason": "end_turn"}, "timestamp": iso(AT + 2000.0)})),
            row("u2", "user", json!("Second prompt"), Some("a2"), json!({"timestamp": iso(AT + 3000.0)})),
        ]);
        let session = f.source.list(Default::default()).await.remove(0);
        let events = f.source.read(&session).await.unwrap();
        for event in &events {
            serde_json::from_value::<c::DomainEvent>(serde_json::to_value(event).unwrap()).unwrap();
        }
        let saved = items(&events);
        let user = saved.iter().find(|i| i.role == Some(c::ItemRole::User)).unwrap();
        assert_eq!((user.text.as_deref(), user.attachments.clone(), user.created_at), (Some(prompt), vec!["data:image/png;base64,AA==".to_string()], AT));
        assert_eq!(saved.iter().find(|i| i.type_ == c::ItemType::Reasoning).unwrap().text.as_deref(), Some("  Think\n"));
        let command = saved.iter().find(|i| i.command.as_deref() == Some("node --version")).unwrap();
        assert_eq!((command.id.as_str(), command.text.as_deref(), command.status, command.exit_code, command.duration_ms), ("a1:1", Some("  v22\n"), c::ItemStatus::Failed, Some(1.0), Some(12.0)));
        assert_eq!(saved.iter().find(|i| i.role == Some(c::ItemRole::Assistant)).unwrap().text.as_deref(), Some(answer));
        let statuses: Vec<_> = events.iter().filter_map(|e| match e {
            c::DomainEvent::TurnCompleted { status, completed_at, .. } => Some((status.to_string(), completed_at.unwrap())),
            _ => None,
        }).collect();
        assert_eq!(statuses, [("completed".to_string(), AT + 2000.0), ("interrupted".to_string(), AT + 3000.0)]);
        assert!(events.iter().any(|e| matches!(e, c::DomainEvent::UsageUpdated { usage } if usage.input_tokens == 10.0)));
        assert_eq!(f.source.read(&session).await.unwrap(), events);
    }

    #[tokio::test]
    async fn recovers_sibling_tool_results_without_an_abandoned_branch_or_subagent() {
        let call = |id: &str, tool: &str, input: Value| json!([{"type": "tool_use", "id": id, "name": tool, "input": input}]);
        let f = fixture(&[
            row("u1", "user", json!("Run both"), None, json!({})),
            row("a1", "assistant", json!([]), Some("u1"), json!({"message": {"id": "shared", "content": call("t1", "Bash", json!({"command": "first"}))}})),
            row("a2", "assistant", json!([]), Some("a1"), json!({"message": {"id": "shared", "content": call("t2", "Read", json!({"file_path": "second"}))}})),
            row("r1", "user", json!([{"type": "tool_result", "tool_use_id": "t1", "content": "first result"}]), Some("a1"), json!({})),
            row("r2", "user", json!([{"type": "tool_result", "tool_use_id": "t2", "content": "second result"}]), Some("a2"), json!({})),
            row("old", "assistant", text("Abandoned answer"), Some("r2"), json!({})),
            row("active", "assistant", text("Current answer"), Some("r2"), json!({})),
            row("side", "assistant", text("Subagent answer"), Some("active"), json!({"isSidechain": true})),
        ]);
        fs::write(f.project.join("22222222-2222-4222-8222-222222222222.jsonl"), row("only-side", "assistant", text("Only subagent"), None, json!({"isSidechain": true})).to_string()).unwrap();
        fs::create_dir_all(f.project.join(SESSION).join("subagents")).unwrap();
        fs::write(f.project.join(SESSION).join("subagents").join("agent-worker.jsonl"), row("nested", "user", json!("Nested"), None, json!({})).to_string()).unwrap();
        let sessions = f.source.list(Default::default()).await;
        assert_eq!(sessions.len(), 1);
        let shown: String = items(&f.source.read(&sessions[0]).await.unwrap()).iter().filter_map(|i| i.text.clone()).collect::<Vec<_>>().join("\n");
        for wanted in ["first result", "second result", "Current answer"] {
            assert!(shown.contains(wanted), "{wanted}");
        }
        assert!(!shown.contains("Abandoned answer") && !shown.contains("Subagent answer"));
    }

    #[tokio::test]
    async fn ends_an_interrupted_turn_at_its_stop_marker_instead_of_showing_it_as_a_prompt() {
        let f = fixture(&[
            row("u1", "user", json!([{"type": "text", "text": "Write a story"}]), None, json!({})),
            row("a1", "assistant", text("Once upon"), Some("u1"), json!({})),
            row("stop", "user", json!([{"type": "text", "text": "[Request interrupted by user]"}]), Some("a1"), json!({"promptId": "p1"})),
            row("u2", "user", json!([{"type": "text", "text": "Run the tests"}]), Some("stop"), json!({})),
            row("a2", "assistant", json!([{"type": "text", "text": "Running them."}, {"type": "tool_use", "id": "tool", "name": "Bash", "input": {"command": "pnpm test"}}]), Some("u2"), json!({})),
            row("stop-tool", "user", json!([{"type": "tool_result", "tool_use_id": "tool", "content": "Rejected", "is_error": true}, {"type": "text", "text": "[Request interrupted by user for tool use]"}]), Some("a2"), json!({})),
            row("u3", "user", json!("[Request interrupted by user] is what the log said"), Some("stop-tool"), json!({})),
            row("a3", "assistant", text("Noted."), Some("u3"), json!({"message": {"role": "assistant", "content": text("Noted."), "stop_reason": "end_turn"}})),
        ]);
        let session = f.source.list(Default::default()).await.remove(0);
        let events = f.source.read(&session).await.unwrap();
        let saved = items(&events);
        let messages: Vec<_> = saved.iter().filter(|i| i.type_ == c::ItemType::Message).map(|i| i.text.clone().unwrap()).collect();
        assert_eq!(messages, ["Write a story", "Once upon", "Run the tests", "Running them.", "[Request interrupted by user] is what the log said", "Noted."]);
        let tool = saved.iter().find(|i| i.command.as_deref() == Some("pnpm test")).unwrap();
        assert_eq!((tool.status, tool.turn_id.clone()), (c::ItemStatus::Failed, format!("{SESSION}:u2")));
        let ends: Vec<_> = events.iter().filter_map(|e| match e { c::DomainEvent::TurnCompleted { status, .. } => Some(status.to_string()), _ => None }).collect();
        assert_eq!(ends, ["interrupted", "interrupted", "completed"]);
    }

    #[tokio::test]
    async fn hides_task_notifications_but_keeps_identical_text_pasted_by_the_user() {
        let f = fixture(&[
            row("u1", "user", json!("<task-notification>done</task-notification>"), None, json!({"origin": {"kind": "task-notification"}})),
            row("u2", "user", json!("<task-notification>done</task-notification>"), Some("u1"), json!({})),
            row("a1", "assistant", text("ok"), Some("u2"), json!({})),
        ]);
        let session = f.source.list(Default::default()).await.remove(0);
        let shown: Vec<_> = items(&f.source.read(&session).await.unwrap()).iter().map(|i| i.id.clone()).collect();
        assert_eq!(shown, ["u2", "a1:0"]);
    }

    #[tokio::test]
    async fn keeps_the_visible_conversation_before_compaction_and_hides_the_synthetic_summary() {
        let f = fixture(&[
            row("u1", "user", json!("Original prompt"), None, json!({})),
            row("a1", "assistant", text("Original answer"), Some("u1"), json!({})),
            json!({"type": "system", "uuid": "compact", "parentUuid": null, "logicalParentUuid": "a1", "subtype": "compact_boundary", "compactMetadata": {"preservedMessages": {}}}),
            row("summary", "user", json!("Synthetic compact summary"), Some("compact"), json!({"isCompactSummary": true})),
            row("u2", "user", json!("New prompt"), Some("summary"), json!({})),
            row("a2", "assistant", text("New answer"), Some("u2"), json!({})),
        ]);
        let session = f.source.list(Default::default()).await.remove(0);
        let shown: Vec<_> = items(&f.source.read(&session).await.unwrap()).iter().map(|i| i.text.clone().unwrap()).collect();
        assert_eq!(shown, ["Original prompt", "Original answer", "New prompt", "New answer"]);
    }

    #[tokio::test]
    async fn isolates_missing_stores_removed_transcripts_and_paths_outside_its_root() {
        let empty = ClaudeHistorySource::new(ClaudeHistoryOptions { config_dir: Some(std::env::temp_dir().join("no-such-claude")), now: None });
        assert!(empty.list(Default::default()).await.is_empty());
        let f = fixture(&[row("u1", "user", json!("Prompt"), None, json!({}))]);
        let mut session = f.source.list(Default::default()).await.remove(0);
        // A lone thread marker is no conversation yet.
        let torn = fixture(&[json!({"type": "summary"})]);
        let mut orphan = session.clone();
        orphan.locator = Some(torn.file.to_string_lossy().into_owned());
        assert!(matches!(f.source.read(&orphan).await, Ok(events) if events.is_empty()) || matches!(f.source.read(&orphan).await, Err(HistoryError::Incomplete)));
        let outside = tempfile::tempdir().unwrap();
        let stray = outside.path().join(format!("{SESSION}.jsonl"));
        fs::write(&stray, row("u1", "user", json!("Prompt"), None, json!({})).to_string()).unwrap();
        session.locator = Some(stray.to_string_lossy().into_owned());
        assert!(f.source.read(&session).await.unwrap().is_empty());
        // Removed since listing.
        let mut gone = f.source.list(Default::default()).await.remove(0);
        fs::remove_file(&f.file).unwrap();
        assert!(f.source.list(Default::default()).await.is_empty());
        gone.locator = Some(f.file.to_string_lossy().into_owned());
        assert!(f.source.read(&gone).await.unwrap().is_empty());
        f.source.dispose();
        assert!(matches!(f.source.read(&gone).await, Err(HistoryError::Closed)));
    }

    #[tokio::test]
    async fn rechecks_an_old_unchanged_transcript_every_ten_minutes_and_a_new_one_at_once() {
        let clock = Arc::new(Mutex::new(AT + 5.0 * 86_400_000.0));
        let f = fixture(&[row("u1", "user", json!("Prompt"), None, json!({}))]);
        let now = clock.clone();
        let source = ClaudeHistorySource::new(ClaudeHistoryOptions {
            config_dir: Some(f.config.path().to_path_buf()),
            now: Some(Arc::new(move || *now.lock().unwrap())),
        });
        let kept = Arc::new(Mutex::new(0usize));
        let asked = kept.clone();
        let options = ProviderHistoryListOptions {
            cached: Some(Arc::new(move |_, _| {
                *asked.lock().unwrap() += 1;
                CachedSession::Unknown
            })),
            remember: None,
        };
        assert_eq!(source.list(options.clone()).await.len(), 1);
        let first = *kept.lock().unwrap();
        // The file is old (the clock is days ahead): within ten minutes it is not asked about again.
        *clock.lock().unwrap() += 60_000.0;
        source.list(options.clone()).await;
        assert_eq!(*kept.lock().unwrap(), first + 1);
        *clock.lock().unwrap() += 11.0 * 60_000.0;
        source.list(options).await;
        assert!(*kept.lock().unwrap() >= first + 2);
    }

    // ---- sub-agent transcripts ----

    fn agent_item(subagent_id: &str, transcript: Option<&str>) -> c::Item {
        let mut sub = json!({"id": subagent_id, "state": "running"});
        if let Some(t) = transcript {
            sub["transcriptId"] = json!(t);
        }
        serde_json::from_value(json!({"id": format!("{subagent_id}-call"), "turnId": "t", "type": "tool_call", "status": "completed", "createdAt": 1, "text": "Agent", "subagent": sub})).unwrap()
    }

    #[tokio::test]
    async fn reads_a_sub_agents_conversation_and_replaces_inline_images() {
        let f = fixture(&[row("u1", "user", json!("Start"), None, json!({}))]);
        let session = f.source.list(Default::default()).await.remove(0);
        let folder = f.project.join(SESSION).join("subagents");
        fs::create_dir_all(&folder).unwrap();
        let agent = |extra: Value| -> Vec<Value> {
            vec![
                row("s1", "user", json!("Look around"), None, json!({"isSidechain": true, "agentId": "worker"})),
                row("s2", "assistant", json!([{"type": "tool_use", "id": "tool", "name": "Bash", "input": {"command": "ls"}}]), Some("s1"), json!({"isSidechain": true, "agentId": "worker"})),
                row("s3", "user", json!([{"type": "tool_result", "tool_use_id": "tool", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}, {"type": "text", "text": "listing"}]}]),
                    Some("s2"), json!({"isSidechain": true, "agentId": "worker", "toolUseResult": {"stdout": "x".repeat(100), "exitCode": 0}})),
                row("s4", "assistant", text("All clear"), Some("s3"), json!({"isSidechain": true, "agentId": "worker", "x": extra})),
                row("other", "assistant", text("Another agent"), Some("s4"), json!({"isSidechain": true, "agentId": "other"})),
            ]
        };
        let write = |rows: &[Value]| fs::write(folder.join("agent-worker.jsonl"), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        write(&agent(json!(null)));
        let got = f.source.read_subagent_transcript(&session, &agent_item("toolu_x", Some("worker"))).await;
        let ids: Vec<_> = got.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s2:0", "s4:0"]);
        let output = got.iter().find(|i| i.id == "s2:0").unwrap();
        assert_eq!((output.status, output.exit_code), (c::ItemStatus::Completed, Some(0.0)));
        assert!(output.text.as_deref().unwrap().contains("[Screenshot]") && output.text.as_deref().unwrap().contains("listing"));
        assert!(got.last().unwrap().text.as_deref() == Some("All clear"));
        // Unchanged file: the same answer from memory; a grown file is read on.
        assert_eq!(f.source.read_subagent_transcript(&session, &agent_item("toolu_x", Some("worker"))).await, got);
        let mut more = agent(json!(null));
        more.insert(4, row("s5", "assistant", text("Later"), Some("s4"), json!({"isSidechain": true, "agentId": "worker"})));
        write(&more);
        assert!(f.source.read_subagent_transcript(&session, &agent_item("toolu_x", Some("worker"))).await.len() > got.len());
    }

    #[tokio::test]
    async fn finds_an_old_snapshots_agent_through_metadata_or_the_parent_result() {
        let f = fixture(&[
            row("u1", "user", json!("Start"), None, json!({})),
            row("a1", "assistant", json!([{"type": "tool_use", "id": "toolu_parent", "name": "Agent", "input": {}}]), Some("u1"), json!({})),
            row("r1", "user", json!([{"type": "tool_result", "tool_use_id": "toolu_parent", "content": "done"}]), Some("a1"), json!({"toolUseResult": {"agentId": "viaresult"}})),
        ]);
        let session = f.source.list(Default::default()).await.remove(0);
        let folder = f.project.join(SESSION).join("subagents");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("agent-viaresult.jsonl"), row("s1", "user", json!("Hello from result"), None, json!({"isSidechain": true})).to_string()).unwrap();
        let got = f.source.read_subagent_transcript(&session, &agent_item("toolu_parent", None)).await;
        assert_eq!(got.len(), 1);
        fs::write(folder.join("agent-viameta.meta.json"), json!({"toolUseId": "toolu_meta"}).to_string()).unwrap();
        fs::write(folder.join("agent-viameta.jsonl"), row("s1", "user", json!("Hello from meta"), None, json!({"isSidechain": true})).to_string()).unwrap();
        let got = f.source.read_subagent_transcript(&session, &agent_item("toolu_meta", None)).await;
        assert_eq!(got[0].text.as_deref(), Some("Hello from meta"));
    }

    #[tokio::test]
    async fn returns_no_transcript_for_missing_malformed_or_traversing_references() {
        let f = fixture(&[row("u1", "user", json!("Start"), None, json!({}))]);
        let session = f.source.list(Default::default()).await.remove(0);
        for reference in ["missing", "../escape", "a/b", "a b"] {
            assert!(f.source.read_subagent_transcript(&session, &agent_item("toolu_1", Some(reference))).await.is_empty(), "{reference}");
        }
        assert!(f.source.read_subagent_transcript(&session, &agent_item("toolu_1", None)).await.is_empty());
    }
}
