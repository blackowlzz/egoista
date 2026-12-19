//! How Claude Code is installed and updated (port of `updates.ts`).
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use egoista_proc::{
    platform::Platform,
    updates::{
        CliUpdate, CliUpdateSource, ReleaseError, VendorInstaller, cli_path, latest_brew_version, latest_npm_version,
        vendor_install_command,
    },
};
use futures_util::future::BoxFuture;
use serde_json::Value;

/// Anthropic's native installer, as https://code.claude.com/docs/en/setup runs it. It needs no
/// Node or npm, and it puts `claude` in ~/.local/bin, which the desktop PATH already searches.
/// `claude update` then updates that install.
pub fn claude_install_command(platform: Platform) -> String {
    vendor_install_command(
        &VendorInstaller { windows: "https://claude.ai/install.ps1".into(), posix: "https://claude.ai/install.sh".into() },
        platform,
    )
    .expect("the installer URLs are fixed and well-formed")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Stable,
    Latest,
}

impl Channel {
    fn tag(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Latest => "latest",
        }
    }
}

fn unreadable() -> ReleaseError {
    ReleaseError::Other("Could not read the Claude Code update channel.".into())
}

async fn release_channel(config_dir: &Path) -> Result<Channel, ReleaseError> {
    let raw = match tokio::fs::read_to_string(config_dir.join("settings.json")).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Channel::Latest),
        Err(_) => return Err(unreadable()),
    };
    let settings: Value = serde_json::from_str(&raw).map_err(|_| unreadable())?;
    Ok(if settings.get("autoUpdatesChannel").and_then(Value::as_str) == Some("stable") { Channel::Stable } else { Channel::Latest })
}

type Lookup = Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<String, ReleaseError>> + Send + Sync>;

/// The release lookups, replaceable in tests. `npm(package, tag)`; `brew(cask, "")`.
#[derive(Clone)]
pub struct ReleaseLookups {
    pub npm: Lookup,
    pub brew: Lookup,
}

impl Default for ReleaseLookups {
    fn default() -> Self {
        Self {
            npm: Arc::new(|package, tag| Box::pin(async move { latest_npm_version(&package, &tag).await })),
            brew: Arc::new(|cask, _| Box::pin(async move { latest_brew_version(&cask).await })),
        }
    }
}

fn config_dir() -> PathBuf {
    match std::env::var("CLAUDE_CONFIG_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => dirs::home_dir().unwrap_or_default().join(".claude"),
    }
}

