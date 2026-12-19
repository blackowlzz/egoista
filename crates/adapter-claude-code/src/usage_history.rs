//! Claude Code's local usage history: one JSONL transcript per session under `<config dir>/projects`
//! (port of `usage-history.ts`). Claude writes one line per content block, each repeating the
//! message's usage so far, so repeated snapshots of a message collapse to their maximum.
use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Local, TimeZone};
use egoista_proc::{
    usage_archive::{UsageArchive, UsageHistorySource, UsageLogReader, UsageReader, discover_jsonl_archive},
    usage_log::{Finished, LineMarker, UsageCheckpoint, UsageLogError, UsageLogParser, UsageLogRead, read_usage_log},
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The token counts of one record; JS numbers on the wire, so `f64`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalUsageTokens {
    /// Provider-reported input total before cached and cache-write input are separated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_input_tokens: Option<f64>,
    pub uncached_input_tokens: f64,
    pub cached_input_tokens: f64,
    pub cache_write5m_input_tokens: f64,
    pub cache_write1h_input_tokens: f64,
    pub output_tokens: f64,
    pub reasoning_tokens: f64,
    /// Provider-reported total when it is more authoritative than recomputing the parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed_tokens: Option<f64>,
    pub provider_reported_cost_usd: f64,
}

/// `LocalUsageRecord` of the TS contracts (`packages/contracts/src/usage-history.ts`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalUsageRecord {
    /// Local date, `YYYY-MM-DD`.
    pub date: String,
    pub model: String,
    pub session_id: String,
    pub long_context: bool,
    pub tokens: LocalUsageTokens,
}

/// Claude Code keeps one JSONL transcript per session under `<config dir>/projects`.
pub struct ClaudeUsageHistory;

pub static CLAUDE_USAGE_HISTORY: ClaudeUsageHistory = ClaudeUsageHistory;

impl UsageHistorySource<LocalUsageRecord> for ClaudeUsageHistory {
    fn provider(&self) -> &str {
        "claude-code"
    }

    fn label(&self) -> &str {
        "Claude Code"
    }

    fn root(&self, home: Option<&Path>) -> PathBuf {
        let home = home.map(Path::to_path_buf).unwrap_or_else(|| match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => dirs::home_dir().unwrap_or_default().join(".claude"),
        });
        home.join("projects")
    }

    fn discover(&self, root: PathBuf) -> BoxFuture<'static, io::Result<UsageArchive<LocalUsageRecord>>> {
        Box::pin(async move {
            let read: UsageReader<LocalUsageRecord> = Arc::new(|path| Box::pin(read_claude_usage_history(path)));
            let read_from: UsageLogReader<LocalUsageRecord> =
                Arc::new(|path, checkpoint| Box::pin(resume_claude_usage_history(path, checkpoint)));
            discover_jsonl_archive(&root, read, Some(read_from)).await
        })
    }
}

/// Reads Claude Code JSONL and collapses its repeated message snapshots.
pub async fn read_claude_usage_history(path: PathBuf) -> Result<Vec<LocalUsageRecord>, UsageLogError> {
    Ok(read_usage_log(path, Arc::new(ClaudeLogParser), None).await?.entries)
}

/// Reads only what a transcript gained since the checkpoint of an earlier read, when it can.
pub async fn resume_claude_usage_history(
    path: PathBuf,
    checkpoint: Option<UsageCheckpoint>,
) -> Result<UsageLogRead<LocalUsageRecord>, UsageLogError> {
    read_usage_log(path, Arc::new(ClaudeLogParser), checkpoint).await
}

/// How many of the latest messages a checkpoint remembers. Every repeat seen came within three
/// messages of the one before; a repeat further back than this would be counted twice.
const RECENT_MESSAGES: usize = 8;
const SAVED_STATE_VERSION: u64 = 1;
const UNKNOWN_MODEL: &str = "Unknown model";

/// Every message the transcript's lines so far carried usage for, by message id (in first-seen order).
struct ClaudeLogState {
    file_path: String,
    order: Vec<String>,
    messages: HashMap<String, LocalUsageRecord>,
    /// The latest message ids, oldest first.
    recent: VecDeque<String>,
    /// After a restore: the latest messages as the earlier read counted them.
    counted: HashMap<String, LocalUsageRecord>,
}

