//! The PATH a GUI-launched desktop process can actually use.
//!
//! Finder, Explorer and app launchers do not load a login shell, so user CLI
//! shims in `~/.local/bin`, Homebrew and npm global bins are missing even when
//! the same machine's terminal has them. Provider detection, `spawn_cli` and
//! the terminal all read this PATH.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use tokio::time::Instant;

use crate::platform::{Env, Platform, env_get_ci, posix_join, process_env, win32};

/// Inputs for [`desktop_path`]; every field defaults to this process.
#[derive(Clone, Copy, Debug, Default)]
pub struct DesktopPathOptions<'a> {
    /// Which platform's rules apply.
    pub platform: Option<Platform>,
    /// The user's home folder.
    pub home: Option<&'a str>,
    /// The environment the PATH and the per-user folders are read from.
    pub env: Option<&'a Env>,
    /// Registry PATH entries to add on Windows; defaults to the process-wide cache.
    pub registry: Option<&'a RegistryPath>,
}

/// The desktop-safe PATH: `current` (or the environment's PATH) first, then
/// the per-user and package-manager bin folders a login shell would add,
/// without duplicates (case-insensitively on Windows).
pub fn desktop_path(current: Option<&str>, options: &DesktopPathOptions<'_>) -> String {
    let platform = options.platform.unwrap_or_else(Platform::current);
    let owned_env;
    let env = match options.env {
        Some(env) => env,
        None => {
            owned_env = process_env();
            &owned_env
        }
    };
    let current = match current {
        Some(current) => current.to_string(),
        None if platform.is_windows() => env_get_ci(env, "path").unwrap_or("").to_string(),
        None => env.get("PATH").cloned().unwrap_or_default(),
    };
    let home = match options.home {
        Some(home) => home.to_string(),
        None => home_dir(platform, env),
    };
    let registry = options.registry.unwrap_or_else(|| RegistryPath::global());
    let delimiter = platform.path_delimiter();
    let extra = extra_directories(platform, &home, env, &registry.entries());
    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<String> = Vec::new();
    for entry in current.split(delimiter).map(str::to_string).chain(extra.into_iter().flatten()) {
        if entry.is_empty() {
            continue;
        }
        let key = if platform.is_windows() { entry.to_lowercase() } else { entry.clone() };
        if seen.insert(key) {
            entries.push(entry);
        }
    }
    entries.join(&delimiter.to_string())
}

/// Put the desktop-safe PATH on `env` (as `PATH`, removing other spellings on
/// Windows) and return it.
pub fn apply_desktop_path(env: &mut Env) -> String {
    apply_desktop_path_for(env, Platform::current())
}

pub(crate) fn apply_desktop_path_for(env: &mut Env, platform: Platform) -> String {
    let next = desktop_path(
        None,
        &DesktopPathOptions { platform: Some(platform), env: Some(env), ..Default::default() },
    );
    if platform.is_windows() {
        env.retain(|key, _| !key.eq_ignore_ascii_case("path"));
    }
    env.insert("PATH".to_string(), next.clone());
    next
}

fn home_dir(platform: Platform, env: &Env) -> String {
    let from_env = if platform.is_windows() {
        env.get("USERPROFILE").or_else(|| env.get("HOME"))
    } else {
        env.get("HOME")
    };
    if let Some(home) = from_env {
        return home.clone();
    }
    #[allow(deprecated)]
    std::env::home_dir().map(|home| home.to_string_lossy().into_owned()).unwrap_or_default()
}

fn extra_directories(
    platform: Platform,
    home: &str,
    env: &Env,
    registry: &[String],
) -> Vec<Option<String>> {
    if platform.is_windows() {
        let j = |base: &str, parts: &[&str]| {
            let mut all = vec![base];
            all.extend_from_slice(parts);
            win32::join(&all)
        };
        let appdata = env.get("APPDATA");
        let local = env.get("LOCALAPPDATA");
        let local_join = |parts: &[&str]| local.map(|local| j(local, parts));
        let mut out: Vec<Option<String>> = registry.iter().cloned().map(Some).collect();
        out.extend([
            appdata.map(|appdata| j(appdata, &["npm"])),
            local_join(&["Microsoft", "WindowsApps"]),
            local_join(&["pnpm"]),
            // Cursor's installer, whose PATH change a running shell never sees.
            local_join(&["cursor-agent"]),
            local_join(&["Programs", "OpenAI", "Codex", "bin"]),
            // Antigravity's installer, whose PATH change a running shell never sees.
            local_join(&["agy", "bin"]),
            // winget's links for command-line packages such as Claude Code.
            local_join(&["Microsoft", "WinGet", "Links"]),
        ]);
        out.extend(user_bins().iter().map(|parts| Some(j(home, parts))));
        out.push(Some(j(home, &["scoop", "shims"])));
        out.push(env.get("ProgramData").map(|data| j(data, &["chocolatey", "bin"])));
        return out;
    }
    let mut out: Vec<Option<String>> =
        user_bins().iter().map(|parts| Some(posix_join(home, parts))).collect();
    out.push((platform == Platform::MacOs).then(|| posix_join(home, &["Library", "pnpm", "bin"])));
    out.push(Some("/opt/homebrew/bin".to_string()));
    out.push(Some("/usr/local/bin".to_string()));
    out
}

