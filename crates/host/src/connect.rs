//! Settings' Connections and Skills: the MCP servers Claude Code connects to (asked of a
//! running `claude` over its control messages), adding and removing them (`claude mcp`), and
//! the skills and commands in `~/.claude` and a project's `.claude`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::collate;
use crate::seat::Seat;
use crate::tools::{JsonLines, RunOptions, one_at_a_time, run_tool};

const CONNECT: Duration = Duration::from_millis(9_000);
const POLL: Duration = Duration::from_millis(600);
const ASK: Duration = Duration::from_secs(20);

/// One MCP server as Claude Code reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServer {
    pub name: String,
    pub scope: &'static str,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<u64>,
}

fn str_of(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn detail_of(config: &Map<String, Value>) -> String {
    let url = str_of(config.get("url"));
    if !url.is_empty() {
        return url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| match u.port() {
                Some(port) => format!("{h}:{port}"),
                None => h.to_owned(),
            }))
            .unwrap_or_default();
    }
    let command = str_of(config.get("command"));
    let first = command.split_whitespace().next().unwrap_or("");
    // `basename` in either separator, as node's on the platform the command was written for.
    first.rsplit(['/', '\\']).next().unwrap_or("").to_owned()
}

fn scope_of(scope: &str, name: &str) -> &'static str {
    match scope {
        "user" => "user",
        "project" => "project",
        "local" => "local",
        "dynamic" => "other",
        "enterprise" | "managed" => "managed",
        "claudeai" | "claude.ai" => "claude.ai",
        _ if scope.starts_with("plugin") || name.starts_with("plugin:") => "plugin",
        _ => "other",
    }
}

pub(crate) fn server_of(raw: &Value) -> Option<McpServer> {
    let row = raw.as_object()?;
    let name = str_of(row.get("name"));
    if name.is_empty() {
        return None;
    }
    let empty = Map::new();
    let config = row.get("config").and_then(Value::as_object).unwrap_or(&empty);
    let scope = match str_of(row.get("scope")) {
        "" => str_of(config.get("scope")),
        scope => scope,
    };
    let status = str_of(row.get("status"));
    let kind = str_of(config.get("type"));
    let tools = match row.get("tools") {
        Some(Value::Array(list)) => Some(list.len() as f64),
        _ => row.get("toolCount").and_then(Value::as_f64),
    };
    let error = str_of(row.get("error")).split('\n').next().map(|l| crate::cut(l, 200)).filter(|e| !e.is_empty());
    let detail = detail_of(config);
    Some(McpServer {
        name: crate::cut(name, 80),
        scope: scope_of(scope, name),
        status: match status {
            "connected" => "connected",
            "failed" => "failed",
            "needs-auth" => "needs-auth",
            "pending" => "pending",
            "disabled" => "disabled",
            _ => "failed",
        },
        transport: match kind {
            "stdio" => Some("stdio"),
            "http" => Some("http"),
            "sse" => Some("sse"),
            "" => None,
            _ => Some("other"),
        },
        detail: (!detail.is_empty()).then_some(detail),
        error,
        tools: tools.filter(|t| t.is_finite() && *t >= 0.0).map(|t| t as u64),
    })
}

fn seat_env(seat: &Seat) -> Vec<(String, String)> {
    seat.dir.iter().map(|dir| ("CLAUDE_CONFIG_DIR".to_owned(), dir.to_string_lossy().into_owned())).collect()
}

fn working_dir(cwd: &str) -> PathBuf {
    if cwd.is_empty() { crate::home_dir() } else { PathBuf::from(cwd) }
}