impl ClaudeLogState {
    fn new(path: &Path) -> Self {
        Self {
            file_path: path.to_string_lossy().into_owned(),
            order: Vec::new(),
            messages: HashMap::new(),
            recent: VecDeque::new(),
            counted: HashMap::new(),
        }
    }
}

struct ClaudeLogParser;

impl UsageLogParser for ClaudeLogParser {
    type Entry = LocalUsageRecord;
    type State = ClaudeLogState;

    fn create(&self, path: &Path) -> ClaudeLogState {
        ClaudeLogState::new(path)
    }

    fn restore(&self, saved: &Value, path: &Path) -> Option<ClaudeLogState> {
        let recent = saved.get("recent")?.as_array()?;
        if saved.get("version")?.as_u64()? != SAVED_STATE_VERSION || recent.len() > RECENT_MESSAGES {
            return None;
        }
        let parsed: Vec<(String, LocalUsageRecord)> = recent.iter().map(saved_message).collect::<Option<_>>()?;
        let mut state = ClaudeLogState::new(path);
        for (id, record) in parsed {
            state.order.push(id.clone());
            state.messages.insert(id.clone(), record.clone());
            state.recent.push_back(id.clone());
            state.counted.insert(id, record);
        }
        Some(state)
    }

    fn line(&self, state: &mut ClaudeLogState, line: &str) {
        parse_claude_line(state, line);
    }

