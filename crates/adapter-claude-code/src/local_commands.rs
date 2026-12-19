//! The skills and custom commands Claude Code reads from files, listed without starting it
//! (port of `local-commands.ts`). A project's full list (built-ins, MCP prompts) needs a running
//! agent, which takes 10-15 s on a cold start; until that answer lands these are what the slash
//! menu can offer at once. The agent's answer replaces them.
//!
//! Read from the folders Claude Code loads: `skills/<name>/SKILL.md` and `commands/*.md` in the
//! config folder (`CLAUDE_CONFIG_DIR`, else `~/.claude`) and in the project's `.claude`, then the
//! skills and commands of the plugins `settings.json` turns on, named `plugin:name`.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use egoista_contracts as c;
use egoista_proc::{platform::Env, process_env};
use regex::Regex;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Default)]
pub struct ClaudeLocalCommandOptions {
    pub environment: Option<Env>,
    pub home: Option<PathBuf>,
}

const MAX_DESCRIPTION: usize = 400;

/// What Claude Code accepts after the slash.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return false };
    !(first == '/' || first == ':' || first.is_whitespace()) && chars.all(|ch| ch != '/' && !ch.is_whitespace())
}

pub async fn list_claude_local_commands(project_path: &Path, options: &ClaudeLocalCommandOptions) -> Vec<c::ProviderCommand> {
    let environment = options.environment.clone().unwrap_or_else(process_env);
    let config = environment
        .get("CLAUDE_CONFIG_DIR")
        .map(|dir| dir.trim())
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| options.home.clone().or_else(dirs::home_dir).unwrap_or_default().join(".claude"), PathBuf::from);
    let project = project_path.join(".claude");
    let (project_skills, project_commands) = (project.join("skills"), project.join("commands"));
    let (config_skills, config_commands) = (config.join("skills"), config.join("commands"));
    let (a, b, c_, d, e) = tokio::join!(
        read_skills(&project_skills, ""),
        read_commands(&project_commands, ""),
        read_skills(&config_skills, ""),
        read_commands(&config_commands, ""),
        read_plugins(&config),
    );
    // A project's own skill or command wins over the user's one of the same name.
    let mut seen: HashSet<String> = HashSet::new();
    [a, b, c_, d, e]
        .into_iter()
        .flatten()
        .filter(|command| seen.insert(command["name"].as_str().unwrap_or_default().to_owned()))
        .filter_map(|command| serde_json::from_value(command).ok())
        .collect()
}

/// A directory's entries as `(name, is_dir, is_file)`, sorted by name; unreadable is empty.
async fn entries(folder: &Path) -> Vec<(String, bool, bool)> {
    let Ok(mut reader) = tokio::fs::read_dir(folder).await else { return vec![] };
    let mut found = Vec::new();
    while let Ok(Some(entry)) = reader.next_entry().await {
        // `is_dir`/`is_file` follow links, as `Dirent` does for neither; skills are often symlinked.
        let path = entry.path();
        let Ok(meta) = tokio::fs::metadata(&path).await else { continue };
        found.push((entry.file_name().to_string_lossy().into_owned(), meta.is_dir(), meta.is_file()));
    }
    found.sort_by(|l, r| l.0.to_lowercase().cmp(&r.0.to_lowercase()).then_with(|| l.0.cmp(&r.0)));
    found
}

async fn text(file: &Path) -> Option<String> {
    let raw = tokio::fs::read_to_string(file).await.ok()?;
    // A byte order mark would hide the frontmatter, and JSON parsing rejects it.
    Some(raw.strip_prefix('\u{feff}').map(str::to_owned).unwrap_or(raw))
}

fn json_object(source: Option<String>) -> Option<Map<String, Value>> {
    match serde_json::from_str(&source?).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

async fn read_skills(folder: &Path, prefix: &str) -> Vec<Value> {
    let mut skills = Vec::new();
    for (name, is_dir, _) in entries(folder).await {
        if !is_dir {
            continue;
        }
        let Some(markdown) = text(&folder.join(&name).join("SKILL.md")).await else { continue };
        let fields = frontmatter(&markdown);
        if fields.user_invocable.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("false")) {
            continue;
        }
        let base = fields.name.clone().unwrap_or(name);
        if valid_name(&base) {
            skills.push(command(&format!("{prefix}{base}"), &fields, &markdown, !prefix.is_empty()));
        }
    }
    skills
}

/// Each `*.md` directly in the folder runs as `/<file name>`.
async fn read_commands(folder: &Path, prefix: &str) -> Vec<Value> {
    let mut commands = Vec::new();
    for (name, _, is_file) in entries(folder).await {
        if !is_file || !name.to_lowercase().ends_with(".md") {
            continue;
        }
        let base = &name[..name.len() - 3];
        if !valid_name(base) {
            continue;
        }
        let Some(markdown) = text(&folder.join(&name)).await else { continue };
        commands.push(command(&format!("{prefix}{base}"), &frontmatter(&markdown), &markdown, !prefix.is_empty()));
    }
    commands
}

