//! Sessions with a turn running in a Claude Code CLI right now. Each running CLI keeps a
//! small file, `<config>/sessions/<pid>.json`, with its session id and `status`: "busy"
//! while a turn runs, "idle" while it waits for the user. A CLI that crashed leaves its file
//! behind, so its process must still be alive and the session (its transcript, or one of
//! its sub-agents') must have been written within the quiet time.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long a busy session may go without writing before its turn counts as stopped. A CLI
/// killed mid-turn leaves its file saying "busy", and the system later gives its process id to
/// another process, so a running process alone does not prove the turn still runs.
pub const CLAUDE_QUIET_MS: f64 = 30.0 * 60_000.0;

/// A saved session with a turn running right now in another app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderLiveSession {
    pub id: String,
    /// Changes whenever the session's saved transcript changes.
    pub fingerprint: String,
}

pub fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

pub fn mtime_ms(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

fn is_record_name(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
}

/// `transcripts` names where a session's saved transcript may be, likeliest first; the
/// fingerprint is that file's size and time, so the server reads it again as it grows. `now`
/// is the clock (ms since the epoch) that decides what is recent; tests pass their own.
pub fn live_claude_sessions(
    config_dir: &Path,
    transcripts: &dyn Fn(&str, Option<&str>) -> Vec<PathBuf>,
    now: f64,
) -> Vec<ProviderLiveSession> {
    let folder = config_dir.join("sessions");
    let Ok(names) = fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut live: HashMap<String, ProviderLiveSession> = HashMap::new();
    for entry in names.flatten() {
        if !entry.file_name().to_str().is_some_and(is_record_name) {
            continue;
        }
        let record_file = entry.path();
        let Some(record) = fs::read_to_string(&record_file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        let written = fs::metadata(&record_file).ok().map(|m| mtime_ms(&m));
        let (Some(session_id), Some(pid)) =
            (record.get("sessionId").and_then(Value::as_str), record.get("pid").and_then(Value::as_f64))
        else {
            continue;
        };
        if record.get("status").and_then(Value::as_str) != Some("busy") || !process_alive_f64(pid) {
            continue;
        }
        let cwd = record.get("cwd").and_then(Value::as_str);
        let mut info = None;
        let mut transcript = None;
        for file in transcripts(session_id, cwd) {
            if let Ok(meta) = fs::metadata(&file) {
                info = Some(meta);
                transcript = Some(file);
                break;
            }
        }
        let updated_at = record.get("updatedAt");
        let recorded = match updated_at {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis() as f64),
            _ => None,
        };
        let mut last = written
            .unwrap_or(0.0)
            .max(info.as_ref().map_or(0.0, mtime_ms))
            .max(recorded.unwrap_or(0.0));
        // A sub-agent writes its own transcript, not the session's.
        if now - last > CLAUDE_QUIET_MS
            && let Some(transcript) = &transcript
        {
            last = last.max(last_subagent_write(transcript, session_id));
        }
        if now - last > CLAUDE_QUIET_MS {
            continue;
        }
        let fingerprint = match &info {
            Some(meta) => format!("{}:{}", meta.len(), mtime_ms(meta)),
            None => format!("status:{}", updated_at.map_or("undefined".to_string(), |v| v.to_string().trim_matches('"').to_string())),
        };
        live.insert(session_id.to_string(), ProviderLiveSession { id: session_id.to_string(), fingerprint });
    }
    live.into_values().collect()
}

/// When a sub-agent of the session last wrote: `<session>/subagents/*.jsonl` beside its transcript.
fn last_subagent_write(transcript: &Path, session_id: &str) -> f64 {
    let folder = transcript.parent().unwrap_or(Path::new("")).join(session_id).join("subagents");
    let Ok(names) = fs::read_dir(folder) else {
        return 0.0;
    };
    names
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| mtime_ms(&m))
        .fold(0.0, f64::max)
}

/// Claude Code names a project's transcript folder after its path, every other character a dash.
pub fn claude_project_folder(cwd: &str) -> String {
    // Per UTF-16 unit, as Claude Code (a JS program) does: a character outside the BMP is two dashes.
    cwd.chars()
        .flat_map(|c| if c.is_ascii_alphanumeric() { vec![c] } else { vec!['-'; c.len_utf16()] })
        .collect()
}

