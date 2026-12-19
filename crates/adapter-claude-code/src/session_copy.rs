//! Copies a saved session into a config folder as a new session, as
//! `claude --resume <id> --fork-session --session-id <new>` does: the same records, each
//! naming the new session. Claude Code 2.1.306 writes its fork only with the first prompt, so a
//! session forked that way and stopped before then resumes empty; this copy exists at once.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::history::{ClaudeHistoryOptions, LineReader, find_claude_session_file};

/// Claude Code 2.1.306 shortens a longer folder name with a hash of its own.
const PROJECT_FOLDER_LENGTH: usize = 200;

/// The folder under `projects` where Claude Code saves the sessions of a working directory:
/// its real path, every character but a letter or digit made "-". `None` for a name long
/// enough to be shortened.
pub fn claude_project_folder(cwd: &Path) -> Option<String> {
    let mut real = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    // Claude Code names a folder that is gone by the path it was given.
    if let Ok(resolved) = fs::canonicalize(&real) {
        real = resolved;
    }
    let text = real.to_string_lossy();
    #[cfg(target_os = "windows")]
    let text = std::borrow::Cow::Owned(text.trim_start_matches(r"\\?\").to_string());
    // Per UTF-16 unit, as the JS original: a character outside the BMP is two dashes.
    let name: String =
        text.chars().flat_map(|c| if c.is_ascii_alphanumeric() { vec![c] } else { vec!['-'; c.len_utf16()] }).collect();
    (name.encode_utf16().count() <= PROJECT_FOLDER_LENGTH).then_some(name)
}

/// Writes session `source` found in `from_home` into `config_dir` as session `session_id`
/// for `cwd`. `from_home` and `config_dir` may be the same folder, or two accounts' folders.
/// Resolves the copy's path, or `None` when `from_home` holds no transcript of the session.
pub async fn copy_claude_session(
    source: &str,
    from_home: &Path,
    config_dir: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<Option<PathBuf>, String> {
    let (source, from, to, new_id, cwd) =
        (source.to_string(), from_home.to_path_buf(), config_dir.to_path_buf(), session_id.to_string(), cwd.to_path_buf());
    tokio::task::spawn_blocking(move || copy_blocking(&source, &from, &to, &new_id, &cwd)).await.map_err(|e| e.to_string())?
}

fn copy_blocking(source_id: &str, from: &Path, to: &Path, new_id: &str, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let options = ClaudeHistoryOptions { config_dir: Some(from.to_path_buf()), now: None };
    let Some(source) = find_claude_session_file(source_id, &options) else { return Ok(None) };
    let project = claude_project_folder(cwd).ok_or("The working folder path is too long to carry on.")?;
    let folder = std::path::absolute(to).map_err(|e| e.to_string())?.join("projects").join(project);
    let target = folder.join(format!("{new_id}.jsonl"));
    // Written beside its final name, so a reader never meets half a transcript.
    let partial = folder.join(format!(".{new_id}.{}.partial", uuid::Uuid::new_v4()));
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut output = std::io::BufWriter::new(options.open(&partial)?);
        let named = format!("\"sessionId\":\"{source_id}\"");
        for line in LineReader::new(fs::File::open(&source)?) {
            let line = line?;
            output.write_all(&renamed(&line, &named, source_id, new_id))?;
            output.write_all(b"\n")?;
        }
        output.flush()?;
        drop(output);
        fs::rename(&partial, &target)
    })();
    match result {
        Ok(()) => Ok(Some(target)),
        Err(error) => {
            let _ = fs::remove_file(&partial);
            Err(error.to_string())
        }
    }
}

fn renamed(line: &[u8], named: &str, source_id: &str, new_id: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(line);
    if !text.contains(named) {
        return line.to_vec();
    }
    // A record cut short by a concurrent write is copied as it is; Claude Code skips it.
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(mut record)) if record.get("sessionId").and_then(Value::as_str) == Some(source_id) => {
            record.insert("sessionId".into(), Value::String(new_id.to_string()));
            Value::Object(record).to_string().into_bytes()
        }
        _ => line.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SOURCE: &str = "dd489c1a-1b5d-4392-b663-d5525ee8196f";
    const COPY: &str = "9628ea7a-1922-4f86-a6a1-a11beeee1e98";

    #[tokio::test]
    async fn writes_the_transcript_into_another_config_folder_as_a_new_session() {
        let (from, to, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = from.path().join("projects").join("-elsewhere");
        fs::create_dir_all(&project).unwrap();
        let transcript = [
            json!({"type": "ai-title", "aiTitle": "Codeword", "sessionId": SOURCE}),
            json!({"parentUuid": null, "type": "user", "uuid": "a1", "cwd": "/repo", "sessionId": SOURCE,
                "message": {"role": "user", "content": format!("Remember PLUM-42. \"sessionId\":\"{SOURCE}\" is quoted here.")}}),
            json!({"parentUuid": "a1", "type": "assistant", "uuid": "a2", "sessionId": SOURCE, "message": {"content": []}}),
        ];
        let mut text: String = transcript.iter().map(|r| format!("{r}\n")).collect();
        text.push_str("{\"type\":\"user\",\"sessi\n");
        fs::write(project.join(format!("{SOURCE}.jsonl")), text).unwrap();

        let copy = copy_claude_session(SOURCE, from.path(), to.path(), COPY, cwd.path()).await.unwrap().unwrap();
        assert_eq!(copy, to.path().join("projects").join(claude_project_folder(cwd.path()).unwrap()).join(format!("{COPY}.jsonl")));
        let copied = fs::read_to_string(&copy).unwrap();
        let lines: Vec<&str> = copied.split('\n').collect();
        for (line, record) in lines.iter().zip(&transcript) {
            let mut expected = record.clone();
            expected["sessionId"] = json!(COPY);
            assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected);
        }
        // A cut-off record stays as Claude Code wrote it; the file still ends its last line.
        assert_eq!(&lines[3..], ["{\"type\":\"user\",\"sessi", ""]);
        assert_eq!(fs::read_dir(copy.parent().unwrap()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn copies_nothing_when_the_folder_holds_no_transcript_of_the_session() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_eq!(copy_claude_session(SOURCE, from.path(), to.path(), COPY, to.path()).await, Ok(None));
        assert_eq!(fs::read_dir(to.path()).unwrap().count(), 0);
    }

    #[test]
    fn names_a_project_folder_as_claude_code_does() {
        let cwd = tempfile::tempdir().unwrap();
        fs::create_dir(cwd.path().join("my app.v2")).unwrap();
        let base = claude_project_folder(cwd.path()).unwrap();
        assert!(base.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert_eq!(claude_project_folder(&cwd.path().join("my app.v2")).unwrap(), format!("{base}-my-app-v2"));
        assert_eq!(claude_project_folder(&cwd.path().join("x".repeat(200))), None);
    }
}