fn user_bins() -> [&'static [&'static str]; 8] {
    [
        &[".local", "bin"],
        &["bin"],
        &[".cargo", "bin"],
        &[".bun", "bin"],
        &[".deno", "bin"],
        &[".volta", "bin"],
        &[".asdf", "shims"],
        // Grok's official installer, whose PATH change a running shell never sees.
        &[".grok", "bin"],
    ]
}

/// Exports one registry key to a `.reg` file, the way `reg.exe export` does.
pub type RegistryExport =
    Arc<dyn Fn(String, PathBuf) -> BoxFuture<'static, std::io::Result<()>> + Send + Sync>;

const ENVIRONMENT_KEYS: [&str; 2] = [
    // Windows builds a new process's PATH as the machine PATH, then the user's.
    "HKLM\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment",
    "HKCU\\Environment",
];
const REGISTRY_PATH_TTL: Duration = Duration::from_secs(10);
const REGISTRY_EXPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// The PATH Windows would give a process started now, read from the registry.
///
/// The desktop's PATH is fixed when it launches, and an installer that runs
/// later (agy, Grok, Cursor, winget) adds its folder in the registry, so a
/// fresh install stayed invisible until a restart. [`desktop_path`] appends
/// these entries after the inherited PATH.
#[derive(Clone, Default)]
pub struct RegistryPath {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    entries: RwLock<Vec<String>>,
    read: Mutex<Option<(Instant, Shared<BoxFuture<'static, ()>>)>>,
}

/// Options for [`RegistryPath::refresh`].
#[derive(Clone, Default)]
pub struct RefreshOptions {
    /// Platform to act for; nothing happens off Windows.
    pub platform: Option<Platform>,
    /// Environment used to expand `%VARIABLES%`; defaults to this process.
    pub env: Option<Env>,
    /// Exporter standing in for `reg.exe`.
    pub run: Option<RegistryExport>,
}

impl std::fmt::Debug for RegistryPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryPath").field("entries", &self.entries()).finish()
    }
}

impl RegistryPath {
    /// An empty, independent cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The process-wide cache that [`desktop_path`] reads by default.
    pub fn global() -> &'static RegistryPath {
        static GLOBAL: LazyLock<RegistryPath> = LazyLock::new(RegistryPath::new);
        &GLOBAL
    }

    /// What the last successful read found.
    pub fn entries(&self) -> Vec<String> {
        self.inner.entries.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Re-read the registry PATH. Runs at most every 10 s (concurrent callers
    /// share one read), never fails, and keeps the last answer on failure.
    pub async fn refresh(&self, options: RefreshOptions) {
        if !options.platform.unwrap_or_else(Platform::current).is_windows() {
            return;
        }
        let done = {
            let mut read = self.inner.read.lock().unwrap_or_else(|e| e.into_inner());
            match read.as_ref() {
                Some((at, done)) if at.elapsed() < REGISTRY_PATH_TTL => done.clone(),
                _ => {
                    let inner = self.inner.clone();
                    let run = options.run.unwrap_or_else(default_exporter);
                    let env = options.env.unwrap_or_else(process_env);
                    let done = async move {
                        if let Some(entries) = read_registry_path(run, &env).await {
                            *inner.entries.write().unwrap_or_else(|e| e.into_inner()) = entries;
                        }
                    }
                    .boxed()
                    .shared();
                    *read = Some((Instant::now(), done.clone()));
                    done
                }
            }
        };
        done.await;
    }

    /// Make the next refresh read the registry again.
    pub fn expire(&self) {
        *self.inner.read.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// [`RegistryPath::refresh`] on the process-wide cache.
pub async fn refresh_windows_path(options: RefreshOptions) {
    RegistryPath::global().refresh(options).await;
}

/// [`RegistryPath::expire`] on the process-wide cache.
pub fn expire_windows_path() {
    RegistryPath::global().expire();
}

fn default_exporter() -> RegistryExport {
    Arc::new(|key, file| {
        async move {
            // The full path: a reg.exe earlier on PATH must not answer instead.
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            let reg = win32::join(&[&root, "System32", "reg.exe"]);
            let mut command = tokio::process::Command::new(reg);
            command
                .arg("export")
                .arg(key)
                .arg(file)
                .arg("/y")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(crate::kill::CREATE_NO_WINDOW);
            let status = tokio::time::timeout(REGISTRY_EXPORT_TIMEOUT, command.status())
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "reg.exe timed out"))??;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("reg.exe failed: {status}")))
            }
        }
        .boxed()
    })
}

