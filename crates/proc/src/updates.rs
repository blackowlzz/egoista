//! CLI versions, release lookups and vendor installers.

use std::path::PathBuf;
use std::sync::LazyLock;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use regex::Regex;

use crate::cli::{command_override, locate_command};
use crate::desktop_path::{DesktopPathOptions, desktop_path};
use crate::platform::{Env, Platform, process_env, win32};

/// Why a release lookup failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    /// The service did not answer, or answered with an error status.
    #[error("The release service is unavailable. Try again later.")]
    Unavailable,
    /// The service answered without a usable version.
    #[error("The release service returned an invalid version.")]
    InvalidVersion,
    /// An adapter-specific failure.
    #[error("{0}")]
    Other(String),
}

/// What an update check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliUpdate {
    /// The newest available version.
    pub latest_version: String,
    /// The command that installs it, when the adapter knows one.
    pub command: Option<String>,
}

/// How an adapter checks its CLI for updates.
pub trait CliUpdateSource: Send + Sync {
    /// The CLI's command name.
    fn command(&self) -> &str;
    /// Where users read about releases.
    fn url(&self) -> &str;
    /// The newest version for an installed `current_version`.
    fn check(&self, current_version: &str) -> BoxFuture<'_, Result<CliUpdate, ReleaseError>>;
}

static VERSION_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Av?([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?)(?:\+[0-9A-Za-z.-]+)?\z").expect("valid regex")
});

/// The first whitespace-separated `x.y.z[-pre][+build]` token of `value`,
/// without its `v` and build metadata. Version-shaped command text such as
/// `1.0.0; echo bad` is not a version.
pub fn cli_version(value: &str) -> Option<String> {
    value
        .split(crate::platform::is_js_space)
        .find_map(|token| VERSION_TOKEN.captures(token).map(|captures| captures[1].to_string()))
}

/// Whether `latest` is newer than `current`, comparing numeric release parts
/// and SemVer prereleases, never display strings.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (Some(a), Some(b)) = (cli_version(current), cli_version(latest)) else { return false };
    let parts = |value: &str| -> (Vec<f64>, String) {
        let (release, pre) = value.split_once('-').unwrap_or((value, ""));
        (release.split('.').map(|n| n.parse().unwrap_or(0.0)).collect(), pre.to_string())
    };
    let (left, left_pre) = parts(&a);
    let (right, right_pre) = parts(&b);
    for i in 0..3 {
        if left[i] != right[i] {
            return right[i] > left[i];
        }
    }
    if left_pre.is_empty() || right_pre.is_empty() {
        return !left_pre.is_empty() && right_pre.is_empty();
    }
    let l: Vec<&str> = left_pre.split('.').collect();
    let r: Vec<&str> = right_pre.split('.').collect();
    for i in 0..l.len().max(r.len()) {
        let (Some(li), Some(ri)) = (l.get(i), r.get(i)) else {
            return l.get(i).is_none();
        };
        if li == ri {
            continue;
        }
        let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let (ln, rn) = (numeric(li), numeric(ri));
        if ln != rn {
            return ln;
        }
        return if ln { ri.parse::<f64>().unwrap_or(0.0) > li.parse::<f64>().unwrap_or(0.0) } else { ri > li };
    }
    false
}

/// Where a vendor publishes its own install scripts, as its docs give them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorInstaller {
    /// The PowerShell script the docs run as `irm <url> | iex`.
    pub windows: String,
    /// The bash script the docs run as `curl -fsSL <url> | bash`.
    pub posix: String,
}

/// A URL that cannot be spliced into the quoted installer command.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Not an installer URL: {0}")]
pub struct NotAnInstallerUrl(pub String);

/// `^https://[\w.-]+(?:/[\w./?=&%-]*)?$` with ASCII `\w`.
fn is_installer_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = match rest.find('/') {
        Some(at) => (&rest[..at], Some(&rest[at..])),
        None => (rest, None),
    };
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !host.is_empty()
        && host.chars().all(|c| word(c) || c == '.' || c == '-')
        && path.is_none_or(|path| path.chars().all(|c| word(c) || "./?=&%-".contains(c)))
}

