//! Claude Code's account: `claude auth status`, sign-in and sign-out (port of `auth.ts`).
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use egoista_contracts as c;
use egoista_proc::{CliOptions, kill::ChildControl, platform::Env, process_env, spawn_cli};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::{
    account_home::claude_account_environment,
    mcp_auth::{RunClaude, default_run},
};

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("claude auth status exited with code {0}")]
    StatusExited(String),
    #[error("Claude Code returned invalid auth status")]
    InvalidStatus,
    /// The status output was not JSON, and the command exited cleanly.
    #[error(transparent)]
    Unreadable(#[from] serde_json::Error),
    #[error("{0}")]
    Run(String),
    #[error("Claude Code could not sign out.")]
    SignOut,
}

pub type ReadRateLimitTier = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ClaudeAccountOptions {
    pub run: Option<RunClaude>,
    pub read_rate_limit_tier: Option<ReadRateLimitTier>,
    /// Ask as the account in this config folder. Absent: the default account.
    pub account_home: Option<String>,
}

/// `claude auth status` starts the full native CLI. It answers in 1-4 s on an idle machine but
/// took 11.5 s on a real profile under load, so the generic 5 s limit reported a signed-in account
/// as unavailable.
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_DEADLINE: Duration = Duration::from_secs(10 * 60);

fn run_options(account_home: Option<&str>) -> egoista_proc::RunCliOptions {
    egoista_proc::RunCliOptions { env: claude_account_environment(account_home), cwd: None }
}

pub async fn claude_account(options: &ClaudeAccountOptions) -> Result<c::Account, AuthError> {
    let run = options.run.clone().unwrap_or_else(default_run);
    let result = run(vec!["auth".into(), "status".into()], STATUS_TIMEOUT, run_options(options.account_home.as_deref()))
        .await
        .map_err(|e| AuthError::Run(e.to_string()))?;
    let account = match parse_claude_account(&result.stdout) {
        Ok(account) => account,
        Err(error) => {
            if result.code != Some(0) {
                return Err(AuthError::StatusExited(result.code.map_or_else(|| "unknown".into(), |c| c.to_string())));
            }
            return Err(error);
        }
    };
    let Some(plan) = account.plan.clone() else { return Ok(account) };
    let tier = match &options.read_rate_limit_tier {
        Some(read) => read().await,
        None => read_claude_rate_limit_tier(options.account_home.as_deref()).await,
    };
    Ok(c::Account { plan: Some(claude_plan_label(&plan, tier.as_deref())), ..account })
}

/// `claude auth status` reports Max without its usage multiplier; the CLI keeps that in the
/// rate-limit tier of its global config (e.g. `default_claude_max_5x`), which sits in the
/// account's config folder when one is set.
async fn read_claude_rate_limit_tier(account_home: Option<&str>) -> Option<String> {
    let config_dir = account_home.map(str::to_owned).or_else(|| process_env().get("CLAUDE_CONFIG_DIR").cloned()).filter(|d| !d.is_empty());
    let file = match config_dir {
        Some(dir) => PathBuf::from(dir).join(".claude.json"),
        None => dirs::home_dir()?.join(".claude.json"),
    };
    let parsed: Value = serde_json::from_str(&tokio::fs::read_to_string(file).await.ok()?).ok()?;
    let account = parsed.get("oauthAccount").filter(|a| !a.is_null());
    let account = match account {
        None => return None,
        Some(Value::Object(map)) => map,
        Some(_) => return None,
    };
    let tier = |key: &str| match account.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    };
    let (user, organization) = (tier("userRateLimitTier").ok()?, tier("organizationRateLimitTier").ok()?);
    user.or(organization)
}

const PLAN_LABELS: [(&str, &str); 5] =
    [("free", "Free"), ("pro", "Pro"), ("max", "Max"), ("team", "Team"), ("enterprise", "Enterprise")];

/// The vendor's plan ids are not display strings.
pub fn claude_plan_label(plan: &str, tier: Option<&str>) -> String {
    let label = PLAN_LABELS.iter().find(|(id, _)| *id == plan).map_or(plan, |(_, label)| label);
    let multiplier = tier.and_then(|tier| {
        let digits = tier.strip_suffix('x')?;
        let start = digits.trim_end_matches(|ch: char| ch.is_ascii_digit()).len();
        let (head, number) = digits.split_at(start);
        (!number.is_empty() && head.ends_with('_')).then_some(number)
    });
    match multiplier {
        Some(multiplier) => format!("{label} x{multiplier}"),
        None => label.to_owned(),
    }
}

/// The account in `claude auth status` output, without any vendor-only field.
pub fn parse_claude_account(output: &str) -> Result<c::Account, AuthError> {
    let value: Value = serde_json::from_str(output)?;
    let invalid = || AuthError::InvalidStatus;
    let object = value.as_object().ok_or_else(invalid)?;
    let signed_in = object.get("loggedIn").and_then(Value::as_bool).ok_or_else(invalid)?;
    let nullish = |key: &str| match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone()).filter(|s| !s.is_empty())),
        Some(_) => Err(AuthError::InvalidStatus),
    };
    Ok(c::Account { signed_in, email: nullish("email")?, plan: nullish("subscriptionType")? })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeLoginResult {
    pub login_id: String,
    pub success: bool,
    pub error: Option<String>,
}