/// Installed plugins that `settings.json` turns on; one that is off adds nothing.
async fn read_plugins(config: &Path) -> Vec<Value> {
    let Some(installed) = json_object(text(&config.join("plugins").join("installed_plugins.json")).await) else { return vec![] };
    let Some(Value::Object(plugins)) = installed.get("plugins") else { return vec![] };
    let Some(Value::Object(enabled)) = json_object(text(&config.join("settings.json")).await).and_then(|mut s| s.remove("enabledPlugins")) else {
        return vec![];
    };
    let mut found = Vec::new();
    for (key, installs) in plugins {
        if enabled.get(key) != Some(&Value::Bool(true)) {
            continue;
        }
        let name = key.split('@').next().unwrap_or("");
        let install_path = installs.as_array().and_then(|list| list.first()).and_then(|first| first.get("installPath")).and_then(Value::as_str);
        let (true, Some(install_path)) = (!name.is_empty() && valid_name(name), install_path) else { continue };
        let prefix = format!("{name}:");
        let install = PathBuf::from(install_path);
        let (skills_dir, commands_dir) = (install.join("skills"), install.join("commands"));
        let (skills, commands) = tokio::join!(read_skills(&skills_dir, &prefix), read_commands(&commands_dir, &prefix));
        found.extend(skills);
        found.extend(commands);
    }
    found
}

/// A row shaped as the probe reports it, which marks no row as a skill (Claude names its skills
/// only once a prompt runs), so a row does not change its group, icon or Enter behaviour when the
/// probe's answer replaces it.
fn command(name: &str, fields: &SkillFields, markdown: &str, plugin: bool) -> Value {
    let description: String = fields.description.clone().unwrap_or_else(|| first_line(markdown)).chars().take(MAX_DESCRIPTION).collect();
    let mut row = json!({ "name": name, "description": description, "source": if plugin { "plugin" } else { "custom" } });
    if let Some(hint) = fields.argument_hint.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
        row["argumentHint"] = json!(if hint.chars().count() > 200 { format!("{}…", hint.chars().take(199).collect::<String>()) } else { hint.to_owned() });
    }
    row
}

/// The frontmatter keys a menu row uses.
#[derive(Default)]
struct SkillFields {
    name: Option<String>,
    description: Option<String>,
    argument_hint: Option<String>,
    user_invocable: Option<String>,
}

static FRONTMATTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A---\r?\n((?s:.*?))\r?\n---").unwrap());
static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9_-]*)\s*:\s*(.*?)\s*$").unwrap());
static BLOCK_SCALAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[|>][1-9+-]*$").unwrap());
static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s+\S").unwrap());
static LEADING_BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A---\r?\n(?s:.*?)\r?\n---\r?\n?").unwrap());

fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[0] == bytes[bytes.len() - 1] {
        return &value[1..value.len() - 1];
    }
    value
}

/// Top-level `key: value` lines of a leading `---` block. A block scalar (`>-`, `|`) and plain
/// continuation lines fold into one line, which is all a menu row shows.
fn frontmatter(markdown: &str) -> SkillFields {
    let mut values: Vec<(String, String)> = Vec::new();
    if let Some(block) = FRONTMATTER.captures(markdown).and_then(|m| m.get(1)) {
        for line in block.as_str().split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
            if let Some(field) = FIELD.captures(line) {
                let value = &field[2];
                let value = if BLOCK_SCALAR.is_match(value) { "" } else { unquote(value) };
                values.retain(|(key, _)| key != &field[1]);
                values.push((field[1].to_owned(), value.to_owned()));
            } else if CONTINUATION.is_match(line)
                && let Some((_, previous)) = values.last_mut()
            {
                *previous = if previous.is_empty() { line.trim().to_owned() } else { format!("{previous} {}", line.trim()) };
            }
        }
    }
    let get = |key: &str| values.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    SkillFields { name: get("name"), description: get("description"), argument_hint: get("argument-hint"), user_invocable: get("user-invocable") }
}