/// The command that runs a vendor's official installer the way its docs do,
/// except that the script is downloaded completely before any of it runs: a
/// failed or cut-off download exits non-zero instead of running half a script.
/// Only the download is held to strict errors on Windows; the script then runs
/// under PowerShell's defaults, as under `irm | iex`. The server runs the
/// result through `cmd.exe` on Windows and through the user's shell elsewhere.
pub fn vendor_install_command(installer: &VendorInstaller, platform: Platform) -> Result<String, NotAnInstallerUrl> {
    let url = if platform.is_windows() { &installer.windows } else { &installer.posix };
    // The URL is spliced into quoted shell text, so it may not carry any quoting.
    if !is_installer_url(url) {
        return Err(NotAnInstallerUrl(url.clone()));
    }
    if platform.is_windows() {
        let script = format!(
            "$ErrorActionPreference = 'Stop'; $installer = Invoke-RestMethod -Uri '{url}'; $ErrorActionPreference = 'Continue'; Invoke-Expression $installer"
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        return Ok(format!(
            "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {encoded}"
        ));
    }
    // The vendors' scripts use bash syntax, so they run in bash as documented.
    Ok(format!(
        "/bin/sh -c 'installer=$(curl -fsSL --connect-timeout 15 --max-time 60 \"{url}\") && printf \"%s\" \"$installer\" | bash'"
    ))
}

/// JavaScript's `encodeURIComponent`.
fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The npm registry URL for a package's dist-tag.
pub fn npm_release_url(package: &str, tag: &str) -> String {
    format!("https://registry.npmjs.org/{}/{}", encode_uri_component(package), encode_uri_component(tag))
}

/// The Homebrew API URL for a cask.
pub fn brew_release_url(cask: &str) -> String {
    format!("https://formulae.brew.sh/api/cask/{}.json", encode_uri_component(cask))
}

/// The version in a release service's JSON answer (`{"version": "..."}`).
pub fn release_version_from_body(ok: bool, body: &[u8]) -> Result<String, ReleaseError> {
    if !ok {
        return Err(ReleaseError::Unavailable);
    }
    let data: serde_json::Value = serde_json::from_slice(body).map_err(|_| ReleaseError::InvalidVersion)?;
    data.get("version").and_then(serde_json::Value::as_str).and_then(cli_version).ok_or(ReleaseError::InvalidVersion)
}

#[cfg(feature = "http")]
static HTTP: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build().ok()
});

#[cfg(feature = "http")]
async fn release_version(url: &str) -> Result<String, ReleaseError> {
    let client = HTTP.as_ref().ok_or(ReleaseError::Unavailable)?;
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| ReleaseError::Unavailable)?;
    let ok = response.status().is_success();
    let body = response.bytes().await.map_err(|_| ReleaseError::Unavailable)?;
    release_version_from_body(ok, &body)
}

/// The version npm publishes under `tag` for `package` (5 s limit).
#[cfg(feature = "http")]
pub async fn latest_npm_version(package: &str, tag: &str) -> Result<String, ReleaseError> {
    release_version(&npm_release_url(package, tag)).await
}

/// The version Homebrew currently ships for a cask (5 s limit).
#[cfg(feature = "http")]
pub async fn latest_brew_version(cask: &str) -> Result<String, ReleaseError> {
    release_version(&brew_release_url(cask)).await
}

static NPM_SHIM_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)"%~?dp0%?\\([^"%\r\n]*node_modules\\[^"%\r\n]+)""#).expect("valid regex")
});

/// The first quoted `%dp0%`-relative path into `node_modules` that a cmd shim starts.
pub(crate) fn npm_shim_target(text: &str) -> Option<String> {
    NPM_SHIM_TARGET.captures(text).map(|captures| captures[1].to_string())
}