/// A running `claude auth login`.
pub struct ClaudeLogin {
    pub login_id: String,
    control: Option<ChildControl>,
}

impl ClaudeLogin {
    /// Stops the CLI; the completion callback then reports the sign-in as failed.
    pub async fn cancel(&self) {
        if let Some(control) = &self.control {
            let _ = control.kill_tree().await;
        }
    }
}

/// Claude's own sign-in flow; with `account_home`, it signs that account's folder in. Must run
/// inside a Tokio runtime.
pub fn start_claude_login(
    on_complete: impl Fn(ClaudeLoginResult) + Send + Sync + 'static,
    account_home: Option<&str>,
) -> ClaudeLogin {
    start_login("claude", &["auth", "login"], claude_account_environment(account_home), LOGIN_DEADLINE, Arc::new(on_complete))
}

fn start_login(
    command: &str,
    args: &[&str],
    env: Env,
    deadline: Duration,
    on_complete: Arc<dyn Fn(ClaudeLoginResult) + Send + Sync>,
) -> ClaudeLogin {
    let login_id = uuid::Uuid::new_v4().to_string();
    let child = match spawn_cli(command, args, &CliOptions { env, ..Default::default() }) {
        Ok(child) => child,
        Err(_) => {
            let result = ClaudeLoginResult {
                login_id: login_id.clone(),
                success: false,
                error: Some("Claude Code could not start its sign-in flow.".into()),
            };
            tokio::spawn(async move { on_complete(result) });
            return ClaudeLogin { login_id, control: None };
        }
    };
    let (control, stdin, stdout, stderr) = child.into_parts();
    drop(stdin);
    // Nothing reads these pipes; an undrained pipe blocks the CLI once it has written a buffer's
    // worth (sign-in URLs, verbose retries) and the sign-in would hang forever.
    if let Some(mut stdout) = stdout {
        tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            while matches!(stdout.read(&mut buffer).await, Ok(n) if n > 0) {}
        });
    }
    if let Some(mut stderr) = stderr {
        tokio::spawn(async move {
            let mut buffer = [0u8; 8192];
            while matches!(stderr.read(&mut buffer).await, Ok(n) if n > 0) {}
        });
    }
    let watched = control.clone();
    let id = login_id.clone();
    tokio::spawn(async move {
        let (success, error) = tokio::select! {
            exit = watched.wait() => {
                if exit.code == Some(0) { (true, None) } else { (false, Some("Claude Code sign-in failed.".to_owned())) }
            }
            () = tokio::time::sleep(deadline) => (false, Some("Claude Code sign-in timed out.".to_owned())),
        };
        let error = match watched.kill_tree().await {
            Ok(()) => error,
            Err(_) => return on_complete(ClaudeLoginResult {
                login_id: id,
                success: false,
                error: Some("Claude Code sign-in could not stop.".into()),
            }),
        };
        on_complete(ClaudeLoginResult { login_id: id, success, error });
    });
    ClaudeLogin { login_id, control: Some(control) }
}