/// The first heading or text line after the frontmatter.
fn first_line(markdown: &str) -> String {
    let body = LEADING_BLOCK.replace(markdown, "");
    body.lines()
        .map(|line| line.trim_start_matches('#').trim().to_owned())
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _root: tempfile::TempDir,
        home: PathBuf,
        config: PathBuf,
        project: PathBuf,
        root: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_path_buf();
        let home = path.join("home");
        Fixture { config: home.join(".claude"), project: path.join("project"), home, root: path, _root: root }
    }

    fn file(target: &Path, content: &str) {
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, content).unwrap();
    }

    async fn list(f: &Fixture, environment: Env) -> Vec<Value> {
        let options = ClaudeLocalCommandOptions { environment: Some(environment), home: Some(f.home.clone()) };
        list_claude_local_commands(&f.project, &options).await.iter().map(|c| serde_json::to_value(c).unwrap()).collect()
    }

    #[tokio::test]
    async fn lists_the_users_and_the_projects_skills_and_commands_without_starting_claude() {
        let f = fixture();
        file(
            &f.config.join("skills/taste-pro/SKILL.md"),
            "---\nname: taste-pro\ndescription: >-\n  Builds professional company websites\n  with real photographs.\nargument-hint: \"<what to build>\"\n---\n\n# taste-pro",
        );
        file(&f.config.join("skills/notes/README.md"), "not a skill");
        file(&f.config.join("commands/ship.md"), "# Ship the branch\n\nSteps.");
        file(&f.project.join(".claude/skills/local-review/SKILL.md"), "---\ndescription: Review this repo\n---\n");
        file(&f.project.join(".claude/commands/deploy.md"), "---\ndescription: 'Deploy to staging'\n---\nRun it.");
        assert_eq!(
            list(&f, Env::new()).await,
            [
                json!({"name": "local-review", "description": "Review this repo", "source": "custom"}),
                json!({"name": "deploy", "description": "Deploy to staging", "source": "custom"}),
                json!({"name": "taste-pro", "description": "Builds professional company websites with real photographs.", "argumentHint": "<what to build>", "source": "custom"}),
                json!({"name": "ship", "description": "Ship the branch", "source": "custom"}),
            ]
        );
    }

    #[tokio::test]
    async fn lets_the_projects_skill_win_over_the_users_one_of_the_same_name() {
        let f = fixture();
        file(&f.config.join("skills/review/SKILL.md"), "---\ndescription: User review\n---\n");
        file(&f.project.join(".claude/skills/review/SKILL.md"), "---\ndescription: Project review\n---\n");
        assert_eq!(list(&f, Env::new()).await, [json!({"name": "review", "description": "Project review", "source": "custom"})]);
    }

    #[tokio::test]
    async fn leaves_out_a_skill_only_claude_may_start() {
        let f = fixture();
        file(&f.config.join("skills/internal/SKILL.md"), "---\ndescription: Background\nuser-invocable: false\n---\n");
        assert!(list(&f, Env::new()).await.is_empty());
    }

    #[tokio::test]
    async fn lists_the_skills_and_commands_of_plugins_that_are_turned_on_under_the_plugin_name() {
        let f = fixture();
        let enabled = f.root.join("cache/design-taste/0.5.0");
        let disabled = f.root.join("cache/other/1.0.0");
        file(
            &f.config.join("plugins/installed_plugins.json"),
            &json!({"version": 2, "plugins": {
                "design-taste@market": [{"scope": "user", "installPath": enabled}],
                "other@market": [{"scope": "user", "installPath": disabled}],
            }})
            .to_string(),
        );
        file(
            &f.config.join("settings.json"),
            &json!({"enabledPlugins": {"design-taste@market": true, "other@market": false}}).to_string(),
        );
        file(&enabled.join("skills/design-taste/SKILL.md"), "---\nname: design-taste\ndescription: Build pages\n---\n");
        file(&enabled.join("commands/audit.md"), "Audit a page");
        file(&disabled.join("skills/hidden/SKILL.md"), "---\ndescription: Off\n---\n");
        assert_eq!(
            list(&f, Env::new()).await,
            [
                json!({"name": "design-taste:design-taste", "description": "Build pages", "source": "plugin"}),
                json!({"name": "design-taste:audit", "description": "Audit a page", "source": "plugin"}),
            ]
        );
    }

    #[tokio::test]
    async fn reads_the_config_folder_claude_config_dir_names() {
        let f = fixture();
        let other = f.root.join("work-account");
        file(&other.join("skills/work/SKILL.md"), "---\ndescription: Work\n---\n");
        file(&f.config.join("skills/personal/SKILL.md"), "---\ndescription: Me\n---\n");
        let env = Env::from([("CLAUDE_CONFIG_DIR".to_owned(), other.to_string_lossy().into_owned())]);
        let names: Vec<Value> = list(&f, env).await.iter().map(|c| c["name"].clone()).collect();
        assert_eq!(names, [json!("work")]);
    }

    #[tokio::test]
    async fn answers_an_empty_list_when_no_folder_exists() {
        assert!(list(&fixture(), Env::new()).await.is_empty());
    }
}