    fn markers(&self) -> &[LineMarker] {
        static MARKERS: std::sync::OnceLock<Vec<LineMarker>> = std::sync::OnceLock::new();
        MARKERS.get_or_init(|| vec![LineMarker { bytes: br#""type":"assistant""#.to_vec(), max_bytes: None }])
    }

    fn finish(&self, state: ClaudeLogState) -> Option<Finished<LocalUsageRecord>> {
        let mut entries = Vec::new();
        for id in &state.order {
            let entry = &state.messages[id];
            if processed_tokens(entry) <= 0.0 {
                continue;
            }
            let counted = state.counted.get(id).filter(|counted| processed_tokens(counted) > 0.0);
            let Some(counted) = counted else {
                entries.push(entry.clone());
                continue;
            };
            // A later snapshot of a counted message adds only what it grew by, as long as it still
            // belongs to the same day, model, session and pricing.
            if attribution(entry) != attribution(counted) {
                return None;
            }
            let growth = token_growth(&entry.tokens, &counted.tokens);
            if growth_fields(&growth).iter().any(|count| *count > 0.0) {
                entries.push(LocalUsageRecord { tokens: growth, ..entry.clone() });
            }
        }
        let recent: Vec<Value> =
            state.recent.iter().filter_map(|id| state.messages.get(id).map(|entry| saved_value(id, entry))).collect();
        Some(Finished { entries, saved: Some(json!({ "version": SAVED_STATE_VERSION, "recent": recent })) })
    }
}

fn attribution(entry: &LocalUsageRecord) -> (String, String, String, bool, bool) {
    (
        entry.date.clone(),
        entry.model.clone(),
        entry.session_id.clone(),
        entry.long_context,
        entry.tokens.provider_reported_cost_usd > 0.0,
    )
}

fn growth_fields(tokens: &LocalUsageTokens) -> [f64; 7] {
    [
        tokens.uncached_input_tokens,
        tokens.cached_input_tokens,
        tokens.cache_write5m_input_tokens,
        tokens.cache_write1h_input_tokens,
        tokens.output_tokens,
        tokens.reasoning_tokens,
        tokens.provider_reported_cost_usd,
    ]
}

fn from_fields(f: [f64; 7]) -> LocalUsageTokens {
    LocalUsageTokens {
        observed_input_tokens: None,
        uncached_input_tokens: f[0],
        cached_input_tokens: f[1],
        cache_write5m_input_tokens: f[2],
        cache_write1h_input_tokens: f[3],
        output_tokens: f[4],
        reasoning_tokens: f[5],
        processed_tokens: None,
        provider_reported_cost_usd: f[6],
    }
}

/// Snapshots only ever raise a count, so every difference is zero or more.
fn token_growth(current: &LocalUsageTokens, counted: &LocalUsageTokens) -> LocalUsageTokens {
    let (c, k) = (growth_fields(current), growth_fields(counted));
    from_fields(std::array::from_fn(|i| c[i] - k[i]))
}

fn max_token_counts(left: &LocalUsageTokens, right: &LocalUsageTokens) -> LocalUsageTokens {
    let (l, r) = (growth_fields(left), growth_fields(right));
    from_fields(std::array::from_fn(|i| l[i].max(r[i])))
}

fn processed_tokens(entry: &LocalUsageRecord) -> f64 {
    let t = &entry.tokens;
    t.uncached_input_tokens + t.cached_input_tokens + t.cache_write5m_input_tokens + t.cache_write1h_input_tokens + t.output_tokens
}

/// A message as a checkpoint keeps it: id, then the record's fields in a fixed order.
fn saved_value(id: &str, entry: &LocalUsageRecord) -> Value {
    let [a, b, c, d, e, f, g] = growth_fields(&entry.tokens);
    json!([id, entry.date, entry.model, entry.session_id, entry.long_context, a, b, c, d, e, f, g])
}

fn saved_message(value: &Value) -> Option<(String, LocalUsageRecord)> {
    let list = value.as_array().filter(|list| list.len() == 12)?;
    let text = |i: usize| list[i].as_str().map(str::to_owned);
    let mut counts = [0.0; 7];
    for (slot, value) in counts.iter_mut().zip(&list[5..]) {
        *slot = value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)?;
    }
    let record = LocalUsageRecord {
        date: text(1)?,
        model: text(2)?,
        session_id: text(3)?,
        long_context: list[4].as_bool()?,
        tokens: from_fields(counts),
    };
    Some((text(0)?, record))
}

fn string_value(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn number_value(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).unwrap_or(0.0)
}

fn date_value(value: Option<&Value>) -> Option<DateTime<Local>> {
    match value? {
        Value::String(text) => {
            let parsed = DateTime::parse_from_rfc3339(text).ok()?;
            Some(parsed.with_timezone(&Local))
        }
        Value::Number(n) => Local.timestamp_millis_opt(n.as_f64()? as i64).single(),
        _ => None,
    }
}

fn parse_claude_line(state: &mut ClaudeLogState, line: &str) {
    if !line.contains(r#""type":"assistant""#) || !line.contains(r#""usage""#) {
        return;
    }
    let Ok(record) = serde_json::from_str::<Value>(line) else { return };
    let Some(record) = record.as_object() else { return };
    let Some(message) = record.get("message").and_then(Value::as_object) else { return };
    let Some(usage) = message.get("usage").and_then(Value::as_object) else { return };
    let Some(timestamp) = date_value(record.get("timestamp")) else { return };

    let message_id = string_value(message.get("id"))
        .or_else(|| string_value(record.get("uuid")))
        .unwrap_or_else(|| format!("{}:{}", state.file_path, timestamp.timestamp_millis()));
    let model = string_value(message.get("model")).unwrap_or_else(|| UNKNOWN_MODEL.to_owned());
    let session_id = string_value(record.get("sessionId"))
        .or_else(|| string_value(record.get("session_id")))
        .unwrap_or_else(|| state.file_path.clone());
    let cache_creation = number_value(usage.get("cache_creation_input_tokens"));
    let detail = usage.get("cache_creation").and_then(Value::as_object);
    let one_hour = number_value(detail.and_then(|d| d.get("ephemeral_1h_input_tokens")));
    let reported_five = number_value(detail.and_then(|d| d.get("ephemeral_5m_input_tokens")));
    let five_minutes = (reported_five + (cache_creation - one_hour - reported_five).max(0.0)).max(0.0);
    let input_tokens = number_value(usage.get("input_tokens"));
    let cached = number_value(usage.get("cache_read_input_tokens"));
    let cost = [usage.get("cost_usd"), record.get("costUSD"), record.get("cost_usd")]
        .into_iter()
        .find(|v| v.is_some_and(|v| !v.is_null()))
        .flatten();
    let candidate = LocalUsageRecord {
        date: timestamp.format("%Y-%m-%d").to_string(),
        model,
        session_id,
        long_context: input_tokens + cached + cache_creation > 272_000.0,
        tokens: from_fields([
            input_tokens,
            cached,
            five_minutes,
            one_hour,
            number_value(usage.get("output_tokens")),
            number_value(usage.get("reasoning_output_tokens")),
            number_value(cost),
        ]),
    };
    state.recent.retain(|id| *id != message_id);
    state.recent.push_back(message_id.clone());
    if state.recent.len() > RECENT_MESSAGES {
        state.recent.pop_front();
    }
    match state.messages.get_mut(&message_id) {
        None => {
            state.order.push(message_id.clone());
            state.messages.insert(message_id, candidate);
        }
        Some(prior) => {
            prior.tokens = max_token_counts(&prior.tokens, &candidate.tokens);
            if candidate.model != UNKNOWN_MODEL {
                prior.model = candidate.model;
            }
            prior.date = candidate.date;
            prior.session_id = candidate.session_id;
            prior.long_context = candidate.long_context;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io::Write};

    use super::*;

    const DAY: &str = "2026-08-08T10:00:00.000Z";
    const NEXT_DAY: &str = "2026-08-09T10:00:00.000Z";

    #[derive(Default)]
    struct Snap {
        id: &'static str,
        no_model: bool,
        timestamp: Option<&'static str>,
        input: u32,
        cached: u32,
        output: u32,
        cost: Option<f64>,
    }

    fn snapshot(s: Snap) -> Value {
        let mut message = json!({
            "id": s.id,
            "usage": {"input_tokens": s.input, "cache_read_input_tokens": s.cached, "output_tokens": s.output},
        });
        if !s.no_model {
            message["model"] = json!("claude-opus-5-5");
        }
        let mut record = json!({
            "type": "assistant",
            "uuid": format!("{}-{}", s.id, s.output),
            "timestamp": s.timestamp.unwrap_or(DAY),
            "sessionId": "session",
            "message": message,
        });
        if let Some(cost) = s.cost {
            record["costUSD"] = json!(cost);
        }
        record
    }

    fn snap(id: &'static str, input: u32, output: u32) -> Value {
        snapshot(Snap { id, input, output, ..Default::default() })
    }

    fn transcript() -> Vec<Value> {
        vec![
            json!({"type": "user", "timestamp": DAY, "message": {"role": "user", "content": "hello"}}),
            // One message written as three content blocks; the usage grows.
            snap("a", 100, 10),
            snap("a", 100, 40),
            snapshot(Snap { id: "a", input: 100, cached: 20, output: 90, ..Default::default() }),
            json!({"type": "user", "timestamp": DAY, "message": {"role": "user", "content": "tool result"}}),
            snapshot(Snap { id: "b", input: 5, cached: 3_000, output: 7, ..Default::default() }),
            // The model is only known from the second snapshot.
            snapshot(Snap { id: "c", no_model: true, input: 50, output: 5, ..Default::default() }),
            snap("c", 50, 9),
            // The second snapshot lands on the next day, which moves the whole message.
            snap("d", 60, 6),
            snapshot(Snap { id: "d", timestamp: Some(NEXT_DAY), input: 60, output: 8, ..Default::default() }),
            snapshot(Snap { id: "e", input: 300_000, output: 1, cost: Some(0.25), ..Default::default() }),
            snapshot(Snap { id: "e", input: 300_000, output: 3, cost: Some(0.5), ..Default::default() }),
            snap("f", 0, 0),
            snap("f", 8, 2),
        ]
    }

    fn json_lines(records: &[Value]) -> String {
        records.iter().map(|r| format!("{r}\n")).collect()
    }

    fn transcript_file(dir: &Path, records: &[Value]) -> PathBuf {
        let path = dir.join("session.jsonl");
        std::fs::write(&path, json_lines(records)).unwrap();
        path
    }

    fn append(path: &Path, records: &[Value]) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(json_lines(records).as_bytes()).unwrap();
    }

    /// Token totals per day, model, session and long-context flag, the way the usage index merges them.
    fn summed(entries: &[LocalUsageRecord]) -> BTreeMap<String, BTreeMap<String, i64>> {
        let mut totals: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
        for entry in entries {
            let key = format!("{}|{}|{}|{}", entry.date, entry.model, entry.session_id, entry.long_context);
            let sums = totals.entry(key).or_default();
            let Value::Object(tokens) = serde_json::to_value(&entry.tokens).unwrap() else { unreachable!() };
            for (field, value) in tokens {
                // Cost is a fraction; scale it so sums compare exactly.
                let scaled = (value.as_f64().unwrap() * 1000.0).round() as i64;
                *sums.entry(field).or_default() += scaled;
            }
        }
        totals
    }

    #[test]
    fn reads_transcripts_from_the_projects_folder_of_the_given_home_or_config_dir() {
        let account = std::env::temp_dir().join("claude-account");
        assert_eq!(CLAUDE_USAGE_HISTORY.root(Some(&account)), account.join("projects"));
        assert_eq!(CLAUDE_USAGE_HISTORY.provider(), "claude-code");
    }

    #[tokio::test]
    async fn lists_every_session_transcript_below_the_projects_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("project")).unwrap();
        std::fs::write(dir.path().join("project").join("session.jsonl"), "{}\n").unwrap();
        let archive = CLAUDE_USAGE_HISTORY.discover(dir.path().to_path_buf()).await.unwrap();
        assert!(archive.available);
        assert_eq!(archive.files.len(), 1);
        assert_eq!(archive.files[0].path.file_name().unwrap(), "session.jsonl");
        assert!(archive.files[0].read_from.is_some());
    }