/// Signs out the default account, or with `account_home` that account's folder only.
pub async fn sign_out_claude(account_home: Option<&str>, run: Option<RunClaude>) -> Result<(), AuthError> {
    let run = run.unwrap_or_else(default_run);
    let result = run(vec!["auth".into(), "logout".into()], SIGN_OUT_TIMEOUT, run_options(account_home))
        .await
        .map_err(|e| AuthError::Run(e.to_string()))?;
    if result.code != Some(0) {
        return Err(AuthError::SignOut);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use egoista_proc::{CaptureError, CapturedCli};
    use serde_json::json;

    use super::*;

    type Calls = Arc<Mutex<Vec<(Vec<String>, Duration)>>>;

    fn fake_run(code: i32, stdout: &str) -> (Calls, RunClaude) {
        let calls: Calls = Arc::default();
        let sink = calls.clone();
        let stdout = stdout.to_owned();
        let run: RunClaude = Arc::new(move |args, limit, _| {
            sink.lock().unwrap().push((args, limit));
            let stdout = stdout.clone();
            Box::pin(async move { Ok::<_, CaptureError>(CapturedCli { code: Some(code), stdout, ..Default::default() }) })
        });
        (calls, run)
    }

    fn options(run: RunClaude, tier: Option<&'static str>) -> ClaudeAccountOptions {
        ClaudeAccountOptions {
            run: Some(run),
            read_rate_limit_tier: Some(Arc::new(move || Box::pin(async move { tier.map(str::to_owned) }))),
            account_home: None,
        }
    }

    fn value(account: &c::Account) -> Value {
        serde_json::to_value(account).unwrap()
    }

    #[tokio::test]
    async fn accepts_nullable_account_metadata() {
        for (email, plan) in [(Some("dev@example.test"), None), (None, Some("pro")), (None, None)] {
            let stdout = json!({"loggedIn": true, "authMethod": "claude.ai", "email": email, "subscriptionType": plan}).to_string();
            let (_, run) = fake_run(0, &stdout);
            let got = claude_account(&options(run, None)).await.unwrap();
            let mut want = json!({"signedIn": true});
            if let Some(email) = email {
                want["email"] = json!(email);
            }
            if plan.is_some() {
                want["plan"] = json!("Pro");
            }
            assert_eq!(value(&got), want);
        }
    }

    #[tokio::test]
    async fn labels_the_max_plan_with_its_rate_limit_tier() {
        for (tier, plan) in [(Some("default_claude_max_5x"), "Max x5"), (Some("default_claude_max_20x"), "Max x20"), (None, "Max")] {
            let (_, run) = fake_run(0, r#"{"loggedIn":true,"subscriptionType":"max"}"#);
            let got = claude_account(&options(run, tier)).await.unwrap();
            assert_eq!(value(&got), json!({"signedIn": true, "plan": plan}));
        }
    }

    #[test]
    fn keeps_an_unknown_plan_id_instead_of_hiding_it() {
        assert_eq!(claude_plan_label("something_new", None), "something_new");
        assert_eq!(claude_plan_label("pro", Some("default_claude_ai")), "Pro");
    }

    #[tokio::test]
    async fn does_not_collapse_a_failed_status_command_into_signed_out() {
        let (_, run) = fake_run(1, "");
        let error = claude_account(&options(run, None)).await.unwrap_err();
        assert_eq!(error.to_string(), "claude auth status exited with code 1");
    }

    #[tokio::test]
    async fn accepts_the_logged_out_json_claude_emits_with_exit_code_one() {
        let (calls, run) = fake_run(1, r#"{"loggedIn":false}"#);
        let got = claude_account(&options(run, None)).await.unwrap();
        assert_eq!(value(&got), json!({"signedIn": false}));
        // A slow status command gets 20 s, not the generic five.
        assert_eq!(*calls.lock().unwrap(), [(vec!["auth".to_owned(), "status".to_owned()], Duration::from_secs(20))]);
    }

    #[test]
    fn maps_the_status_without_vendor_only_account_fields() {
        let got = parse_claude_account(
            &json!({"loggedIn": true, "authMethod": "claude.ai", "email": "dev@example.test", "subscriptionType": "pro", "orgId": "private"}).to_string(),
        )
        .unwrap();
        assert_eq!(value(&got), json!({"signedIn": true, "email": "dev@example.test", "plan": "pro"}));
        assert!(matches!(parse_claude_account(r#"{"loggedIn":"yes"}"#), Err(AuthError::InvalidStatus)));
    }

    #[tokio::test]
    async fn uses_cli_auth_status_as_the_complete_account_authority() {
        let (calls, run) = fake_run(0, r#"{"loggedIn":true,"authMethod":"third_party","apiProvider":"vertex","email":"dev@example.test"}"#);
        let got = claude_account(&options(run, None)).await.unwrap();
        assert_eq!(value(&got), json!({"signedIn": true, "email": "dev@example.test"}));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sign_out_reports_a_refusal() {
        let (calls, run) = fake_run(0, "");
        sign_out_claude(None, Some(run)).await.unwrap();
        assert_eq!(calls.lock().unwrap()[0].0, ["auth", "logout"]);
        let (_, run) = fake_run(1, "");
        assert_eq!(sign_out_claude(None, Some(run)).await.unwrap_err().to_string(), "Claude Code could not sign out.");
    }

    #[cfg(unix)]
    type Collected = (Arc<Mutex<Vec<ClaudeLoginResult>>>, Arc<dyn Fn(ClaudeLoginResult) + Send + Sync>);

    #[cfg(unix)]
    fn collect() -> Collected {
        let results: Arc<Mutex<Vec<ClaudeLoginResult>>> = Arc::default();
        let sink = results.clone();
        (results, Arc::new(move |r| sink.lock().unwrap().push(r)))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_the_exit_of_the_sign_in_and_drains_a_chatty_one() {
        // Writes far more than a pipe holds; it only finishes when stdout is drained.
        let (results, on_complete) = collect();
        let login = start_login("sh", &["-c", "head -c 400000 /dev/zero; exit 0"], Env::new(), Duration::from_secs(60), on_complete);
        for _ in 0..200 {
            if !results.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(*results.lock().unwrap(), [ClaudeLoginResult { login_id: login.login_id, success: true, error: None }]);

        let (results, on_complete) = collect();
        start_login("sh", &["-c", "exit 3"], Env::new(), Duration::from_secs(60), on_complete);
        for _ in 0..200 {
            if !results.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(results.lock().unwrap()[0].error.as_deref(), Some("Claude Code sign-in failed."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_and_fails_an_abandoned_sign_in_after_its_deadline() {
        let (results, on_complete) = collect();
        let login = start_login("sh", &["-c", "sleep 30"], Env::new(), Duration::from_millis(100), on_complete);
        for _ in 0..200 {
            if !results.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            *results.lock().unwrap(),
            [ClaudeLoginResult { login_id: login.login_id, success: false, error: Some("Claude Code sign-in timed out.".into()) }]
        );
    }
}
