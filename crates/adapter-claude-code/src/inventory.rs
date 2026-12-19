//! Claude's slash commands and MCP server status list as the composer and Settings show them
//! (port of `inventory.ts`). Inputs are the SDK's `SlashCommand` / `McpServerStatus` rows as JSON.
use std::collections::HashSet;

use egoista_contracts as c;
use serde_json::{Map, Value, json};

use crate::capabilities::PRODUCT_NAME;

/// Built-ins that change state the app owns (the chat, model, effort, settings and account),
/// internal handoffs, and retired stubs claude 2.1.296 still lists. Only Claude's own rows are hidden.
pub const CLAUDE_HIDDEN_COMMANDS: &[&str] = &[
    "clear",
    "model",
    "effort",
    "fast",
    "config",
    "color",
    "focus",
    "rename",
    "resume",
    "exit",
    "login",
    "logout",
    "output-style",
    "autocompact",
    "heapdump",
    "workflow-launch-exec",
    "extra-usage",
    "agents",
];

/// What claude 2.1.296 flags in system/init `terminal_slash_commands`; answers until that frame arrives.
pub const CLAUDE_TERMINAL_COMMANDS: &[&str] = &["doctor", "color", "focus", "reload-plugins"];

#[derive(Debug, Clone, Default)]
pub struct ClaudeCommandHints {
    /// system/init `skills`; some are listed by a command's alias.
    pub skills: Option<HashSet<String>>,
    /// system/init `terminal_slash_commands`; `None` means the captured default.
    pub terminal: Option<HashSet<String>>,
}

const MAX_HINT: usize = 200;
const MAX_ALIASES: usize = 20;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn command_name(value: &str) -> bool {
    utf16_len(value) <= 200
        && !value.is_empty()
        && !value.starts_with('/')
        && !value.starts_with(char::is_whitespace)
        && !value.contains(char::is_whitespace)
        && !value.starts_with("__")
}

fn command_source(names: &[&str], builtin: bool) -> &'static str {
    if builtin {
        "builtin"
    } else if names[0].starts_with("mcp__") {
        "mcp"
    } else if names.iter().any(|n| n.contains(':')) {
        "plugin"
    } else {
        "custom"
    }
}

/// Claude's commands and skills as the composer offers them, without the ones it must not.
pub fn map_claude_commands(commands: &[Value], hints: &ClaudeCommandHints) -> Vec<c::ProviderCommand> {
    let is_terminal = |name: &str| match &hints.terminal {
        Some(set) => set.contains(name),
        None => CLAUDE_TERMINAL_COMMANDS.contains(&name),
    };
    let builtin_flag = |command: &Value| command.get("builtin").and_then(Value::as_bool) == Some(true);
    let marked = commands.iter().any(builtin_flag);
    let builtins: HashSet<&str> = commands
        .iter()
        .filter(|command| builtin_flag(command))
        .filter_map(|command| command.get("name").and_then(Value::as_str))
        .collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut mapped = Vec::new();
    for command in commands {
        let Some(name) = command.get("name").and_then(Value::as_str) else { continue };
        if !command_name(name) || seen.contains(name) {
            continue;
        }
        // A CLI older than the `builtin` flag marks no row; then every name counts as Claude's.
        let builtin = builtin_flag(command) || !marked;
        if builtin && (CLAUDE_HIDDEN_COMMANDS.contains(&name) || is_terminal(name)) {
            continue;
        }
        // Claude runs its own row for `/name`, so a shadowed custom command is left out.
        if !builtin && builtins.contains(name) {
            continue;
        }
        seen.insert(name);
        let mut aliases: Vec<&str> = Vec::new();
        if let Some(list) = command.get("aliases").and_then(Value::as_array) {
            for alias in list.iter().filter_map(Value::as_str) {
                if command_name(alias) && alias != name && !aliases.contains(&alias) {
                    aliases.push(alias);
                }
            }
        }
        aliases.truncate(MAX_ALIASES);
        let hint = command.get("argumentHint").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let skill = hints
            .skills
            .as_ref()
            .is_some_and(|skills| std::iter::once(name).chain(aliases.iter().copied()).any(|e| skills.contains(e)));
        let mut row = Map::new();
        row.insert("name".into(), json!(name));
        row.insert(
            "description".into(),
            json!(command.get("description").and_then(Value::as_str).unwrap_or("")),
        );
        if !hint.is_empty() {
            let shown = if utf16_len(hint) > MAX_HINT {
                let cut: String = hint.chars().take(MAX_HINT - 1).collect();
                format!("{cut}…")
            } else {
                hint.to_owned()
            };
            row.insert("argumentHint".into(), json!(shown));
        }
        if !aliases.is_empty() {
            row.insert("aliases".into(), json!(aliases));
        }
        if skill {
            row.insert("kind".into(), json!("skill"));
        }
        if marked {
            let names: Vec<&str> = std::iter::once(name).chain(aliases.iter().copied()).collect();
            row.insert("source".into(), json!(command_source(&names, builtin)));
        }
        if let Ok(row) = serde_json::from_value(Value::Object(row)) {
            mapped.push(row);
        }
    }
    mapped
}