fn process_alive_f64(pid: f64) -> bool {
    pid.fract() == 0.0 && pid > 0.0 && pid <= f64::from(i32::MAX) && process_alive(pid as u32)
}

/// Whether a process with this id runs; one owned by another user counts.
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// Windows has no cheap equivalent without a binding; the quiet window bounds a stale record.
#[cfg(not(unix))]
pub fn process_alive(pid: u32) -> bool {
    pid > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::File;
    use std::time::Duration;

    fn config(records: &[Value]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sessions")).unwrap();
        for (index, record) in records.iter().enumerate() {
            fs::write(root.path().join("sessions").join(format!("{}.json", index + 100)), record.to_string()).unwrap();
        }
        root
    }

    fn set_age(file: &Path, minutes: u64) {
        let time = SystemTime::now() - Duration::from_secs(minutes * 60);
        File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
    }

    fn lookup(root: &Path) -> impl Fn(&str, Option<&str>) -> Vec<PathBuf> + '_ {
        move |id, cwd| cwd.map(|c| vec![root.join("projects").join(claude_project_folder(c)).join(format!("{id}.jsonl"))]).unwrap_or_default()
    }

    #[test]
    fn are_the_busy_ones_whose_cli_still_runs() {
        let dead = 2u32.pow(22) + 12345;
        assert!(!process_alive(dead));
        let me = std::process::id();
        let root = config(&[
            json!({"pid": me, "sessionId": "busy", "status": "busy", "cwd": "/work/site"}),
            json!({"pid": me, "sessionId": "waiting", "status": "idle"}),
            json!({"pid": dead, "sessionId": "crashed", "status": "busy"}),
        ]);
        fs::write(root.path().join("sessions").join("100.abc.key"), "key").unwrap();
        let live = live_claude_sessions(root.path(), &|_, _| vec![], now_ms());
        assert_eq!(live.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["busy"]);
    }

    #[test]
    fn fingerprints_the_transcript_so_it_is_read_again_as_it_grows() {
        let root = config(&[json!({"pid": std::process::id(), "sessionId": "busy", "status": "busy", "cwd": "/work/site"})]);
        let folder = root.path().join("projects").join(claude_project_folder("/work/site"));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("busy.jsonl");
        fs::write(&file, "{}\n").unwrap();
        let find = lookup(root.path());
        let first = live_claude_sessions(root.path(), &find, now_ms());
        fs::write(&file, "{}\n{}\n").unwrap();
        let second = live_claude_sessions(root.path(), &find, now_ms());
        assert!(first[0].fingerprint.starts_with("3:"));
        assert!(second[0].fingerprint.starts_with("6:"));
    }

    #[test]
    fn keeps_a_busy_session_through_a_silent_tool_call_but_not_past_the_quiet_time() {
        let root = config(&[json!({"pid": std::process::id(), "sessionId": "working", "status": "busy", "cwd": "/work/site"})]);
        let record = root.path().join("sessions").join("100.json");
        let folder = root.path().join("projects").join(claude_project_folder("/work/site"));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("working.jsonl");
        fs::write(&file, "{}\n").unwrap();
        let find = lookup(root.path());
        let listed = || live_claude_sessions(root.path(), &find, now_ms()).len();
        for f in [&file, &record] {
            set_age(f, 10);
        }
        assert_eq!(listed(), 1);
        for f in [&file, &record] {
            set_age(f, 31);
        }
        assert_eq!(listed(), 0);
        // A sub-agent writes beside the session, not into its transcript.
        let subagents = folder.join("working").join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        let agent = subagents.join("agent-x.jsonl");
        fs::write(&agent, "{}\n").unwrap();
        for f in [&file, &record] {
            set_age(f, 60);
        }
        set_age(&agent, 1);
        assert_eq!(listed(), 1);
        set_age(&agent, 31);
        assert_eq!(listed(), 0);
    }

    #[test]
    fn names_a_project_folder_the_way_claude_code_does() {
        assert_eq!(claude_project_folder("/Users/me/Developer/harness"), "-Users-me-Developer-harness");
        assert_eq!(claude_project_folder("C:\\work\\my site"), "C--work-my-site");
    }

    #[test]
    fn are_none_without_a_sessions_folder() {
        let missing = std::env::temp_dir().join("no-such-claude-config");
        assert!(live_claude_sessions(&missing, &|_, _| vec![], now_ms()).is_empty());
    }
}