/// Asks a running Claude Code one control request and waits for its answer.
async fn ask(lines: &mut JsonLines, serial: &mut u64, request: Value) -> Result<Map<String, Value>, String> {
    *serial += 1;
    let id = format!("yolren-{serial}");
    if !lines.write(&json!({ "type": "control_request", "request_id": id, "request": request })).await {
        return Err("Claude Code stopped".to_owned());
    }
    let waiting = async {
        loop {
            let Some(message) = lines.messages.recv().await else {
                return Err("Claude Code stopped".to_owned());
            };
            if str_of(message.get("type")) != "control_response" {
                continue;
            }
            let Some(response) = message.get("response").and_then(Value::as_object) else { continue };
            if str_of(response.get("request_id")) != id {
                continue;
            }
            return Ok(response.get("response").and_then(Value::as_object).cloned().unwrap_or_default());
        }
    };
    match tokio::time::timeout(ASK, waiting).await {
        Ok(answer) => answer,
        Err(_) => Err("Asking Claude Code took too long".to_owned()),
    }
}

/// The MCP servers Claude Code connects to in a folder, waiting up to nine seconds for those
/// still connecting.
pub async fn list_servers(seat: &Seat, cwd: &str) -> Result<Vec<McpServer>, String> {
    one_at_a_time(&seat.key, async {
        let args: Vec<String> = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let mut lines = JsonLines::start(&seat.tool, &args, &seat_env(seat), Some(&working_dir(cwd))).map_err(|e| e.to_string())?;
        let mut serial = 0;
        let asked = async {
            ask(&mut lines, &mut serial, json!({ "subtype": "initialize" })).await?;
            let until = Instant::now() + CONNECT;
            loop {
                let answer = ask(&mut lines, &mut serial, json!({ "subtype": "mcp_status" })).await?;
                let servers: Vec<McpServer> =
                    answer.get("mcpServers").and_then(Value::as_array).into_iter().flatten().filter_map(server_of).collect();
                if !servers.iter().any(|one| one.status == "pending") || Instant::now() > until {
                    return Ok(servers);
                }
                tokio::time::sleep(POLL).await;
            }
        }
        .await;
        lines.close(false).await;
        asked
    })
    .await
}

/// Splits a command line into words, honouring single and double quotes.
pub fn words_of(line: &str) -> Vec<String> {
    let pattern = regex::Regex::new(r#""([^"]*)"|'([^']*)'|(\S+)"#).expect("pattern");
    pattern
        .captures_iter(line)
        .map(|c| c.get(1).or(c.get(2)).or(c.get(3)).map_or("", |m| m.as_str()).to_owned())
        .collect()
}

fn valid_name(name: &str) -> bool {
    regex::Regex::new(r"^[\w.-]{1,64}$").expect("pattern").is_match(name) && name.is_ascii()
}

fn last_line(text: &str) -> String {
    crate::cut(text.trim().split('\n').rfind(|l| !l.trim().is_empty()).unwrap_or(""), 200)
}

/// Adds an MCP server through `claude mcp add`; None when it worked, else why not.
pub async fn add_server(
    seat: &Seat,
    cwd: &str,
    name: &str,
    scope: &str,
    transport: &str,
    target: &str,
) -> Option<String> {
    if !valid_name(name) {
        return Some("A name is letters, numbers, dots, dashes and underscores.".to_owned());
    }
    if scope != "user" && cwd.is_empty() {
        return Some("Open a folder to add a server to it.".to_owned());
    }
    let mut args: Vec<String> = vec!["mcp".into(), "add".into(), "--scope".into(), scope.into()];
    if transport == "http" {
        let url = target.trim();
        if !regex::Regex::new(r"(?i)^https?://\S+$").expect("pattern").is_match(url) {
            return Some("An address starts with https:// or http://.".to_owned());
        }
        args.extend(["--transport".into(), "http".into(), name.into(), url.into()]);
    } else {
        let words = words_of(target.trim());
        if words.is_empty() {
            return Some("Say the command that starts the server.".to_owned());
        }
        args.extend([name.to_owned(), "--".to_owned()]);
        args.extend(words);
    }
    let options = RunOptions { env: seat_env(seat), timeout: Some(ASK), cwd: Some(working_dir(cwd)) };
    let done = one_at_a_time(&seat.key, run_tool(&seat.tool, &args, options)).await;
    if done.code == Some(0) {
        return None;
    }
    let said = last_line(if done.stderr.is_empty() { &done.stdout } else { &done.stderr });
    Some(if said.is_empty() { "Claude Code couldn’t add it.".to_owned() } else { said })
}

/// Removes an MCP server through `claude mcp remove`; None when it worked.
pub async fn remove_server(seat: &Seat, cwd: &str, name: &str, scope: &str) -> Option<String> {
    if !valid_name(name.strip_prefix("plugin:").unwrap_or(name)) {
        return Some("That server can’t be removed here.".to_owned());
    }
    let args: Vec<String> = vec!["mcp".into(), "remove".into(), name.into(), "--scope".into(), scope.into()];
    let options = RunOptions { env: seat_env(seat), timeout: Some(ASK), cwd: Some(working_dir(cwd)) };
    let done = one_at_a_time(&seat.key, run_tool(&seat.tool, &args, options)).await;
    if done.code == Some(0) {
        return None;
    }
    let said = last_line(if done.stderr.is_empty() { &done.stdout } else { &done.stderr });
    Some(if said.is_empty() { "Claude Code couldn’t remove it.".to_owned() } else { said })
}

/// A skill or a slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: String,
    pub r#where: &'static str,
    pub kind: &'static str,
}