const CLAUDE_AI_SERVER: &str = "claude.ai ";

/// `plugin:<plugin>:<name>` split into its parts.
fn plugin_server(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("plugin:")?;
    let (plugin, server) = rest.split_once(':')?;
    (!plugin.is_empty() && !server.is_empty()).then_some((plugin, server))
}

/// Whether Claude named this server as a plugin-bundled MCP server (`plugin:<plugin>:<name>`).
pub fn is_claude_plugin_mcp_server(name: &str) -> bool {
    plugin_server(name).is_some()
}

fn source_label(scope: Option<&str>, plugin: Option<&str>) -> Option<String> {
    Some(match scope? {
        "user" => "Claude Code user settings".to_owned(),
        "project" => "Project .mcp.json".to_owned(),
        "local" => "Local project settings".to_owned(),
        "dynamic" => match plugin {
            Some(plugin) => format!("Plugin {plugin}"),
            None => format!("Added by {PRODUCT_NAME}"),
        },
        "claudeai" => "claude.ai connector".to_owned(),
        "managed" | "enterprise" => "Managed".to_owned(),
        _ => return None,
    })
}

fn origin_of(scope: Option<&str>, plugin: bool) -> Option<&'static str> {
    if plugin {
        return Some("plugin");
    }
    match scope? {
        "user" => Some("user"),
        "project" => Some("project"),
        "local" => Some("local"),
        "plugin" => Some("plugin"),
        "claudeai" => Some("connector"),
        "managed" | "enterprise" => Some("managed"),
        _ => None,
    }
}

fn oauth_hint(status: &Value) -> Option<bool> {
    let config = status.get("config")?;
    match config.get("type").and_then(Value::as_str)? {
        "http" | "sse" => {
            let url = config.get("url").and_then(Value::as_str).unwrap_or("");
            (!url.trim().is_empty()).then_some(true)
        }
        "claudeai-proxy" => Some(false),
        _ => None,
    }
}

fn startup(status: &Value, redact: &dyn Fn(&str) -> String) -> Value {
    match status.get("status").and_then(Value::as_str) {
        Some("connected") => json!({ "state": "ready" }),
        Some("pending") => json!({ "state": "starting" }),
        Some("failed") => {
            let error = status.get("error").and_then(Value::as_str).map(str::trim).unwrap_or("");
            let message = if error.is_empty() { "MCP server failed to start" } else { error };
            json!({ "state": "failed", "message": redact(message) })
        }
        // A disabled server and one waiting for a sign-in are both not running.
        _ => json!({ "state": "stopped" }),
    }
}