/// The binary the desktop actually runs for `command`, with links resolved.
/// Callers read the install method from it: a POSIX global install's symlink
/// resolves into `node_modules`, and on Windows an npm `.cmd` shim is followed
/// to the file it starts there.
pub async fn cli_path(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    if let Some(executable) = command_override(command) {
        return tokio::fs::canonicalize(executable).await.ok();
    }
    if Platform::current().is_windows() {
        return windows_cli_path(command, environment).await;
    }
    let owned;
    let env = match environment {
        Some(env) => env,
        None => {
            owned = process_env();
            &owned
        }
    };
    let current = env.get("PATH").map(String::as_str).unwrap_or("");
    let search = desktop_path(Some(current), &DesktopPathOptions { env: Some(env), ..Default::default() });
    for directory in search.split(Platform::current().path_delimiter()) {
        if let Ok(real) = tokio::fs::canonicalize(std::path::Path::new(directory).join(command)).await {
            return Some(real);
        }
    }
    None
}

async fn windows_cli_path(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    let located = locate_command(command, environment).await?;
    let located_text = located.to_string_lossy().into_owned();
    if win32::extname(&located_text).eq_ignore_ascii_case(".cmd") {
        let text = tokio::fs::read_to_string(&located).await.unwrap_or_default();
        if let Some(target) = npm_shim_target(&text) {
            let joined = win32::join(&[&win32::dirname(&located_text), &target]);
            if let Ok(resolved) = tokio::fs::canonicalize(joined).await {
                return Some(resolved);
            }
        }
    }
    tokio::fs::canonicalize(located).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_versions() {
        for (current, latest, expected) in [
            ("codex-cli 0.9.0", "0.10.0", true),
            ("2.1.226 (Claude Code)", "2.1.263", true),
            ("v1.0.13", "1.0.13", false),
            ("1.1.0", "1.0.99", false),
            ("1.0.0-alpha.9", "1.0.0-alpha.10", true),
            ("1.0.0-alpha.10", "1.0.0-alpha.9", false),
            ("1.0.0-alpha.1", "1.0.0", true),
            ("1.0.0", "1.0.0-alpha.1", false),
            ("1.0.0+build", "1.0.0+new-build", false),
            ("unknown", "2.0.0", false),
            ("1.0.0", "bad-release", false),
            ("1.0.0-alpha", "1.0.0-alpha.1", true),
            ("1.0.0-beta", "1.0.0-alpha", false),
        ] {
            assert_eq!(is_newer_version(current, latest), expected, "{current} -> {latest}");
        }
    }

    #[test]
    fn does_not_parse_version_shaped_command_text() {
        assert_eq!(cli_version("1.0.0; echo bad"), None);
        assert_eq!(cli_version("2.1.226 (Claude Code)").as_deref(), Some("2.1.226"));
        assert_eq!(cli_version("v1.2.3-rc.1+abc").as_deref(), Some("1.2.3-rc.1"));
    }

    #[test]
    fn uses_fixed_release_hosts() {
        assert_eq!(
            npm_release_url("@anthropic-ai/claude-code", "stable"),
            "https://registry.npmjs.org/%40anthropic-ai%2Fclaude-code/stable"
        );
        assert_eq!(brew_release_url("codex"), "https://formulae.brew.sh/api/cask/codex.json");
    }

    #[test]
    fn refuses_failed_and_malformed_release_responses() {
        assert_eq!(release_version_from_body(true, br#"{"version":"2.1.236"}"#).as_deref(), Ok("2.1.236"));
        assert_eq!(release_version_from_body(false, b""), Err(ReleaseError::Unavailable));
        assert_eq!(release_version_from_body(true, br#"{"version":"; bad"}"#), Err(ReleaseError::InvalidVersion));
        assert!(ReleaseError::Unavailable.to_string().contains("unavailable"));
        assert!(ReleaseError::InvalidVersion.to_string().contains("invalid version"));
    }

    fn installer() -> VendorInstaller {
        VendorInstaller {
            windows: "https://vendor.example/install.ps1".into(),
            posix: "https://vendor.example/install.sh".into(),
        }
    }

    fn decode_script(command: &str) -> String {
        let encoded = command.rsplit(' ').next().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn fetches_the_whole_powershell_script_before_running_it() {
        let command = vendor_install_command(&installer(), Platform::Windows).unwrap();
        assert!(command.starts_with(
            "powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand "
        ));
        assert_eq!(
            decode_script(&command),
            "$ErrorActionPreference = 'Stop'; $installer = Invoke-RestMethod -Uri 'https://vendor.example/install.ps1'; $ErrorActionPreference = 'Continue'; Invoke-Expression $installer"
        );
    }

    #[test]
    fn pipes_the_fetched_bash_script_to_bash() {
        for platform in [Platform::MacOs, Platform::Linux] {
            assert_eq!(
                vendor_install_command(&installer(), platform).unwrap(),
                "/bin/sh -c 'installer=$(curl -fsSL --connect-timeout 15 --max-time 60 \"https://vendor.example/install.sh\") && printf \"%s\" \"$installer\" | bash'"
            );
        }
    }

    #[test]
    fn refuses_urls_that_could_break_out_of_the_quoted_command() {
        for url in [
            "https://vendor.example/install'; calc; '",
            "https://vendor.example/$(id)",
            "https://vendor.example/install \"x\"",
            "http://vendor.example/install.sh",
            "file:///tmp/install.sh",
        ] {
            let bad = VendorInstaller { windows: url.into(), posix: url.into() };
            for platform in [Platform::Windows, Platform::Linux] {
                assert!(vendor_install_command(&bad, platform).unwrap_err().to_string().contains("Not an installer URL"));
            }
        }
    }

    #[test]
    fn keeps_a_query_string_inside_the_quotes() {
        let query = VendorInstaller { windows: "https://vendor.example/install?win32=true".into(), ..installer() };
        let script = decode_script(&vendor_install_command(&query, Platform::Windows).unwrap());
        assert!(script.contains("-Uri 'https://vendor.example/install?win32=true'"));
    }

    #[test]
    fn follows_an_npm_shim_into_node_modules() {
        let shim = "@ECHO off\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\"   %*\r\n";
        assert_eq!(npm_shim_target(shim).as_deref(), Some("node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe"));
        assert_eq!(npm_shim_target("@echo off\r\nnode x.js %*"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolves_an_override_and_a_path_link_to_the_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-cli");
        std::fs::write(&real, "").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(&real, bin.join("egoista-link-cli")).unwrap();
        let env: Env = [("PATH".to_string(), bin.to_string_lossy().into_owned()), ("HOME".to_string(), "/nonexistent".to_string())]
            .into_iter()
            .collect();
        let expected = std::fs::canonicalize(&real).unwrap();
        assert_eq!(cli_path("egoista-link-cli", Some(&env)).await, Some(expected.clone()));
        crate::cli::set_command_override("egoista-update-test", Some(&bin.join("egoista-link-cli").to_string_lossy()));
        assert_eq!(cli_path("egoista-update-test", None).await, Some(expected));
        crate::cli::set_command_override("egoista-update-test", None);
    }

    /// Runs the real installer command against a local stand-in for the vendor host.
    #[cfg(unix)]
    #[tokio::test]
    async fn runs_the_downloaded_script_and_reports_failures_as_exit_codes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for tool in ["curl", "bash"] {
            if !crate::cli::is_installed(tool, None).await {
                return;
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = vec![0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).into_owned();
                let route = text.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, body) = match route.as_str() {
                    "/ok" => ("200 OK", "[[ -n \"$BASH_VERSION\" ]] && echo vendor-installer-ran"),
                    "/exit" => ("200 OK", "echo vendor-installer-started; exit 7"),
                    _ => ("500 Internal Server Error", "echo vendor-error-page-ran"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let run = |route: &str| {
            let command = vendor_install_command(&installer(), Platform::Linux)
                .unwrap()
                .replace("https://vendor.example/install.sh", &format!("http://127.0.0.1:{port}{route}"));
            async move { tokio::process::Command::new("/bin/sh").arg("-c").arg(command).output().await.unwrap() }
        };
        let ok = run("/ok").await;
        assert!(String::from_utf8_lossy(&ok.stdout).contains("vendor-installer-ran"));
        let missing = run("/missing").await;
        assert_ne!(missing.status.code(), Some(0));
        assert!(!String::from_utf8_lossy(&missing.stdout).contains("vendor-error-page-ran"));
        assert_eq!(run("/exit").await.status.code(), Some(7));
    }
}