    #[tokio::test]
    async fn adds_up_to_a_full_read_wherever_the_transcript_was_cut() {
        let records = transcript();
        let dir = tempfile::tempdir().unwrap();
        let full = read_claude_usage_history(transcript_file(dir.path(), &records)).await.unwrap();
        let mut started_over = Vec::new();
        for cut in 1..records.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = transcript_file(dir.path(), &records[..cut]);
            let first = resume_claude_usage_history(path.clone(), None).await.unwrap();
            assert!(first.checkpoint.is_some(), "cut after line {cut}");
            append(&path, &records[cut..]);
            let second = resume_claude_usage_history(path, first.checkpoint.clone()).await.unwrap();
            let combined: Vec<LocalUsageRecord> =
                if second.appended { first.entries.iter().chain(&second.entries).cloned().collect() } else { second.entries.clone() };
            assert_eq!(summed(&combined), summed(&full), "cut after line {cut}");
            if !second.appended {
                started_over.push(cut);
            }
        }
        // Only cuts between snapshots that move a counted message to another model or day start over.
        assert_eq!(started_over, [7, 9]);
    }

    #[tokio::test]
    async fn remembers_enough_recent_messages_for_a_snapshot_repeated_a_few_messages_later() {
        let mut records = vec![snap("early", 100, 10)];
        records.extend((0..7).map(|i| snapshot(Snap { id: Box::leak(format!("between-{i}").into_boxed_str()), input: 1, output: 1, ..Default::default() })));
        records.push(snap("early", 100, 30));
        let dir = tempfile::tempdir().unwrap();
        let path = transcript_file(dir.path(), &records[..records.len() - 1]);
        let first = resume_claude_usage_history(path.clone(), None).await.unwrap();
        append(&path, &records[records.len() - 1..]);
        let second = resume_claude_usage_history(path.clone(), first.checkpoint.clone()).await.unwrap();
        assert!(second.appended);
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].tokens.output_tokens, 20.0);
        let combined: Vec<_> = first.entries.iter().chain(&second.entries).cloned().collect();
        assert_eq!(summed(&combined), summed(&read_claude_usage_history(path).await.unwrap()));
    }

    #[tokio::test]
    async fn reads_the_whole_transcript_again_when_its_saved_state_is_not_one_it_wrote() {
        let records = transcript();
        let dir = tempfile::tempdir().unwrap();
        let path = transcript_file(dir.path(), &records[..3]);
        let checkpoint = resume_claude_usage_history(path.clone(), None).await.unwrap().checkpoint.unwrap();
        append(&path, &records[3..]);
        let expected = summed(&read_claude_usage_history(path.clone()).await.unwrap());
        for state in [json!({"version": 99}), json!({"version": 1, "recent": [["a", "not a record"]]})] {
            let again = resume_claude_usage_history(path.clone(), Some(UsageCheckpoint { state, ..checkpoint.clone() })).await.unwrap();
            assert!(!again.appended);
            assert_eq!(summed(&again.entries), expected);
        }
    }
}