fn config_dir(seat: Option<&Seat>) -> PathBuf {
    seat.and_then(|s| s.dir.clone()).unwrap_or_else(|| crate::home_dir().join(".claude"))
}

/// `name` and `description` from a file's front matter.
fn front_of(text: &str) -> (Option<String>, Option<String>) {
    let top = regex::Regex::new(r"^---\r?\n([\s\S]*?)\r?\n---")
        .expect("pattern")
        .captures(text)
        .map(|c| c[1].to_owned())
        .unwrap_or_default();
    let read = |key: &str| {
        let line = regex::Regex::new(&format!(r"(?m)^{key}:[ \t]*(.*)$"))
            .expect("pattern")
            .captures(&top)
            .map(|c| c[1].trim().to_owned())
            .unwrap_or_default();
        let line = line.strip_prefix(['"', '\'']).unwrap_or(&line);
        let line = line.strip_suffix(['"', '\'']).unwrap_or(line);
        (!line.is_empty()).then(|| line.to_owned())
    };
    (read("name"), read("description"))
}

fn front_matter() -> &'static regex::Regex {
    static FRONT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    FRONT.get_or_init(|| regex::Regex::new(r"^---[\s\S]*?---").expect("pattern"))
}

fn head(text: &str) -> &str {
    let mut end = text.len().min(8000);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn skills_in(base: &Path, where_: &'static str) -> Vec<Skill> {
    let mut found = Vec::new();
    let entries = |path: &Path| -> Vec<std::fs::DirEntry> {
        std::fs::read_dir(path).map(|d| d.flatten().collect()).unwrap_or_default()
    };
    for entry in entries(&base.join("skills")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() || name.starts_with('.') {
            continue;
        }
        let folder = base.join("skills").join(&name);
        let Ok(text) = std::fs::read_to_string(folder.join("SKILL.md")) else { continue };
        let (front_name, description) = front_of(head(&text));
        found.push(Skill {
            name: crate::cut(&front_name.unwrap_or(name), 80),
            description: crate::cut(&description.unwrap_or_default(), 400),
            path: folder.to_string_lossy().into_owned(),
            r#where: where_,
            kind: "skill",
        });
    }
    let commands = base.join("commands");
    for entry in entries(&commands) {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let files: Vec<(PathBuf, String, bool)> = if entry.path().is_dir() {
            entries(&commands.join(&entry_name))
                .into_iter()
                .map(|one| {
                    let leaf = one.file_name().to_string_lossy().into_owned();
                    (commands.join(&entry_name).join(&leaf), format!("{entry_name}:{leaf}"), one.path().is_file())
                })
                .collect()
        } else {
            vec![(commands.join(&entry_name), entry_name.clone(), entry.path().is_file())]
        };
        for (file, name, ok) in files {
            if !ok || !name.ends_with(".md") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let (_, description) = front_of(head(&text));
            let body = front_matter().replace(&text, "");
            let first = body.split('\n').find(|l| !l.trim().is_empty()).map(|l| l.trim_start_matches('#').trim_start().to_owned());
            found.push(Skill {
                name: crate::cut(&name[..name.len() - 3], 80),
                description: crate::cut(&description.or(first).unwrap_or_default(), 400),
                path: file.to_string_lossy().into_owned(),
                r#where: where_,
                kind: "command",
            });
        }
    }
    found
}

/// The project's skills and commands, then yours, each by name.
pub async fn list_skills(seat: Option<&Seat>, cwd: &str) -> Vec<Skill> {
    let mine = config_dir(seat);
    let theirs = (!cwd.is_empty()).then(|| Path::new(cwd).join(".claude"));
    tokio::task::spawn_blocking(move || {
        let sorted = |mut list: Vec<Skill>| {
            list.sort_by(|a, b| collate::base(&a.name, &b.name));
            list
        };
        let mut all = theirs.map(|t| sorted(skills_in(&t, "project"))).unwrap_or_default();
        all.extend(sorted(skills_in(&mine, "user")));
        all
    })
    .await
    .unwrap_or_default()
}

/// The answer to `skills.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct MadeSkill {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Makes a new skill folder with a `SKILL.md` to fill in.
pub async fn create_skill(seat: Option<&Seat>, cwd: &str, where_: &str, name: &str, description: &str) -> MadeSkill {
    let error = |e: String| MadeSkill { path: None, error: Some(e) };
    let lowered = name.trim().to_lowercase();
    let slug = regex::Regex::new(r"[^a-z0-9]+").expect("pattern").replace_all(&lowered, "-");
    let slug = crate::cut(slug.trim_matches('-'), 64);
    if slug.is_empty() {
        return error("Give it a name.".into());
    }
    if where_ == "project" && cwd.is_empty() {
        return error("Open a folder to add a skill to it.".into());
    }
    let base = if where_ == "user" { config_dir(seat) } else { Path::new(cwd).join(".claude") };
    let folder = base.join("skills").join(&slug);
    if tokio::fs::create_dir_all(base.join("skills")).await.is_err() || tokio::fs::create_dir(&folder).await.is_err() {
        return error(format!("There's already a skill called {slug}."));
    }
    let tidy = regex::Regex::new(r"\s+").expect("pattern").replace_all(description.trim(), " ");
    let about = crate::cut(&tidy, 300);
    let about = if about.is_empty() { format!("What {slug} does, and when to use it.") } else { about };
    let file = folder.join("SKILL.md");
    let text = format!(
        "---\nname: {slug}\ndescription: {about}\n---\n\n# {}\n\nWrite the steps the agent should follow here.\n",
        name.trim()
    );
    let written = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&file).await;
    match written {
        Ok(mut handle) => {
            use tokio::io::AsyncWriteExt;
            // A tokio file writes in the background: flush, so the skill is on disk when this answers.
            if let Err(e) = async { handle.write_all(text.as_bytes()).await?; handle.flush().await }.await {
                return error(e.to_string());
            }
            MadeSkill { path: Some(file.to_string_lossy().into_owned()), error: None }
        }
        Err(e) => error(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Tool;

    #[test]
    fn reads_servers_as_claude_code_reports_them() {
        let server = server_of(&json!({
            "name": "docs",
            "status": "connected",
            "scope": "claudeai",
            "config": { "type": "http", "url": "https://mcp.example.com:8443/x" },
            "tools": [1, 2, 3],
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&server).unwrap(),
            json!({ "name": "docs", "scope": "claude.ai", "status": "connected", "transport": "http", "detail": "mcp.example.com:8443", "tools": 3 })
        );
        let stdio = server_of(&json!({
            "name": "plugin:fs",
            "status": "weird",
            "config": { "type": "stdio", "command": "/usr/bin/node server.js", "scope": "x" },
            "error": "boom\nmore",
            "toolCount": 2,
        }))
        .unwrap();
        assert_eq!((stdio.scope, stdio.status, stdio.detail.as_deref(), stdio.error.as_deref(), stdio.tools), ("plugin", "failed", Some("node"), Some("boom"), Some(2)));
        assert_eq!(server_of(&json!({ "name": "" })), None);
    }

    #[test]
    fn splits_a_command_into_words() {
        assert_eq!(words_of(r#"npx -y "my server" 'a b' c"#), vec!["npx", "-y", "my server", "a b", "c"]);
    }

    #[tokio::test]
    async fn refuses_bad_servers_before_running_anything() {
        let seat = Seat { tool: Tool::at("/nonexistent/claude"), dir: None, key: "t".into() };
        assert_eq!(add_server(&seat, "", "bad name", "user", "stdio", "x").await.as_deref(), Some("A name is letters, numbers, dots, dashes and underscores."));
        assert_eq!(add_server(&seat, "", "ok", "project", "stdio", "x").await.as_deref(), Some("Open a folder to add a server to it."));
        assert_eq!(add_server(&seat, "", "ok", "user", "http", "ftp://x").await.as_deref(), Some("An address starts with https:// or http://."));
        assert_eq!(add_server(&seat, "", "ok", "user", "stdio", "  ").await.as_deref(), Some("Say the command that starts the server."));
        assert_eq!(remove_server(&seat, "", "plugin:bad name", "user").await.as_deref(), Some("That server can’t be removed here."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn adds_a_server_through_claude_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let file = dir.path().join("claude");
        std::fs::write(&file, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let seat = Seat { tool: Tool::at(&file), dir: None, key: "t".into() };
        assert_eq!(add_server(&seat, "", "fs", "user", "stdio", r#"npx "a b""#).await, None);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "mcp\nadd\n--scope\nuser\nfs\n--\nnpx\na b\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn asks_a_running_claude_for_its_servers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("claude");
        // Answers every control request; mcp_status with one connected server.
        let script = r#"#!/bin/sh
while read line; do
  id=$(printf '%s' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
  case "$line" in
    *mcp_status*) printf '{"type":"control_response","response":{"request_id":"%s","response":{"mcpServers":[{"name":"one","status":"connected","config":{"type":"stdio","command":"x"}}]}}}\n' "$id";;
    *) printf '{"type":"control_response","response":{"request_id":"%s","response":{}}}\n' "$id";;
  esac
done
"#;
        std::fs::write(&file, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let seat = Seat { tool: Tool::at(&file), dir: None, key: "list".into() };
        let servers = list_servers(&seat, &dir.path().to_string_lossy()).await.unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "one");
    }

    #[tokio::test]
    async fn lists_and_makes_skills() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let seat = Seat { tool: Tool::at("claude"), dir: Some(config.path().to_owned()), key: "k".into() };
        let made = create_skill(Some(&seat), "", "user", "  Ship It! ", "  Ships\n the   thing ").await;
        let path = made.path.unwrap();
        assert!(path.ends_with("ship-it/SKILL.md") || path.ends_with("ship-it\\SKILL.md"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "---\nname: ship-it\ndescription: Ships the thing\n---\n\n# Ship It!\n\nWrite the steps the agent should follow here.\n"
        );
        let again = create_skill(Some(&seat), "", "user", "ship it", "").await;
        assert_eq!(again.error.as_deref(), Some("There's already a skill called ship-it."));
        assert_eq!(create_skill(Some(&seat), "", "project", "x", "").await.error.as_deref(), Some("Open a folder to add a skill to it."));
        assert_eq!(create_skill(Some(&seat), "", "user", "!!!", "").await.error.as_deref(), Some("Give it a name."));

        let commands = project.path().join(".claude/commands/git");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("commit.md"), "---\nother: x\n---\n\n# Make a commit\n").unwrap();
        std::fs::write(project.path().join(".claude/commands/review.md"), "---\ndescription: 'Reviews'\n---\nbody").unwrap();
        let skills = list_skills(Some(&seat), &project.path().to_string_lossy()).await;
        let shape: Vec<_> = skills.iter().map(|s| (s.name.as_str(), s.description.as_str(), s.r#where, s.kind)).collect();
        assert_eq!(
            shape,
            vec![
                ("git:commit", "Make a commit", "project", "command"),
                ("review", "Reviews", "project", "command"),
                ("ship-it", "Ships the thing", "user", "skill"),
            ]
        );
    }
}