/// One entry of `mcpServerStatus()`. The transport stays out: inherited configs can carry tokens
/// in arguments or URLs, and Claude owns them. `None` when a field exceeds the contract's limits.
pub fn map_claude_mcp_server(status: &Value, redact: &dyn Fn(&str) -> String) -> Option<c::McpServer> {
    let name = status.get("name").and_then(Value::as_str)?;
    let scope = status.get("scope").and_then(Value::as_str);
    let plugin = plugin_server(name);
    let display_name = match plugin {
        Some((_, server)) => Some(server.to_owned()),
        None => name
            .strip_prefix(CLAUDE_AI_SERVER)
            .map(|rest| rest.trim().to_owned()),
    };
    let state = status.get("status").and_then(Value::as_str);
    let mut row = Map::new();
    row.insert("id".into(), json!(name));
    if let Some(display) = display_name.filter(|d| !d.is_empty()) {
        row.insert("displayName".into(), json!(display));
    }
    if let Some(description) = source_label(scope, plugin.map(|(p, _)| p)) {
        row.insert("description".into(), json!(description));
    }
    if let Some(version) = status
        .pointer("/serverInfo/version")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        row.insert("version".into(), json!(version));
    }
    row.insert("scope".into(), json!("global"));
    if let Some(origin) = origin_of(scope, plugin.is_some()) {
        row.insert("origin".into(), json!(origin));
    }
    row.insert("enabled".into(), json!(state != Some("disabled")));
    row.insert(
        "auth".into(),
        if state == Some("needs-auth") {
            json!({ "status": "sign_in_required", "method": "oauth" })
        } else {
            json!({ "status": "not_required" })
        },
    );
    row.insert("startup".into(), startup(status, redact));
    if let Some(oauth) = oauth_hint(status) {
        row.insert("oauth".into(), json!(oauth));
    }
    let scope_name = scope.unwrap_or("");
    let removable = if plugin.is_some() {
        matches!(scope_name, "dynamic" | "plugin" | "user" | "project" | "local")
    } else {
        matches!(scope_name, "user" | "project" | "local")
    };
    row.insert("removable".into(), json!(removable));
    let tools: Vec<Value> = status
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    let tool_name = tool.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())?;
                    let mut entry = Map::new();
                    entry.insert("name".into(), json!(tool_name));
                    if let Some(description) = tool.get("description").and_then(Value::as_str) {
                        entry.insert("description".into(), json!(description));
                    }
                    // The status list carries no input schemas.
                    entry.insert("inputSchema".into(), json!({}));
                    Some(Value::Object(entry))
                })
                .collect()
        })
        .unwrap_or_default();
    row.insert("tools".into(), Value::Array(tools));
    row.insert("resources".into(), json!([]));
    row.insert("resourceTemplates".into(), json!([]));
    serde_json::from_value(Value::Object(row)).ok()
}

/// The whole status list in Claude's order, one row per name, with `redact` applied to errors.
pub fn map_claude_mcp_servers_with(statuses: &[Value], redact: &dyn Fn(&str) -> String) -> Vec<c::McpServer> {
    let mut seen: HashSet<&str> = HashSet::new();
    statuses
        .iter()
        .filter_map(|status| {
            let name = status.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())?;
            seen.insert(name).then_some(())?;
            map_claude_mcp_server(status, redact)
        })
        .collect()
}

