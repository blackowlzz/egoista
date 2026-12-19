//! Where a change can change the commands, skills or MCP servers Claude Code loads for a project
//! (port of `watch-paths.ts`). `~/.claude.json` also holds user and local MCP servers, but Claude
//! rewrites it whenever any Claude session starts, so watching it would re-read the inventory
//! constantly; those servers refresh with the cached answer's expiry or the next chat instead.
use std::path::{Path, PathBuf};

use egoista_proc::platform::Env;

/// A folder to watch without recursion, and the entries in it that matter (all when `names` is `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeInventoryWatch {
    pub directory: PathBuf,
    pub names: Option<Vec<&'static str>>,
}

fn all(directory: PathBuf) -> ClaudeInventoryWatch {
    ClaudeInventoryWatch { directory, names: None }
}

fn only(directory: PathBuf, names: &[&'static str]) -> ClaudeInventoryWatch {
    ClaudeInventoryWatch { directory, names: Some(names.to_vec()) }
}

pub fn claude_inventory_watch_paths(project_path: &Path, environment: &Env, home: &Path) -> Vec<ClaudeInventoryWatch> {
    let config = environment
        .get("CLAUDE_CONFIG_DIR")
        .map(|dir| dir.trim())
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| home.join(".claude"), PathBuf::from);
    let project = project_path.join(".claude");
    vec![
        only(config.clone(), &["settings.json", "skills", "commands"]),
        all(config.join("skills")),
        all(config.join("commands")),
        only(config.join("plugins"), &["installed_plugins.json"]),
        only(project_path.to_path_buf(), &[".mcp.json", ".claude"]),
        only(project.clone(), &["settings.json", "settings.local.json", "skills", "commands"]),
        all(project.join("skills")),
        all(project.join("commands")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        Path::new("/home/dev").to_path_buf()
    }
    fn project() -> PathBuf {
        Path::new("/work/project").to_path_buf()
    }

    #[test]
    fn watches_the_users_and_the_projects_skills_commands_settings_and_mcp_file() {
        let watches = claude_inventory_watch_paths(&project(), &Env::new(), &home());
        let config = home().join(".claude");
        let proj = project().join(".claude");
        assert_eq!(
            watches,
            [
                only(config.clone(), &["settings.json", "skills", "commands"]),
                all(config.join("skills")),
                all(config.join("commands")),
                only(config.join("plugins"), &["installed_plugins.json"]),
                only(project(), &[".mcp.json", ".claude"]),
                only(proj.clone(), &["settings.json", "settings.local.json", "skills", "commands"]),
                all(proj.join("skills")),
                all(proj.join("commands")),
            ]
        );
        // Claude rewrites ~/.claude.json whenever a session starts.
        assert!(!watches.iter().any(|w| w.names.as_ref().is_some_and(|n| n.contains(&".claude.json"))));
    }

    #[test]
    fn follows_claude_config_dir() {
        let config = PathBuf::from("/profiles/work");
        let env = Env::from([("CLAUDE_CONFIG_DIR".to_owned(), config.to_string_lossy().into_owned())]);
        let watches = claude_inventory_watch_paths(&project(), &env, &home());
        assert_eq!(watches[0], only(config, &["settings.json", "skills", "commands"]));
        assert!(!watches.iter().any(|w| w.directory.starts_with(home().join(".claude"))));
    }
}