/// Decides how this install updates and what the newest version is.
pub async fn check_claude_update(
    executable: Option<&Path>,
    config_dir: &Path,
    home: &Path,
    platform: Platform,
    lookups: &ReleaseLookups,
) -> Result<CliUpdate, ReleaseError> {
    let parts: Vec<String> = executable
        .map(|path| path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    let has = |name: &str| parts.iter().any(|part| part == name);
    if has("Caskroom") {
        let name = if has("claude-code@latest") { "claude-code@latest" } else { "claude-code" };
        let latest_version = (lookups.brew)(name.to_owned(), String::new()).await?;
        return Ok(CliUpdate { latest_version, command: Some(format!("brew upgrade --cask {name}")) });
    }
    let channel = release_channel(config_dir).await?;
    let latest_version = (lookups.npm)("@anthropic-ai/claude-code".to_owned(), channel.tag().to_owned()).await?;
    if parts.iter().any(|part| part.starts_with("Anthropic.ClaudeCode_")) {
        return Ok(CliUpdate { latest_version, command: Some("winget upgrade --id Anthropic.ClaudeCode --exact".into()) });
    }
    let native = has("versions")
        || has("node_modules")
        || (platform.is_windows() && executable == Some(home.join(".local").join("bin").join("claude.exe").as_path()));
    Ok(CliUpdate { latest_version, command: native.then(|| "claude update".to_owned()) })
}

pub struct ClaudeUpdates;

pub static CLAUDE_UPDATES: ClaudeUpdates = ClaudeUpdates;

impl CliUpdateSource for ClaudeUpdates {
    fn command(&self) -> &str {
        "claude"
    }

    fn url(&self) -> &str {
        "https://code.claude.com/docs/en/setup#update-claude-code"
    }

    fn check(&self, _current_version: &str) -> BoxFuture<'_, Result<CliUpdate, ReleaseError>> {
        Box::pin(async move {
            let executable = cli_path("claude", None).await;
            let home = dirs::home_dir().unwrap_or_default();
            check_claude_update(executable.as_deref(), &config_dir(), &home, Platform::current(), &ReleaseLookups::default()).await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use base64::Engine as _;

    use super::*;

    type Calls = Arc<Mutex<Vec<(String, String)>>>;

    fn lookups() -> (Calls, ReleaseLookups) {
        let calls: Calls = Arc::default();
        let (npm_calls, brew_calls) = (calls.clone(), calls.clone());
        let lookups = ReleaseLookups {
            npm: Arc::new(move |package, tag| {
                npm_calls.lock().unwrap().push((package, tag));
                Box::pin(async { Ok("2.1.263".to_owned()) })
            }),
            brew: Arc::new(move |cask, _| {
                brew_calls.lock().unwrap().push((format!("brew:{cask}"), String::new()));
                Box::pin(async { Ok("2.1.236".to_owned()) })
            }),
        };
        (calls, lookups)
    }

    fn native() -> PathBuf {
        ["local", "share", "claude", "versions", "2.1.226"].iter().collect()
    }

    async fn check(executable: &Path, config: &Path, lookups: &ReleaseLookups) -> CliUpdate {
        check_claude_update(Some(executable), config, Path::new("/home/dev"), Platform::Linux, lookups).await.unwrap()
    }

    #[tokio::test]
    async fn uses_the_configured_stable_channel_without_changing_the_preference() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"autoUpdatesChannel":"stable"}"#).unwrap();
        let (calls, lookups) = lookups();
        assert_eq!(check(&native(), dir.path(), &lookups).await.command.as_deref(), Some("claude update"));
        assert_eq!(*calls.lock().unwrap(), [("@anthropic-ai/claude-code".to_owned(), "stable".to_owned())]);
    }

    #[tokio::test]
    async fn uses_the_latest_channel_when_settings_have_not_been_created() {
        let dir = tempfile::tempdir().unwrap();
        let (calls, lookups) = lookups();
        check(&native(), dir.path(), &lookups).await;
        assert_eq!(calls.lock().unwrap()[0].1, "latest");
    }

    #[tokio::test]
    async fn refuses_to_guess_when_settings_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), "{broken").unwrap();
        let (_, lookups) = lookups();
        let error = check_claude_update(Some(&native()), dir.path(), Path::new("/h"), Platform::Linux, &lookups).await.unwrap_err();
        assert_eq!(error.to_string(), "Could not read the Claude Code update channel.");
    }

    #[tokio::test]
    async fn keeps_homebrew_casks_in_homebrew() {
        for cask in ["claude-code", "claude-code@latest"] {
            let dir = tempfile::tempdir().unwrap();
            let executable: PathBuf = ["prefix", "Caskroom", cask, "2.1.226", "claude"].iter().collect();
            let (calls, lookups) = lookups();
            let update = check(&executable, dir.path(), &lookups).await;
            assert_eq!(update.command, Some(format!("brew upgrade --cask {cask}")));
            assert_eq!(update.latest_version, "2.1.236");
            assert_eq!(*calls.lock().unwrap(), [(format!("brew:{cask}"), String::new())]);
        }
    }

    #[tokio::test]
    async fn does_not_assume_an_unknown_launcher_can_update_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (_, lookups) = lookups();
        let executable: PathBuf = ["custom", "claude"].iter().collect();
        assert_eq!(check(&executable, dir.path(), &lookups).await.command, None);
    }

    #[test]
    fn runs_install_ps1_from_claude_ai_on_windows_downloaded_before_it_runs() {
        let command = claude_install_command(Platform::Windows);
        assert!(command.starts_with("powershell.exe ") && command.contains(" -EncodedCommand "));
        let encoded = command.rsplit(' ').next().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let units: Vec<u16> = bytes.chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        let script = String::from_utf16(&units).unwrap();
        assert!(script.contains("$installer = Invoke-RestMethod -Uri 'https://claude.ai/install.ps1'"));
        assert!(script.contains("Invoke-Expression $installer"));
        assert!(!script.contains("npm"));
    }

    #[test]
    fn pipes_install_sh_from_claude_ai_to_bash_elsewhere() {
        for platform in [Platform::MacOs, Platform::Linux] {
            let command = claude_install_command(platform);
            assert!(command.contains(
                "installer=$(curl -fsSL --connect-timeout 15 --max-time 60 \"https://claude.ai/install.sh\") && printf"
            ));
            assert!(command.ends_with("| bash'"));
            assert!(!command.contains("npm"));
        }
    }
}
