//! Claude Code keeps its settings, sign-in, global config and transcripts in
//! `CLAUDE_CONFIG_DIR`, which is `~/.claude` unless set. Another account is another such
//! folder; HOME stays the user's own. A new folder starts empty: the default folder's
//! `settings.json` can hold an API key or a login pin that belongs to the default account.
use std::path::{Path, PathBuf};

use egoista_proc::{AccountHomeSource, Env};

pub struct ClaudeAccountHome;

/// The account-home convention of Claude Code.
pub static CLAUDE_ACCOUNT_HOME: ClaudeAccountHome = ClaudeAccountHome;

impl AccountHomeSource for ClaudeAccountHome {
    fn default_home(&self, environment: Option<&Env>) -> PathBuf {
        let set = match environment {
            Some(env) => env.get("CLAUDE_CONFIG_DIR").cloned(),
            None => std::env::var("CLAUDE_CONFIG_DIR").ok(),
        };
        match set {
            Some(dir) => PathBuf::from(dir),
            None => dirs::home_dir().unwrap_or_default().join(".claude"),
        }
    }

    fn environment(&self, home: &Path) -> Env {
        Env::from([("CLAUDE_CONFIG_DIR".to_string(), home.to_string_lossy().into_owned())])
    }

    fn seed_files(&self) -> &[&str] {
        &[]
    }

    fn markers(&self) -> &[&str] {
        &[".claude.json", "projects", "history.jsonl"]
    }
}

/// The variables a process for this account needs; none for the default account.
pub fn claude_account_environment(account_home: Option<&str>) -> Env {
    account_home.map_or_else(Env::new, |home| CLAUDE_ACCOUNT_HOME.environment(Path::new(home)))
}

/// The complete environment for an account's process: the account's variables go on top of
/// everything else; the default account gets `base` unchanged.
pub fn with_claude_account(base: Env, account_home: Option<&str>) -> Env {
    let mut env = base;
    env.extend(claude_account_environment(account_home));
    env
}

/// How much a plan holds against Pro, per window, for the account pool. From Anthropic's
/// published limits as of 2026-11-03: Max is 5x Pro; Ultra (older CLIs say "Max x20") is 10x
/// Pro per week and has no 5-hour window; Team Standard is 1.25x Pro per session.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlanWeights {
    pub session: Option<f64>,
    pub weekly: Option<f64>,
}

pub fn claude_plan_weights(plan: Option<&str>) -> Option<PlanWeights> {
    let (session, weekly) = match plan? {
        "Pro" => (Some(1.0), Some(1.0)),
        "Max" | "Max x5" => (Some(5.0), Some(5.0)),
        "Max x20" | "Ultra" => (None, Some(10.0)),
        "Team" => (Some(1.25), None),
        _ => return None,
    };
    Some(PlanWeights { session, weekly })
}

/// Whether a limit row is one of the account's overall windows, which the account pool sums
/// across accounts: the 5-hour session and the weekly limit over all models.
pub fn claude_overall_limit(id: &str) -> bool {
    id == "five_hour" || id == "seven_day"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_home_follows_the_config_dir_variable() {
        let env = Env::from([("CLAUDE_CONFIG_DIR".to_string(), "/x/claude".to_string())]);
        assert_eq!(CLAUDE_ACCOUNT_HOME.default_home(Some(&env)), PathBuf::from("/x/claude"));
        assert!(CLAUDE_ACCOUNT_HOME.default_home(Some(&Env::new())).ends_with(".claude"));
    }

    #[test]
    fn another_account_only_overrides_the_config_dir() {
        assert!(claude_account_environment(None).is_empty());
        let base = Env::from([("HOME".to_string(), "/h".to_string()), ("CLAUDE_CONFIG_DIR".to_string(), "/d".to_string())]);
        assert_eq!(with_claude_account(base.clone(), None), base);
        let out = with_claude_account(base, Some("/acc"));
        assert_eq!(out["CLAUDE_CONFIG_DIR"], "/acc");
        assert_eq!(out["HOME"], "/h");
    }

    #[test]
    fn plans_weigh_against_pro() {
        assert_eq!(claude_plan_weights(Some("Max x5")), Some(PlanWeights { session: Some(5.0), weekly: Some(5.0) }));
        assert_eq!(claude_plan_weights(Some("Ultra")), Some(PlanWeights { session: None, weekly: Some(10.0) }));
        assert_eq!(claude_plan_weights(Some("Enterprise")), None);
        assert!(claude_overall_limit("five_hour") && !claude_overall_limit("seven_day_opus"));
    }
}