async fn read_registry_path(run: RegistryExport, env: &Env) -> Option<Vec<String>> {
    let folder = tempfile::Builder::new().prefix("egoista-path-").tempdir().ok()?;
    let reads = ENVIRONMENT_KEYS.iter().enumerate().map(|(index, key)| {
        let file = folder.path().join(format!("{index}.reg"));
        let run = run.clone();
        async move {
            run((*key).to_string(), file.clone()).await.ok()?;
            parse_registry_path(&tokio::fs::read(&file).await.ok()?)
        }
    });
    let values = futures_util::future::join_all(reads).await;
    if values.iter().all(Option::is_none) {
        return None;
    }
    Some(
        values
            .iter()
            .flat_map(|value| value.as_deref().unwrap_or("").split(';'))
            .map(|entry| expand_variables(strip_quotes(entry.trim()), env))
            .filter(|entry| !entry.is_empty() && !entry.contains('%'))
            .collect(),
    )
}

fn strip_quotes(entry: &str) -> &str {
    let entry = entry.strip_prefix('"').unwrap_or(entry);
    entry.strip_suffix('"').unwrap_or(entry)
}

/// The `Path` value of one exported Environment key, as text.
///
/// Reads both a `REG_SZ` string and a `REG_EXPAND_SZ` hex value wrapped over
/// several lines, from UTF-16LE (with BOM, as `reg.exe` writes) or UTF-8.
pub fn parse_registry_path(content: &[u8]) -> Option<String> {
    let text = if content.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> =
            content[2..].as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(content).into_owned()
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let unwrapped = unwrap_continuations(text);
    let line = unwrapped
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .find(|line| line.len() >= 7 && line[..7].eq_ignore_ascii_case("\"path\"="))?;
    let value = &line[line.find('=')? + 1..];
    if let Some(quoted) = value.strip_prefix('"') {
        // REG_SZ: a quoted string with `\\` and `\"` escapes.
        let inner = quoted.strip_suffix('"').unwrap_or(quoted);
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' && matches!(chars.peek(), Some('"' | '\\')) {
                out.push(chars.next().unwrap_or('\\'));
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    // REG_EXPAND_SZ: hex(2) bytes of NUL-terminated UTF-16LE.
    let hex = value
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("hex(2):"))
        .map(|_| &value[7..])?;
    let mut bytes = Vec::new();
    for byte in hex.split(',').filter(|byte| !byte.is_empty()) {
        bytes.push(u8::from_str_radix(byte, 16).ok()?);
    }
    let units: Vec<u16> =
        bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_string())
}