/// The whole status list in Claude's order, one row per name.
pub fn map_claude_mcp_servers(statuses: &[Value]) -> Vec<c::McpServer> {
    map_claude_mcp_servers_with(statuses, &|text| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture() -> Value {
        serde_json::from_str(include_str!("../../../packages/adapter-claude-code/src/fixtures/inventory-claude-2.1.296.json"))
            .unwrap()
    }

    fn set(value: &Value) -> HashSet<String> {
        value.as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()
    }

    fn hints(capture: &Value) -> ClaudeCommandHints {
        ClaudeCommandHints {
            skills: Some(set(&capture["systemInit"]["skills"])),
            terminal: Some(set(&capture["systemInit"]["terminal_slash_commands"])),
        }
    }

    fn commands_of(capture: &Value) -> Vec<Value> {
        capture["initializationResult"]["commands"].as_array().unwrap().clone()
    }

    fn to_json<T: serde::Serialize>(value: &T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    fn names(commands: &[c::ProviderCommand]) -> Vec<String> {
        commands.iter().map(|c| to_json(c)["name"].as_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn offers_what_the_composer_may_run_and_hides_what_the_app_owns() {
        let capture = capture();
        let commands = map_claude_commands(&commands_of(&capture), &hints(&capture));
        assert_eq!(
            names(&commands),
            [
                "release-notes",
                "deep-research",
                "acme-docs:acme-docs",
                "design",
                "code-review",
                "simplify",
                "loop",
                "advisor",
                "compact",
                "context",
                "init",
                "mcp",
                "security-review",
                "usage-credits",
                "usage",
                "goal",
                "pdf",
                "anthropic-skills:deep-research",
                "standup",
            ]
        );
    }

    #[test]
    fn keeps_hints_and_aliases_and_marks_skills() {
        let capture = capture();
        let commands: Vec<Value> =
            map_claude_commands(&commands_of(&capture), &hints(&capture)).iter().map(to_json).collect();
        let get = |name: &str| commands.iter().find(|c| c["name"] == name).unwrap().clone();
        assert_eq!(
            get("code-review"),
            json!({
                "name": "code-review",
                "description": "Review the current diff, or a PR number/branch/path target, for correctness bugs",
                "argumentHint": "[low|medium|high|xhigh|max] [--fix] [--comment] [<pr#>|<branch>|<path>] [--max-findings <n>|all]",
                "aliases": ["review"],
                "kind": "skill",
                "source": "builtin",
            })
        );
        assert_eq!(
            get("acme-docs:acme-docs"),
            json!({
                "name": "acme-docs:acme-docs",
                "description": "(acme-docs) Write documentation in the Acme house style",
                "aliases": ["acme-docs"],
                "kind": "skill",
                "source": "plugin",
            })
        );
        assert_eq!(get("pdf")["kind"], "skill");
        assert_eq!(get("pdf")["source"], "plugin");
        assert_eq!(
            get("usage"),
            json!({
                "name": "usage",
                "description": "Show session cost, plan usage, and what's contributing to your limits",
                "aliases": ["cost", "stats"],
                "source": "builtin",
            })
        );
        assert!(get("standup").get("kind").is_none());
        assert_eq!(get("standup")["source"], "custom");
        assert_eq!(get("anthropic-skills:deep-research")["source"], "plugin");
    }

    #[test]
    fn uses_the_captured_terminal_list_until_init_reports_one() {
        let capture = capture();
        let rows = commands_of(&capture);
        let before = map_claude_commands(&rows, &ClaudeCommandHints::default());
        assert_eq!(names(&before), names(&map_claude_commands(&rows, &hints(&capture))));
        assert!(before.iter().all(|c| to_json(c).get("kind").is_none()));
        let reported = names(&map_claude_commands(
            &rows,
            &ClaudeCommandHints { skills: None, terminal: Some(["loop".to_owned()].into()) },
        ));
        assert!(reported.contains(&"doctor".to_owned()));
        assert!(!reported.contains(&"loop".to_owned()));
    }

    #[test]
    fn hides_only_claudes_own_rows_and_a_custom_row_its_builtin_shadows() {
        let rows = [
            json!({"name": "autocompact", "description": "Built-in", "argumentHint": "", "builtin": true}),
            json!({"name": "autocompact", "description": "Mine", "argumentHint": ""}),
            json!({"name": "compact", "description": "Mine first", "argumentHint": ""}),
            json!({"name": "compact", "description": "Built-in", "argumentHint": "", "builtin": true}),
            json!({"name": "login", "description": "Mine, no built-in of that name", "argumentHint": ""}),
            json!({"name": "mcp__docs__search", "description": "Search the docs", "argumentHint": "<query>"}),
        ];
        let got: Vec<(String, String, String)> = map_claude_commands(&rows, &ClaudeCommandHints::default())
            .iter()
            .map(|c| {
                let v = to_json(c);
                (
                    v["name"].as_str().unwrap().into(),
                    v["description"].as_str().unwrap().into(),
                    v["source"].as_str().unwrap().into(),
                )
            })
            .collect();
        let want = [
            ("compact", "Built-in", "builtin"),
            ("login", "Mine, no built-in of that name", "custom"),
            ("mcp__docs__search", "Search the docs", "mcp"),
        ];
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert_eq!((g.0.as_str(), g.1.as_str(), g.2.as_str()), w);
        }
    }

    #[test]
    fn drops_names_the_contract_cannot_carry_and_repeated_entries() {
        let rows = [
            json!({"name": "ok", "description": "First", "argumentHint": "x".repeat(260), "aliases": ["ok", "a b"]}),
            json!({"name": "ok", "description": "Again", "argumentHint": ""}),
            json!({"name": "/slash", "description": "", "argumentHint": ""}),
            json!({"name": "two words", "description": "", "argumentHint": ""}),
            json!({"name": "__internal", "description": "", "argumentHint": ""}),
        ];
        let commands = map_claude_commands(&rows, &ClaudeCommandHints::default());
        assert_eq!(commands.len(), 1);
        let v = to_json(&commands[0]);
        assert_eq!(v["description"], "First");
        assert_eq!(v["argumentHint"].as_str().unwrap().chars().count(), 200);
        assert!(v.get("aliases").is_none());
    }

    fn status_list(capture: &Value, key: &str) -> Vec<Value> {
        capture["mcpServerStatus"][key].as_array().unwrap().clone()
    }

    #[test]
    fn maps_the_status_list_at_init_while_servers_still_start() {
        let capture = capture();
        let servers: Vec<Value> =
            map_claude_mcp_servers(&status_list(&capture, "atInit")).iter().map(to_json).collect();
        let got: Vec<(String, Option<String>, Option<String>, Value)> = servers
            .iter()
            .map(|s| {
                (
                    s["id"].as_str().unwrap().into(),
                    s["displayName"].as_str().map(str::to_owned),
                    s["description"].as_str().map(str::to_owned),
                    s["startup"].clone(),
                )
            })
            .collect();
        let product = format!("Added by {PRODUCT_NAME}");
        let want: [(&str, Option<&str>, &str, Value); 5] = [
            ("plugin:acme-docs:acme-docs", Some("acme-docs"), "Plugin acme-docs", json!({"state": "starting"})),
            ("issue-tracker", None, "Claude Code user settings", json!({"state": "stopped"})),
            ("project-notes", None, &product, json!({"state": "ready"})),
            ("claude.ai Claude Docs", Some("Claude Docs"), "claude.ai connector", json!({"state": "starting"})),
            ("claude.ai Gmail", Some("Gmail"), "claude.ai connector", json!({"state": "stopped"})),
        ];
        assert_eq!(got.len(), 5);
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.0, w.0);
            assert_eq!(g.1.as_deref(), w.1);
            assert_eq!(g.2.as_deref(), Some(w.2));
            assert_eq!(g.3, w.3);
        }
        let tracker = servers.iter().find(|s| s["id"] == "issue-tracker").unwrap();
        assert_eq!(tracker["auth"], json!({"status": "sign_in_required", "method": "oauth"}));
    }

    #[test]
    fn maps_settled_servers_with_tools_and_versions_and_no_transport() {
        let capture = capture();
        let servers: Vec<Value> =
            map_claude_mcp_servers(&status_list(&capture, "settled")).iter().map(to_json).collect();
        assert_eq!(
            servers[0],
            json!({
                "id": "plugin:acme-docs:acme-docs",
                "displayName": "acme-docs",
                "description": "Plugin acme-docs",
                "version": "0.5.0",
                "scope": "global",
                "origin": "plugin",
                "enabled": true,
                "auth": {"status": "not_required"},
                "startup": {"state": "ready"},
                "removable": true,
                "tools": [
                    {"name": "search_docs", "inputSchema": {}},
                    {"name": "write_page", "inputSchema": {}},
                    {"name": "fetch_asset", "inputSchema": {}},
                ],
                "resources": [],
                "resourceTemplates": [],
            })
        );
        let text = serde_json::to_string(&servers).unwrap();
        for leak in ["server.js", "mcpsrv_", "claudeai-proxy", "googleapis"] {
            assert!(!text.contains(leak), "{leak}");
        }
    }

    fn one(status: Value) -> Value {
        to_json(&map_claude_mcp_server(&status, &|t| t.to_owned()).unwrap())
    }

    #[test]
    fn maps_the_remaining_scopes_and_states() {
        let http = json!({"type": "http", "url": "https://docs.test/mcp"});
        let with = |status: &str, scope: Option<&str>| {
            let mut v = json!({"name": "docs", "config": http, "status": status});
            if let Some(scope) = scope {
                v["scope"] = json!(scope);
            }
            one(v)
        };
        assert_eq!(with("connected", Some("project"))["description"], "Project .mcp.json");
        assert_eq!(with("connected", Some("local"))["description"], "Local project settings");
        assert_eq!(with("connected", Some("managed"))["description"], "Managed");
        assert!(with("connected", None).get("description").is_none());
        let disabled = with("disabled", Some("user"));
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["startup"], json!({"state": "stopped"}));
        let failed = map_claude_mcp_server(
            &json!({"name": "docs", "status": "failed", "error": "token sk-secret rejected"}),
            &|t| t.replace("sk-secret", "[REDACTED]"),
        )
        .unwrap();
        assert_eq!(
            to_json(&failed)["startup"],
            json!({"state": "failed", "message": "token [REDACTED] rejected"})
        );
        assert_eq!(
            one(json!({"name": "docs", "status": "failed", "error": " "}))["startup"],
            json!({"state": "failed", "message": "MCP server failed to start"})
        );
    }

    #[test]
    fn says_where_claude_loads_each_server_from() {
        let origin = |scope: Option<&str>, name: &str| {
            let mut v = json!({"name": name, "status": "connected"});
            if let Some(scope) = scope {
                v["scope"] = json!(scope);
            }
            one(v).get("origin").cloned()
        };
        assert_eq!(origin(Some("project"), "docs"), Some(json!("project")));
        assert_eq!(origin(Some("user"), "docs"), Some(json!("user")));
        assert_eq!(origin(Some("local"), "docs"), Some(json!("local")));
        assert_eq!(origin(Some("claudeai"), "claude.ai Gmail"), Some(json!("connector")));
        assert_eq!(origin(Some("managed"), "docs"), Some(json!("managed")));
        assert_eq!(origin(Some("enterprise"), "docs"), Some(json!("managed")));
        assert_eq!(origin(Some("dynamic"), "plugin:acme:docs"), Some(json!("plugin")));
        assert_eq!(origin(Some("user"), "plugin:acme:docs"), Some(json!("plugin")));
        assert_eq!(origin(Some("dynamic"), "docs"), None);
        assert_eq!(origin(None, "docs"), None);
        assert_eq!(origin(Some("future-scope"), "docs"), None);
    }

    #[test]
    fn marks_the_servers_claude_signs_in_to_and_the_ones_it_can_remove() {
        let http = json!({"type": "http", "url": "https://docs.test/mcp"});
        let row = |name: &str, status: &str, scope: Option<&str>, config: Value| {
            let mut v = json!({"name": name, "status": status, "config": config});
            if let Some(scope) = scope {
                v["scope"] = json!(scope);
            }
            one(v)
        };
        let user = row("docs", "connected", Some("user"), http.clone());
        assert_eq!((user["oauth"].clone(), user["removable"].clone()), (json!(true), json!(true)));
        for scope in ["project", "local"] {
            assert_eq!(row("docs", "connected", Some(scope), http.clone())["removable"], true);
        }
        for scope in [Some("managed"), Some("claudeai"), Some("dynamic"), None] {
            assert_eq!(row("docs", "connected", scope, http.clone())["removable"], false);
        }
        let sse = row("events", "needs-auth", Some("user"), json!({"type": "sse", "url": "https://events.test/sse"}));
        assert_eq!(sse["oauth"], true);
        let blank = row(
            "plugin:finance:snowflake",
            "failed",
            Some("dynamic"),
            json!({"type": "http", "url": ""}),
        );
        assert!(blank.get("oauth").is_none());
        assert_eq!(blank["removable"], true);
        let stdio = row("files", "connected", Some("user"), json!({"type": "stdio", "command": "files-mcp"}));
        assert!(stdio.get("oauth").is_none());
        let connector = row(
            "claude.ai Gmail",
            "needs-auth",
            Some("claudeai"),
            json!({"type": "claudeai-proxy", "url": "https://mcp-proxy.test/x", "id": "mcpsrv_1"}),
        );
        assert_eq!((connector["oauth"].clone(), connector["removable"].clone()), (json!(false), json!(false)));
        for scope in ["user", "dynamic"] {
            assert_eq!(row("plugin:acme:docs", "connected", Some(scope), http.clone())["removable"], true);
        }
        for scope in [Some("managed"), Some("enterprise"), Some("claudeai"), None] {
            assert_eq!(row("plugin:acme:docs", "connected", scope, http.clone())["removable"], false);
        }
    }

    #[test]
    fn keeps_one_row_per_name() {
        let servers = map_claude_mcp_servers(&[
            json!({"name": "docs", "status": "connected"}),
            json!({"name": "docs", "status": "failed"}),
        ]);
        assert_eq!(servers.len(), 1);
        assert_eq!(to_json(&servers[0])["startup"], json!({"state": "ready"}));
    }
}