/// A long hex value wraps: a line ends in `,\` and the next one is indented.
fn unwrap_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(",\\") {
        let after = &rest[at + 2..];
        let after_break = after.strip_prefix("\r\n").or_else(|| after.strip_prefix('\n'));
        match after_break {
            Some(next) => {
                out.push_str(&rest[..at]);
                out.push(',');
                rest = next.trim_start_matches(char::is_whitespace);
            }
            None => {
                out.push_str(&rest[..at + 2]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn expand_variables(value: &str, env: &Env) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find(['%', ';']) {
            Some(end) if after.as_bytes()[end] == b'%' && end > 0 => {
                let name = &after[..end];
                match env.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)) {
                    Some((_, found)) => out.push_str(found),
                    None => out.push_str(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn opts<'a>(platform: Platform, home: &'a str, env: &'a Env, registry: &'a RegistryPath) -> DesktopPathOptions<'a> {
        DesktopPathOptions { platform: Some(platform), home: Some(home), env: Some(env), registry: Some(registry) }
    }

    /// An Environment key exported the way reg.exe writes it: UTF-16LE, wrapped hex.
    fn exported_key(value: Option<&str>, string_kind: bool) -> Vec<u8> {
        let mut path_line = String::new();
        if let Some(value) = value {
            if string_kind {
                path_line =
                    format!("\"Path\"=\"{}\"\r\n", value.replace('\\', "\\\\").replace('"', "\\\""));
            } else {
                let bytes: Vec<String> = format!("{value}\0")
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                let rows: Vec<String> = bytes.chunks(25).map(|row| row.join(",")).collect();
                path_line = format!("\"Path\"=hex(2):{}\r\n", rows.join(",\\\r\n  "));
            }
        }
        let text = format!(
            "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Environment]\r\n\"TEMP\"=hex(2):25,00,54,00,25,00,00,00\r\n{path_line}\"OneDrive\"=\"C:\\\\Users\\\\tester\\\\OneDrive\"\r\n\r\n"
        );
        let mut out = vec![0xff, 0xfe];
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        out
    }

    fn registry(machine: Option<&'static str>, user: Option<&'static str>, calls: Arc<AtomicUsize>) -> RegistryExport {
        Arc::new(move |key, file| {
            calls.fetch_add(1, Ordering::SeqCst);
            let value = if key.starts_with("HKCU") { user } else { machine };
            async move { std::fs::write(file, exported_key(value, false)) }.boxed()
        })
    }

    #[test]
    fn reads_the_windows_path_spelling_from_a_copied_environment() {
        let reg = RegistryPath::new();
        let e = env(&[("Path", "C:\\Windows\\System32;C:\\tools")]);
        let result = desktop_path(None, &opts(Platform::Windows, "C:\\Users\\t", &e, &reg));
        let parts: Vec<&str> = result.split(';').take(2).collect();
        assert_eq!(parts, ["C:\\Windows\\System32", "C:\\tools"]);
    }

    #[test]
    fn keeps_inherited_entries_first_and_adds_user_bins() {
        let reg = RegistryPath::new();
        let home = "/Users/harness-desktop-path-home";
        let e = Env::new();
        let result = desktop_path(Some("/system/bin:/opt/app/bin"), &opts(Platform::MacOs, home, &e, &reg));
        let parts: Vec<&str> = result.split(':').collect();
        assert_eq!(&parts[..2], ["/system/bin", "/opt/app/bin"]);
        assert!(parts.contains(&"/Users/harness-desktop-path-home/.local/bin"));
        assert!(parts.contains(&"/opt/homebrew/bin"));
        assert!(parts.contains(&"/Users/harness-desktop-path-home/Library/pnpm/bin"));
    }

    #[test]
    fn does_not_duplicate_a_user_bin_already_on_path() {
        let reg = RegistryPath::new();
        let e = Env::new();
        let result = desktop_path(Some("/usr/bin:/Users/tester/.local/bin"), &opts(Platform::MacOs, "/Users/tester", &e, &reg));
        assert_eq!(result.split(':').filter(|p| *p == "/Users/tester/.local/bin").count(), 1);
    }

    #[test]
    fn adds_windows_installer_folders_before_a_path_refresh() {
        let reg = RegistryPath::new();
        let local = "C:\\Users\\tester\\AppData\\Local";
        let e = env(&[("APPDATA", "C:\\Users\\tester\\AppData\\Roaming"), ("LOCALAPPDATA", local)]);
        let result = desktop_path(Some("C:\\Windows\\System32"), &opts(Platform::Windows, "C:\\Users\\tester", &e, &reg));
        let parts: Vec<&str> = result.split(';').collect();
        for expected in [
            "C:\\Users\\tester\\AppData\\Roaming\\npm",
            "C:\\Users\\tester\\.local\\bin",
            "C:\\Users\\tester\\AppData\\Local\\Programs\\OpenAI\\Codex\\bin",
            "C:\\Users\\tester\\AppData\\Local\\cursor-agent",
            "C:\\Users\\tester\\AppData\\Local\\agy\\bin",
            "C:\\Users\\tester\\AppData\\Local\\Microsoft\\WinGet\\Links",
            "C:\\Users\\tester\\.grok\\bin",
        ] {
            assert!(parts.contains(&expected), "missing {expected}");
        }
        let e = Env::new();
        let posix = desktop_path(Some("/usr/bin"), &opts(Platform::MacOs, "/Users/tester", &e, &reg));
        assert!(posix.split(':').any(|p| p == "/Users/tester/.grok/bin"));
    }

    #[test]
    fn writes_the_desktop_path_back_onto_the_environment() {
        let home = if cfg!(windows) { "C:\\Users\\tester" } else { "/Users/tester" };
        let mut e = env(&[
            ("PATH", if cfg!(windows) { "C:\\Windows\\System32" } else { "/usr/bin" }),
            ("HOME", home),
            ("USERPROFILE", home),
        ]);
        let next = apply_desktop_path(&mut e);
        assert_eq!(e["PATH"], next);
        let local = std::path::Path::new(home).join(".local").join("bin");
        assert!(next.split(Platform::current().path_delimiter()).any(|p| std::path::Path::new(p) == local));
    }

    #[test]
    fn normalizes_windows_path_aliases_and_preserves_an_explicit_override() {
        let mut e = env(&[("Path", "C:\\inherited"), ("PATH", "C:\\override")]);
        apply_desktop_path_for(&mut e, Platform::Windows);
        let keys: Vec<&String> = e.keys().filter(|k| k.eq_ignore_ascii_case("path")).collect();
        assert_eq!(keys, ["PATH"]);
        assert_eq!(e["PATH"].split(';').next(), Some("C:\\override"));
    }

    #[test]
    fn reads_an_expandable_path_wrapped_over_several_lines() {
        let value = "%LOCALAPPDATA%\\agy\\bin;C:\\Users\\Jürgen\\tools;C:\\Program Files\\Vendor CLI";
        assert_eq!(parse_registry_path(&exported_key(Some(value), false)).as_deref(), Some(value));
    }

    #[test]
    fn reads_a_plain_string_path_and_undoes_its_escapes() {
        assert_eq!(
            parse_registry_path(&exported_key(Some("C:\\tools;D:\\a \"b\""), true)).as_deref(),
            Some("C:\\tools;D:\\a \"b\"")
        );
        assert_eq!(parse_registry_path(&exported_key(None, false)), None);
    }

    #[tokio::test]
    async fn adds_a_registry_folder_after_the_inherited_path() {
        let reg = RegistryPath::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let e = env(&[("LOCALAPPDATA", "C:\\Users\\tester\\AppData\\Local")]);
        reg.refresh(RefreshOptions {
            platform: Some(Platform::Windows),
            env: Some(e.clone()),
            run: Some(registry(
                Some("C:\\Windows\\System32;C:\\machine-tools"),
                Some("%LOCALAPPDATA%\\fresh-cli\\bin;%NOT_SET%\\bin"),
                calls.clone(),
            )),
        })
        .await;
        let result = desktop_path(Some("C:\\Windows\\System32"), &opts(Platform::Windows, "C:\\Users\\tester", &e, &reg));
        let entries: Vec<&str> = result.split(';').collect();
        assert_eq!(entries[0], "C:\\Windows\\System32");
        assert_eq!(entries.iter().filter(|e| **e == "C:\\Windows\\System32").count(), 1);
        let machine = entries.iter().position(|e| *e == "C:\\machine-tools").unwrap();
        let user = entries.iter().position(|e| *e == "C:\\Users\\tester\\AppData\\Local\\fresh-cli\\bin").unwrap();
        assert!(machine > 0 && user > machine);
        assert!(!entries.iter().any(|e| e.contains('%')));
    }

    #[tokio::test]
    async fn keeps_the_last_answer_when_reg_exe_fails() {
        let reg = RegistryPath::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let windows = Some(Platform::Windows);
        reg.refresh(RefreshOptions { platform: windows, env: Some(Env::new()), run: Some(registry(None, Some("C:\\fresh"), calls)) }).await;
        reg.expire();
        let failures = Arc::new(AtomicUsize::new(0));
        let counted = failures.clone();
        let failing: RegistryExport = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            async { Err(std::io::Error::other("reg.exe timed out")) }.boxed()
        });
        reg.refresh(RefreshOptions { platform: windows, env: Some(Env::new()), run: Some(failing) }).await;
        assert_eq!(failures.load(Ordering::SeqCst), 2);
        assert!(reg.entries().contains(&"C:\\fresh".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_the_registry_at_most_once_per_burst() {
        let reg = RegistryPath::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let options = || RefreshOptions {
            platform: Some(Platform::Windows),
            env: Some(Env::new()),
            run: Some(registry(None, Some("C:\\fresh"), calls.clone())),
        };
        tokio::join!(reg.refresh(options()), reg.refresh(options()));
        reg.refresh(options()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        reg.expire();
        reg.refresh(options()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        // And the TTL lets a later scan read again.
        tokio::time::advance(REGISTRY_PATH_TTL + Duration::from_millis(1)).await;
        reg.refresh(options()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn leaves_other_platforms_alone() {
        let reg = RegistryPath::new();
        let calls = Arc::new(AtomicUsize::new(0));
        reg.refresh(RefreshOptions {
            platform: Some(Platform::MacOs),
            env: None,
            run: Some(registry(None, Some("C:\\fresh"), calls.clone())),
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
