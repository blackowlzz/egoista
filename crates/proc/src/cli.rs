//! Spawning vendor CLIs the same way on every platform.
//!
//! On Windows, `codex` is `codex.cmd` and `claude` is `claude.cmd`: batch
//! files. `CreateProcess` cannot execute a `.cmd` directly; it has to go
//! through `cmd.exe`, and a forwarding shim parses its `%*` a second time.
//! This is the single most common way a cross-platform agent wrapper breaks on
//! Windows, so every adapter shares this one implementation. Native
//! executables bypass the shell. Multiline text belongs on stdin: `cmd.exe`
//! cannot carry a line break in an argument.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::desktop_path::{DesktopPathOptions, apply_desktop_path, desktop_path};
use crate::kill::{ChildControl, ExitInfo, KillError, LEFT_RUNNING_LIMIT, OwnedChild, OwnedSpawnOptions, spawn_owned};
use crate::platform::{Env, Platform, env_get_ci, is_js_space, process_env, win32};

// ---------------------------------------------------------------------------
// Command overrides

static OVERRIDES: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Point a named provider command at a specific executable (`None` clears it).
/// Existing children are unaffected; detection and launches use it at once.
pub fn set_command_override(command: &str, executable: Option<&str>) {
    {
        let mut overrides = OVERRIDES.write().unwrap_or_else(|e| e.into_inner());
        match executable {
            Some(executable) => overrides.insert(command.to_string(), executable.to_string()),
            None => overrides.remove(command),
        };
    }
    invalidate_command_cache();
}

/// The executable a command is overridden with, if any.
pub fn command_override(command: &str) -> Option<String> {
    OVERRIDES.read().unwrap_or_else(|e| e.into_inner()).get(command).cloned()
}

// ---------------------------------------------------------------------------
// Errors and options

/// An argument `cmd.exe` cannot carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Windows batch commands cannot contain line breaks or NUL bytes")]
pub struct UnrepresentableArgument;

/// Why [`spawn_cli`] failed.
#[derive(Debug, thiserror::Error)]
pub enum SpawnCliError {
    /// An argument cannot pass through `cmd.exe`; send it on stdin.
    #[error(transparent)]
    Unrepresentable(#[from] UnrepresentableArgument),
    /// The process could not be started.
    #[error(transparent)]
    Spawn(#[from] io::Error),
}

/// Options for [`spawn_cli`].
#[derive(Clone, Debug, Default)]
pub struct CliOptions {
    /// Working directory; this process's when absent.
    pub cwd: Option<PathBuf>,
    /// Variables laid over the inherited environment (or the whole
    /// environment with `replace_env`).
    pub env: Env,
    /// Use exactly `env` (for untrusted commands) instead of inheriting.
    pub replace_env: bool,
    /// See [`OwnedSpawnOptions::keep_group_after_exit`].
    pub keep_group_after_exit: bool,
}

/// Spawn a CLI that may have been installed as an npm shim, with all three
/// stdio streams piped.
///
/// The inherited environment gets the desktop-safe PATH. On Windows the
/// command is resolved through PATH × PATHEXT (never the working directory);
/// `.exe`/`.com` start directly, anything else goes through
/// `cmd.exe /d /s /v:off /c` with every argument escaped for both cmd parses.
/// Must be called inside a Tokio runtime.
pub fn spawn_cli<S: AsRef<str>>(command: &str, args: &[S], options: &CliOptions) -> Result<OwnedChild, SpawnCliError> {
    spawn_cli_with(command, args, options, std::process::Stdio::piped)
}

fn spawn_cli_with<S: AsRef<str>>(
    command: &str,
    args: &[S],
    options: &CliOptions,
    stdio: fn() -> std::process::Stdio,
) -> Result<OwnedChild, SpawnCliError> {
    let command = command_override(command).unwrap_or_else(|| command.to_string());
    let args: Vec<String> = args.iter().map(|arg| arg.as_ref().to_string()).collect();
    let (lookup_env, child_env) = child_environment(options);
    let mut process = if Platform::current().is_windows() {
        let cwd = options.cwd.clone().map_or_else(current_dir, |cwd| cwd.to_string_lossy().into_owned());
        let plan = plan_windows_launch(&command, &args, &lookup_env, &cwd, CommandResolver::global())?;
        windows_command(plan)
    } else {
        let mut process = Command::new(&command);
        process.args(&args);
        process
    };
    if options.replace_env {
        process.env_clear();
    }
    process.envs(&child_env);
    if let Some(cwd) = &options.cwd {
        process.current_dir(cwd);
    }
    process.stdin(stdio()).stdout(stdio()).stderr(stdio());
    Ok(spawn_owned(process, OwnedSpawnOptions { keep_group_after_exit: options.keep_group_after_exit })?)
}

#[cfg(windows)]
fn windows_command(plan: LaunchPlan) -> Command {
    match plan {
        LaunchPlan::Direct { program, args } => {
            let mut process = Command::new(program);
            process.args(args);
            process
        }
        LaunchPlan::Shell { args, unresolved } => {
            let mut process = Command::new("cmd.exe");
            for arg in args {
                process.raw_arg(arg);
            }
            if unresolved {
                // cmd.exe searches cwd for a name it could not find on PATH either.
                process.env("NoDefaultCurrentDirectoryInExePath", "1");
            }
            process
        }
    }
}

#[cfg(not(windows))]
fn windows_command(_plan: LaunchPlan) -> Command {
    unreachable!("Windows launch plans run only on Windows")
}

fn current_dir() -> String {
    std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default()
}

/// (environment the command is looked up in, variables set on the child).
fn child_environment(options: &CliOptions) -> (Env, Env) {
    if options.replace_env {
        return (options.env.clone(), options.env.clone());
    }
    let mut merged = process_env();
    merged.extend(options.env.iter().map(|(key, value)| (key.clone(), value.clone())));
    let path = apply_desktop_path(&mut merged);
    let mut overlay = options.env.clone();
    if Platform::current().is_windows() {
        overlay.retain(|key, _| !key.eq_ignore_ascii_case("path"));
    }
    overlay.insert("PATH".to_string(), path);
    (merged, overlay)
}

/// How long a prompt an engine may pass as one command-line argument, in
/// UTF-16 code units, leaving room for its other arguments. Windows caps a
/// whole command line at 32,767 characters and quoting can double a prompt
/// full of quotes; Linux caps one argument at 128 KiB, which three-byte
/// characters reach at about 43,000; macOS shares about 1 MiB between all
/// arguments and the environment.
pub fn argument_prompt_limit(platform: Platform) -> usize {
    match platform {
        Platform::Windows => 15_000,
        Platform::MacOs => 250_000,
        _ => 40_000,
    }
}

// ---------------------------------------------------------------------------
// cmd.exe quoting

fn is_cmd_meta(c: char) -> bool {
    matches!(
        c,
        '(' | ')' | '[' | ']' | '%' | '!' | '^' | '"' | '`' | '<' | '>' | '&' | '|' | ';' | ',' | ' ' | '*' | '?'
            | '\t' | '\u{0b}' | '\u{0c}'
    )
}

fn escape_cmd_token(value: &str) -> Result<String, UnrepresentableArgument> {
    // cmd cannot carry literal line breaks safely. Multiline bodies belong on stdin.
    if value.contains(['\r', '\n', '\0']) {
        return Err(UnrepresentableArgument);
    }
    let mut out = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        if is_cmd_meta(c) {
            out.push('^');
        }
        out.push(c);
    }
    Ok(out)
}

/// Command text for `cmd.exe /d /s /v:off /c`, with no shell interpolation.
pub fn windows_cli_command<S: AsRef<str>>(
    executable: &str,
    args: &[S],
    batch: bool,
) -> Result<String, UnrepresentableArgument> {
    let mut parts = vec![escape_cmd_token(&win32::normalize(executable))?];
    for arg in args {
        parts.push(quote_cmd_argument(arg.as_ref(), batch)?);
    }
    Ok(parts.join(" "))
}

/// Quote one argument for Windows argv parsing and escape it for cmd.exe.
/// `batch`: a forwarding `.cmd` shim parses `%*` a second time, so the
/// argument is escaped for both parses. Safe arguments pass unchanged.
pub fn quote_cmd_argument(value: &str, batch: bool) -> Result<String, UnrepresentableArgument> {
    let needs_quoting = value.is_empty()
        || value.chars().any(|c| is_js_space(c) || "()[]%!^\"`<>&|;,*?\0".contains(c));
    if !needs_quoting {
        return Ok(value.to_string());
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for c in value.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        let count = if c == '"' { backslashes * 2 + 1 } else { backslashes };
        quoted.extend(std::iter::repeat_n('\\', count));
        quoted.push(c);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    let escaped = escape_cmd_token(&quoted)?;
    if batch { escape_cmd_token(&escaped) } else { Ok(escaped) }
}

// ---------------------------------------------------------------------------
// Windows PATH × PATHEXT lookup with a cache

// The same few CLIs start dozens of times a session, and one PATH × PATHEXT
// walk is hundreds of stats. A found command costs one stat to reuse. A
// missing one is looked up again after a few seconds, so a fresh install shows.
const FOUND_COMMAND_TTL: Duration = Duration::from_secs(5 * 60);
const MISSING_COMMAND_TTL: Duration = Duration::from_secs(5);
const COMMAND_CACHE_LIMIT: usize = 256;
// Detection asks for a dozen commands at once; they share one listing per folder.
const FOLDER_LISTING_TTL: Duration = Duration::from_secs(2);

type Listing = Shared<BoxFuture<'static, Option<Arc<HashSet<String>>>>>;

/// File-system access for the lookup; replaced in tests.
pub(crate) trait FileProbe: Send + Sync + 'static {
    fn is_file(&self, path: &str) -> bool;
    fn is_file_async(&self, path: String) -> BoxFuture<'static, bool>;
    /// Lower-cased entry names of `folder`, `None` when it cannot be read.
    fn list_folder(&self, folder: String) -> BoxFuture<'static, Option<HashSet<String>>>;
}

struct RealProbe;

impl FileProbe for RealProbe {
    fn is_file(&self, path: &str) -> bool {
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
    }
    fn is_file_async(&self, path: String) -> BoxFuture<'static, bool> {
        async move { tokio::fs::metadata(path).await.is_ok_and(|meta| meta.is_file()) }.boxed()
    }
    fn list_folder(&self, folder: String) -> BoxFuture<'static, Option<HashSet<String>>> {
        async move {
            let mut entries = tokio::fs::read_dir(folder).await.ok()?;
            let mut names = HashSet::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                names.insert(entry.file_name().to_string_lossy().to_lowercase());
            }
            Some(names)
        }
        .boxed()
    }
}

struct CacheEntry {
    path: Option<String>,
    expires: Instant,
    order: u64,
}

#[derive(Default)]
struct LookupCache {
    entries: HashMap<String, CacheEntry>,
    next_order: u64,
}

/// The Windows command lookup and its caches.
pub(crate) struct CommandResolver {
    probe: Arc<dyn FileProbe>,
    cache: Mutex<LookupCache>,
    listings: Mutex<HashMap<String, (Instant, Listing)>>,
}

struct WindowsLookup {
    key: String,
    candidates: Vec<String>,
}

impl CommandResolver {
    pub(crate) fn new(probe: Arc<dyn FileProbe>) -> Self {
        Self { probe, cache: Mutex::default(), listings: Mutex::default() }
    }

    pub(crate) fn global() -> &'static CommandResolver {
        static GLOBAL: LazyLock<CommandResolver> = LazyLock::new(|| CommandResolver::new(Arc::new(RealProbe)));
        &GLOBAL
    }

    pub(crate) fn invalidate(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).entries.clear();
        self.listings.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn lookup(command: &str, env: &Env, cwd: &str) -> WindowsLookup {
        let search_path = env_get_ci(env, "PATH").unwrap_or("");
        let path_ext = env_get_ci(env, "PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD");
        let relative = command.contains(['\\', '/']);
        let extensions: Vec<&str> =
            if win32::extname(command).is_empty() { path_ext.split(';').collect() } else { vec![""] };
        // A bare command is searched on PATH only, never in cwd: cwd is usually the
        // user's workspace, and a checked-in `git.cmd` must not shadow the real tool.
        let directories: Vec<&str> = if relative {
            vec![cwd]
        } else {
            search_path
                .split(';')
                .map(|dir| dir.strip_prefix('"').unwrap_or(dir))
                .map(|dir| dir.strip_suffix('"').unwrap_or(dir))
                .filter(|dir| !dir.is_empty())
                .collect()
        };
        let mut candidates = Vec::with_capacity(directories.len() * extensions.len());
        for directory in directories {
            for extension in &extensions {
                candidates.push(win32::resolve(&[cwd, directory, &format!("{command}{extension}")]));
            }
        }
        // cwd only matters to a command that names a directory.
        let key = [command, search_path, path_ext, if relative { cwd } else { "" }].join("\0");
        WindowsLookup { key, candidates }
    }

    fn cached(&self, key: &str) -> Option<Option<String>> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.entries.get(key).filter(|entry| entry.expires > Instant::now()).map(|entry| entry.path.clone())
    }

    fn remember(&self, key: String, found: Option<String>) -> Option<String> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ttl = if found.is_some() { FOUND_COMMAND_TTL } else { MISSING_COMMAND_TTL };
        cache.next_order += 1;
        let order = cache.next_order;
        cache.entries.insert(key, CacheEntry { path: found.clone(), expires: Instant::now() + ttl, order });
        if cache.entries.len() > COMMAND_CACHE_LIMIT
            && let Some(oldest) = cache.entries.iter().min_by_key(|(_, entry)| entry.order).map(|(key, _)| key.clone()) {
                cache.entries.remove(&oldest);
            }
        found
    }

    /// Windows PATH/PATHEXT order, without launching any candidate.
    pub(crate) fn resolve_sync(&self, command: &str, env: &Env, cwd: &str) -> Option<String> {
        let lookup = Self::lookup(command, env, cwd);
        if let Some(cached) = self.cached(&lookup.key) {
            match cached {
                None => return None,
                Some(path) if self.probe.is_file(&path) => return Some(path),
                Some(_) => {}
            }
        }
        let found = lookup.candidates.into_iter().find(|candidate| self.probe.is_file(candidate));
        self.remember(lookup.key, found)
    }

    /// The same lookup without blocking: one listing per PATH folder replaces
    /// hundreds of stats, and a burst of lookups shares them.
    pub(crate) async fn resolve_async(&self, command: &str, env: &Env, cwd: &str) -> Option<String> {
        let lookup = Self::lookup(command, env, cwd);
        if let Some(cached) = self.cached(&lookup.key) {
            match cached {
                None => return None,
                Some(path) if self.probe.is_file_async(path.clone()).await => return Some(path),
                Some(_) => {}
            }
        }
        let folder = |candidate: &str| win32::dirname(candidate).to_lowercase();
        let mut folders: Vec<String> = Vec::new();
        for candidate in &lookup.candidates {
            let name = folder(candidate);
            if !folders.contains(&name) {
                folders.push(name);
            }
        }
        let listings: HashMap<String, Option<Arc<HashSet<String>>>> = futures_util::future::join_all(
            folders.into_iter().map(|name| {
                let listing = self.folder_names(&name);
                async move { (name, listing.await) }
            }),
        )
        .await
        .into_iter()
        .collect();
        for candidate in &lookup.candidates {
            let listed = listings
                .get(&folder(candidate))
                .and_then(Option::as_ref)
                .is_some_and(|names| names.contains(&win32::basename(candidate).to_lowercase()));
            if listed && self.probe.is_file_async(candidate.clone()).await {
                return self.remember(lookup.key, Some(candidate.clone()));
            }
        }
        self.remember(lookup.key, None)
    }

    fn folder_names(&self, folder: &str) -> Listing {
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, names)) = listings.get(folder)
            && at.elapsed() < FOLDER_LISTING_TTL {
                return names.clone();
            }
        if listings.len() > COMMAND_CACHE_LIMIT {
            listings.clear();
        }
        let names = self.probe.list_folder(folder.to_string()).map(|names| names.map(Arc::new)).boxed().shared();
        listings.insert(folder.to_string(), (Instant::now(), names.clone()));
        names
    }
}

/// Forget every command lookup, for example after an install or update finished.
pub fn invalidate_command_cache() {
    CommandResolver::global().invalidate();
}

/// How to start a command on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchPlan {
    /// A native executable, started directly.
    Direct { program: String, args: Vec<String> },
    /// `cmd.exe` with these raw (verbatim) arguments.
    Shell { args: Vec<String>, unresolved: bool },
}

fn is_native(path: &str) -> bool {
    let extension = win32::extname(path);
    extension.eq_ignore_ascii_case(".exe") || extension.eq_ignore_ascii_case(".com")
}

pub(crate) fn plan_windows_launch(
    command: &str,
    args: &[String],
    env: &Env,
    cwd: &str,
    resolver: &CommandResolver,
) -> Result<LaunchPlan, UnrepresentableArgument> {
    if is_native(command) {
        return Ok(LaunchPlan::Direct { program: command.to_string(), args: args.to_vec() });
    }
    let resolved = resolver.resolve_sync(command, env, cwd);
    let executable = resolved.clone().unwrap_or_else(|| command.to_string());
    if is_native(&executable) {
        return Ok(LaunchPlan::Direct { program: executable, args: args.to_vec() });
    }
    let extension = win32::extname(&executable);
    let batch = extension.eq_ignore_ascii_case(".cmd") || extension.eq_ignore_ascii_case(".bat");
    let shell_command = windows_cli_command(&executable, args, batch)?;
    Ok(LaunchPlan::Shell {
        args: vec!["/d".into(), "/s".into(), "/v:off".into(), "/c".into(), format!("\"{shell_command}\"")],
        unresolved: resolved.is_none(),
    })
}

// ---------------------------------------------------------------------------
// Detection

fn lookup_env(environment: Option<&Env>) -> Env {
    let mut env = environment.cloned().unwrap_or_else(process_env);
    apply_desktop_path(&mut env);
    env
}

/// Where a command would be found on the desktop-safe PATH, without running it.
///
/// On Windows this is the same PATH × PATHEXT lookup [`spawn_cli`] launches
/// from, sharing its cache, so detection and launching agree and the working
/// directory is never searched.
pub async fn locate_command(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    let command = command_override(command).unwrap_or_else(|| command.to_string());
    if !Platform::current().is_windows() {
        return resolve_executable(&command, environment);
    }
    let env = lookup_env(environment);
    CommandResolver::global().resolve_async(&command, &env, &current_dir()).await.map(PathBuf::from)
}

/// [`locate_command`] for a caller that must name the file it spawns right
/// now. Same PATH, order and cache; a repeated lookup costs one stat.
pub fn locate_command_sync(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    let command = command_override(command).unwrap_or_else(|| command.to_string());
    if !Platform::current().is_windows() {
        return resolve_executable(&command, environment);
    }
    let env = lookup_env(environment);
    CommandResolver::global().resolve_sync(&command, &env, &current_dir()).map(PathBuf::from)
}

/// Whether a command exists on PATH. Asked with a lookup rather than by
/// running it: agent CLIs open browsers and start sessions on first launch.
pub async fn is_installed(command: &str, environment: Option<&Env>) -> bool {
    locate_command(command, environment).await.is_some()
}

/// Unix: the first executable file named `command` on the desktop PATH.
fn resolve_executable(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    if command.contains(std::path::MAIN_SEPARATOR) {
        return is_executable_file(Path::new(command)).then(|| PathBuf::from(command));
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
    search
        .split(Platform::current().path_delimiter())
        .map(|dir| Path::new(if dir.is_empty() { "." } else { dir }).join(command))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: c_path is a valid NUL-terminated string.
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
            return false;
        }
    }
    // X_OK also holds for a directory, such as one named after the CLI.
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

static NPM_NATIVE_SHIM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\A@ECHO off\nGOTO start\n:find_dp0\nSET dp0=%~dp0\nEXIT /b\n:start\nSETLOCAL\nCALL :find_dp0\n"%dp0%\\([^"%\n]+\.exe)"[ \t]+%\*\z"#,
    )
    .expect("valid regex")
});

/// The executable an npm `.cmd` shim does nothing but start, if the shim is
/// exactly npm's forwarding shim for a native binary.
pub(crate) fn parse_native_shim(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    NPM_NATIVE_SHIM.captures(text.trim()).map(|captures| captures[1].to_string())
}

/// Windows: the native executable an npm shim forwards to.
///
/// npm installs a CLI that ships a Windows binary as a `.cmd` whose only work
/// is to start `node_modules\...\<name>.exe`. Launched through it, the real
/// program is cmd.exe's child and can outlive a cleanup that reached only
/// cmd.exe. Any other shim (a node script among them) gives `None`.
pub async fn native_shim_target(command: &str, environment: Option<&Env>) -> Option<PathBuf> {
    if !Platform::current().is_windows() || command_override(command).is_some() {
        return None;
    }
    let shim = locate_command(command, environment).await?;
    let shim = shim.to_string_lossy().into_owned();
    if !win32::extname(&shim).eq_ignore_ascii_case(".cmd") {
        return None;
    }
    let text = tokio::fs::read_to_string(&shim).await.ok()?;
    let target = parse_native_shim(&text)?;
    let executable = win32::join(&[&win32::dirname(&shim), &target]);
    tokio::fs::metadata(&executable).await.ok().filter(|meta| meta.is_file())?;
    Some(PathBuf::from(executable))
}

static LINKED_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Av?([0-9]+\.[0-9]+(?:\.[0-9]+)?(?:[-+][0-9A-Za-z.-]+)?)\z").expect("valid regex")
});
static VERSION_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+\.[0-9]").expect("valid regex"));

/// A CLI's own version string, or `None` if it will not say.
///
/// Every vendor formats this differently and some print startup noise first,
/// so this takes the first line with a version-looking number. On Unix an
/// executable that links to a file named like a version answers without
/// being launched.
pub async fn command_version(command: &str, limit: Duration) -> Option<String> {
    if !Platform::current().is_windows() && command_override(command).is_none()
        && let Some(executable) = resolve_executable(command, None) {
            // The command can disappear between lookup and realpath; the process
            // fallback then reports the race as an unavailable version.
            if let Ok(target) = std::fs::canonicalize(&executable) {
                let name = target.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                if let Some(captures) = LINKED_VERSION.captures(&name) {
                    return Some(captures[1].to_string());
                }
            }
        }
    let mut child = spawn_cli(command, &["--version"], &CliOptions::default()).ok()?;
    // EOF on stdin: a probe that reads until EOF would otherwise wait for the limit.
    drop(child.stdin.take());
    let captured = capture_leaving(child, limit, 64 * 1024, Some(&command_label(command))).await.ok()?;
    captured
        .stdout
        .split('\n')
        .find(|line| VERSION_LIKE.is_match(line))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Capturing short commands

/// Output of a finished short command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturedCli {
    /// Exit code, if it exited normally.
    pub code: Option<i32>,
    /// Terminating signal (Unix), if any.
    pub signal: Option<i32>,
    /// Everything written to stdout (lossy UTF-8).
    pub stdout: String,
    /// Everything written to stderr (lossy UTF-8).
    pub stderr: String,
}

/// Why capturing a command failed. Messages never include its output.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// The command did not finish within the limit.
    #[error("{label} did not answer within {}.", time_limit(*limit))]
    TimedOut {
        /// The command's name, or `The CLI`.
        label: String,
        /// The limit it missed.
        limit: Duration,
    },
    /// stdout and stderr together exceeded the byte limit.
    #[error("CLI output exceeded the size limit. Reduce command output and retry.")]
    OutputLimit,
    /// The command could not be started.
    #[error("CLI could not start. Check the executable and permissions.")]
    Start(#[source] SpawnCliError),
    /// Its tree could not be stopped afterwards.
    #[error(transparent)]
    Kill(#[from] KillError),
}

/// Options for [`run_cli`].
#[derive(Clone, Debug, Default)]
pub struct RunCliOptions {
    /// Laid over the inherited environment, as with [`spawn_cli`].
    pub env: Env,
    /// Working directory.
    pub cwd: Option<PathBuf>,
}

/// Run a short, non-interactive command and capture its output (at most
/// 1 MiB). stdin is closed at once. At the limit the caller stops waiting but
/// the command may finish by itself (see [`ChildControl::leave_running`]).
pub async fn run_cli<S: AsRef<str>>(
    command: &str,
    args: &[S],
    limit: Duration,
    options: RunCliOptions,
) -> Result<CapturedCli, CaptureError> {
    let cli = CliOptions { cwd: options.cwd, env: options.env, ..Default::default() };
    let mut child = spawn_cli(command, args, &cli).map_err(CaptureError::Start)?;
    drop(child.stdin.take());
    capture_leaving(child, limit, 1024 * 1024, Some(&command_label(command))).await
}

/// Capture `child`'s stdout and stderr, bounded to `max_bytes` combined
/// before anything is retained, then stop its tree before returning (also on
/// timeout and overflow). stdin is left to the caller, which may still be
/// writing a request body. `label` names the command in the timeout message.
pub async fn capture_cli(
    child: &mut OwnedChild,
    limit: Duration,
    max_bytes: usize,
    label: Option<&str>,
) -> Result<CapturedCli, CaptureError> {
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let outcome = collect(child.control(), stdout, stderr, limit, max_bytes).await;
    child.kill_tree().await?;
    outcome.into_result(label, limit)
}

async fn capture_leaving(
    mut child: OwnedChild,
    limit: Duration,
    max_bytes: usize,
    label: Option<&str>,
) -> Result<CapturedCli, CaptureError> {
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let outcome = collect(child.control(), stdout, stderr, limit, max_bytes).await;
    if matches!(outcome, Collected::TimedOut) {
        // Slow, not stuck: on a loaded PC these short checks answer late.
        child.leave_running(LEFT_RUNNING_LIMIT);
    } else {
        child.kill_tree().await?;
    }
    outcome.into_result(label, limit)
}

enum Collected {
    Done(CapturedCli),
    TimedOut,
    Overflow,
}

impl Collected {
    fn into_result(self, label: Option<&str>, limit: Duration) -> Result<CapturedCli, CaptureError> {
        match self {
            Self::Done(captured) => Ok(captured),
            Self::Overflow => Err(CaptureError::OutputLimit),
            Self::TimedOut => Err(CaptureError::TimedOut { label: label.unwrap_or("The CLI").to_string(), limit }),
        }
    }
}

enum PipeEvent {
    Data(Vec<u8>, bool),
    End,
}

/// Drain a pipe to EOF. Once the collector stops listening the bytes are
/// discarded, so a command left running never blocks on a full pipe.
fn drain<R: tokio::io::AsyncRead + Unpin + Send + 'static>(mut pipe: R, is_stdout: bool, events: mpsc::Sender<PipeEvent>) {
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 16 * 1024];
        let mut listening = true;
        loop {
            match pipe.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) if listening => {
                    listening = events.send(PipeEvent::Data(buffer[..read].to_vec(), is_stdout)).await.is_ok();
                }
                Ok(_) => {}
            }
        }
        let _ = events.send(PipeEvent::End).await;
    });
}

async fn collect(
    control: &ChildControl,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    limit: Duration,
    max_bytes: usize,
) -> Collected {
    let (events, mut received) = mpsc::channel(16);
    let mut open = 0;
    if let Some(stdout) = stdout {
        drain(stdout, true, events.clone());
        open += 1;
    }
    if let Some(stderr) = stderr {
        drain(stderr, false, events.clone());
        open += 1;
    }
    drop(events);
    let (mut out, mut err, mut bytes) = (Vec::new(), Vec::new(), 0usize);
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let exit = control.wait();
    tokio::pin!(exit);
    let mut exit_info: Option<ExitInfo> = None;
    loop {
        // Exit can precede the final bytes in inherited pipes: wait for both.
        if let (0, Some(info)) = (open, exit_info) {
            return Collected::Done(CapturedCli {
                code: info.code,
                signal: info.signal,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            });
        }
        tokio::select! {
            _ = &mut deadline => return Collected::TimedOut,
            info = &mut exit, if exit_info.is_none() => exit_info = Some(info),
            event = received.recv(), if open > 0 => match event {
                Some(PipeEvent::Data(chunk, is_stdout)) => {
                    if chunk.len() > max_bytes - bytes {
                        return Collected::Overflow;
                    }
                    bytes += chunk.len();
                    if is_stdout { out.extend_from_slice(&chunk) } else { err.extend_from_slice(&chunk) }
                }
                Some(PipeEvent::End) => open -= 1,
                None => open = 0,
            },
        }
    }
}

/// `cursor-agent` for `C:\...\cursor-agent.cmd`: the name a user would type.
pub(crate) fn command_label(command: &str) -> String {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = base.to_ascii_lowercase();
    for extension in [".cmd", ".bat", ".exe", ".com"] {
        if lower.ends_with(extension) {
            return base[..base.len() - extension.len()].to_string();
        }
    }
    base.to_string()
}

fn time_limit(limit: Duration) -> String {
    let ms = limit.as_millis();
    if ms < 1000 {
        return format!("{ms} ms");
    }
    let seconds = (ms as f64 / 1000.0).round() as u64;
    format!("{seconds} {}", if seconds == 1 { "second" } else { "seconds" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PRESERVED: [&str; 13] = [
        "",
        "plain",
        "--version",
        "repos/owner/repo/pulls/1/files?per_page=100&page=1",
        "a&b|c<d>e^f%PATH%!NAME!(g)",
        "two words",
        "a\tb",
        "\"quoted\"",
        "a\\\"b",
        "path with spaces\\",
        "path with spaces\\\\",
        "\"; echo unintended & rem \"",
        "日本語 with spaces",
    ];

    fn unescape_cmd(value: &str) -> String {
        let mut out = String::new();
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if c == '^' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Windows argv parsing of one quoted argument (quotes toggle, backslash rules).
    fn parse_windows_argument(value: &str) -> String {
        let mut result = String::new();
        let mut backslashes = 0;
        for c in value.chars() {
            if c == '\\' {
                backslashes += 1;
                continue;
            }
            if c == '"' {
                result.extend(std::iter::repeat_n('\\', backslashes / 2));
                if backslashes % 2 == 1 {
                    result.push('"');
                }
            } else {
                result.extend(std::iter::repeat_n('\\', backslashes));
                result.push(c);
            }
            backslashes = 0;
        }
        result.extend(std::iter::repeat_n('\\', backslashes));
        result
    }

    #[test]
    fn leaves_safe_arguments_unchanged() {
        for value in ["plain", "--version", "owner/repository", "C:\\safe\\path\\", "name=value"] {
            assert_eq!(quote_cmd_argument(value, false).unwrap(), value);
            assert_eq!(quote_cmd_argument(value, true).unwrap(), value);
        }
    }

    #[test]
    fn escapes_every_cmd_metacharacter_not_just_spaces() {
        for c in ['&', '|', '<', '>', '^', '%', '!', '"', '(', ')', ' ', '\t'] {
            let escaped = if c == '"' { "\\^\"".to_string() } else { format!("^{c}") };
            assert_eq!(quote_cmd_argument(&format!("a{c}b"), false).unwrap(), format!("^\"a{escaped}b^\""));
        }
    }

    #[test]
    fn round_trips_windows_argv_through_one_or_two_cmd_parses() {
        for batch in [false, true] {
            for value in PRESERVED {
                let mut command = quote_cmd_argument(value, batch).unwrap();
                if batch {
                    command = unescape_cmd(&command);
                }
                assert_eq!(parse_windows_argument(&unescape_cmd(&command)), value, "batch={batch}");
            }
        }
    }

    #[test]
    fn escapes_both_parses_of_forwarding_batch_shims() {
        assert_eq!(quote_cmd_argument("a&b", true).unwrap(), "^^^\"a^^^&b^^^\"");
        assert_eq!(quote_cmd_argument("", true).unwrap(), "^^^\"^^^\"");
    }

    #[test]
    fn rejects_unrepresentable_batch_input() {
        for value in ["a\nb", "a\rb", "a\0b"] {
            for batch in [false, true] {
                let error = quote_cmd_argument(value, batch).unwrap_err();
                assert!(error.to_string().contains("line breaks or NUL"));
            }
        }
    }

    #[test]
    fn leaves_room_under_each_system_command_line_limit() {
        assert!(argument_prompt_limit(Platform::Windows) * 2 < 32_767);
        assert!(argument_prompt_limit(Platform::Linux) * 3 < 128 * 1024);
        assert!(argument_prompt_limit(Platform::MacOs) > argument_prompt_limit(Platform::Linux));
    }

    #[test]
    fn labels_commands_and_limits_the_way_a_user_reads_them() {
        assert_eq!(command_label("C:\\x\\cursor-agent.CMD"), "cursor-agent");
        assert_eq!(command_label("/usr/bin/fake-agent"), "fake-agent");
        assert_eq!(time_limit(Duration::from_millis(500)), "500 ms");
        assert_eq!(time_limit(Duration::from_millis(1000)), "1 second");
        assert_eq!(time_limit(Duration::from_millis(2600)), "3 seconds");
    }

    // npm 10/11 cmd-shim output for a package whose bin is a Windows executable.
    const NATIVE_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\opencode-ai\\bin\\opencode.exe\"   %*\r\n";
    const NODE_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";

    #[test]
    fn finds_only_the_executable_a_native_npm_shim_forwards_to() {
        assert_eq!(parse_native_shim(NATIVE_SHIM).as_deref(), Some("node_modules\\opencode-ai\\bin\\opencode.exe"));
        assert_eq!(parse_native_shim(NODE_SHIM), None);
        let edited = NATIVE_SHIM.replace("SETLOCAL", "SETLOCAL\r\nSET OPENCODE_FLAG=1");
        assert_eq!(parse_native_shim(&edited), None);
    }

    /// Exactly these files exist; counts every probe.
    #[derive(Default)]
    struct FakeFs {
        files: Mutex<Vec<String>>,
        sync_stats: AtomicUsize,
        async_stats: AtomicUsize,
        listed: Mutex<Vec<String>>,
    }

    impl FakeFs {
        fn set(&self, files: &[&str]) {
            *self.files.lock().unwrap() = files.iter().map(|f| f.to_string()).collect();
        }
        fn has(&self, path: &str) -> bool {
            self.files.lock().unwrap().iter().any(|f| f == path)
        }
    }

    struct Probe(Arc<FakeFs>);

    impl FileProbe for Probe {
        fn is_file(&self, path: &str) -> bool {
            self.0.sync_stats.fetch_add(1, Ordering::SeqCst);
            self.0.has(path)
        }
        fn is_file_async(&self, path: String) -> BoxFuture<'static, bool> {
            self.0.async_stats.fetch_add(1, Ordering::SeqCst);
            let found = self.0.has(&path);
            async move { found }.boxed()
        }
        fn list_folder(&self, folder: String) -> BoxFuture<'static, Option<HashSet<String>>> {
            self.0.listed.lock().unwrap().push(folder.clone());
            let names = self
                .0
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|file| win32::dirname(file).eq_ignore_ascii_case(&folder))
                .map(|file| win32::basename(file).to_lowercase())
                .collect();
            async move { Some(names) }.boxed()
        }
    }

    fn resolver(files: &[&str]) -> (Arc<FakeFs>, CommandResolver) {
        let fs = Arc::new(FakeFs::default());
        fs.set(files);
        (fs.clone(), CommandResolver::new(Arc::new(Probe(fs))))
    }

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    const CWD: &str = "C:\\work";

    fn options_env() -> Env {
        env(&[("Path", "C:\\tools"), ("PATHEXT", ".EXE;.CMD")])
    }

    fn search_env() -> Env {
        env(&[("Path", "C:\\a;C:\\b;C:\\tools"), ("PATHEXT", ".EXE;.CMD")])
    }

    fn shell(command_line: &str, unresolved: bool) -> LaunchPlan {
        LaunchPlan::Shell {
            args: vec!["/d".into(), "/s".into(), "/v:off".into(), "/c".into(), format!("\"{command_line}\"")],
            unresolved,
        }
    }

    #[test]
    fn starts_extensionless_native_clis_directly() {
        let (_, r) = resolver(&["C:\\tools\\gh.EXE"]);
        let args = strings(&["api", "repos/owner/repo/pulls/7/files?per_page=100&page=1"]);
        let plan = plan_windows_launch("gh", &args, &options_env(), CWD, &r).unwrap();
        assert_eq!(plan, LaunchPlan::Direct { program: "C:\\tools\\gh.EXE".into(), args });
    }

    #[test]
    fn never_resolves_a_bare_command_from_the_working_directory() {
        let (_, r) = resolver(&["C:\\work\\git.CMD", "C:\\tools\\git.EXE"]);
        let e = env(&[("Path", ";\"\";C:\\tools"), ("PATHEXT", ".EXE;.CMD")]);
        let plan = plan_windows_launch("git", &strings(&["status"]), &e, CWD, &r).unwrap();
        assert_eq!(plan, LaunchPlan::Direct { program: "C:\\tools\\git.EXE".into(), args: strings(&["status"]) });
    }

    #[test]
    fn resolves_a_command_with_a_separator_against_the_working_directory() {
        let (_, r) = resolver(&["C:\\work\\bin\\agent.EXE"]);
        let plan = plan_windows_launch("bin\\agent", &[], &options_env(), CWD, &r).unwrap();
        assert_eq!(plan, LaunchPlan::Direct { program: "C:\\work\\bin\\agent.EXE".into(), args: vec![] });
    }

    #[test]
    fn keeps_cmd_from_searching_the_working_directory_for_an_unresolved_command() {
        let (_, r) = resolver(&[]);
        let plan = plan_windows_launch("missing-tool", &[], &options_env(), CWD, &r).unwrap();
        assert_eq!(plan, shell("missing-tool", true));
    }

    #[test]
    fn escapes_a_forwarding_shim_command_and_both_argument_parses() {
        let (_, r) = resolver(&["C:\\tools\\agent.CMD"]);
        let args = strings(&["safe", "a&b", "%PATH%", "!NAME!", "\"quotes\""]);
        let plan = plan_windows_launch("agent", &args, &options_env(), CWD, &r).unwrap();
        let quoted: Vec<String> = args.iter().map(|a| quote_cmd_argument(a, true).unwrap()).collect();
        assert_eq!(plan, shell(&format!("C:\\tools\\agent.CMD {}", quoted.join(" ")), false));
    }

    #[test]
    fn escapes_command_paths_containing_spaces_and_cmd_operators() {
        let (_, r) = resolver(&[]);
        let plan = plan_windows_launch("C:\\tool & kit\\agent.cmd", &strings(&["safe"]), &options_env(), CWD, &r).unwrap();
        assert_eq!(plan, shell("C:\\tool^ ^&^ kit\\agent.cmd safe", true));
    }

    #[test]
    fn rejects_line_breaks_before_starting_a_shell() {
        let (_, r) = resolver(&[]);
        let error = plan_windows_launch("agent.cmd", &strings(&["first\nsecond"]), &options_env(), CWD, &r).unwrap_err();
        assert!(error.to_string().contains("line breaks"));
    }

    #[test]
    fn routes_an_overridden_batch_file_through_the_escaped_cmd_launcher() {
        let (_, r) = resolver(&[]);
        let plan = plan_windows_launch(
            "C:\\Program Files\\Tools & Co\\provider.cmd",
            &strings(&["argument & more"]),
            &Env::new(),
            CWD,
            &r,
        )
        .unwrap();
        let LaunchPlan::Shell { args, .. } = plan else { panic!("expected cmd.exe") };
        assert_eq!(&args[..4], ["/d", "/s", "/v:off", "/c"]);
        assert!(args[4].contains("Program^ Files"));
        assert!(args[4].contains("Tools^ ^&^ Co"));
        assert!(args[4].contains("argument^^^ ^^^&^^^ more"));
    }

    #[test]
    fn keeps_path_order_before_pathext_order() {
        let (_, r) = resolver(&["C:\\a\\gh.CMD", "C:\\b\\gh.EXE"]);
        assert_eq!(plan_windows_launch("gh", &[], &search_env(), CWD, &r).unwrap(), shell("C:\\a\\gh.CMD", false));
    }

    #[test]
    fn reuses_a_found_command_after_one_stat() {
        let (fs, r) = resolver(&["C:\\tools\\gh.EXE"]);
        r.resolve_sync("gh", &search_env(), CWD);
        // C:\a and C:\b each miss .EXE and .CMD before C:\tools has gh.EXE.
        assert_eq!(fs.sync_stats.swap(0, Ordering::SeqCst), 5);
        assert_eq!(r.resolve_sync("gh", &search_env(), CWD).as_deref(), Some("C:\\tools\\gh.EXE"));
        assert_eq!(fs.sync_stats.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn searches_again_when_the_found_file_is_gone() {
        let (fs, r) = resolver(&["C:\\tools\\gh.EXE"]);
        r.resolve_sync("gh", &search_env(), CWD);
        fs.set(&["C:\\b\\gh.EXE"]);
        assert_eq!(r.resolve_sync("gh", &search_env(), CWD).as_deref(), Some("C:\\b\\gh.EXE"));
    }

    #[tokio::test(start_paused = true)]
    async fn looks_for_a_missing_command_again_after_a_few_seconds() {
        let (fs, r) = resolver(&[]);
        assert_eq!(r.resolve_sync("fresh-cli", &search_env(), CWD), None);
        fs.set(&["C:\\tools\\fresh-cli.EXE"]);
        fs.sync_stats.store(0, Ordering::SeqCst);
        assert_eq!(r.resolve_sync("fresh-cli", &search_env(), CWD), None);
        assert_eq!(fs.sync_stats.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(5_001)).await;
        assert_eq!(r.resolve_sync("fresh-cli", &search_env(), CWD).as_deref(), Some("C:\\tools\\fresh-cli.EXE"));
    }

    #[test]
    fn forgets_every_lookup_when_asked() {
        let (fs, r) = resolver(&[]);
        r.resolve_sync("fresh-cli", &search_env(), CWD);
        fs.set(&["C:\\tools\\fresh-cli.EXE"]);
        r.invalidate();
        assert_eq!(r.resolve_sync("fresh-cli", &search_env(), CWD).as_deref(), Some("C:\\tools\\fresh-cli.EXE"));
    }

    #[tokio::test]
    async fn answers_detection_from_folder_listings_instead_of_a_stat_per_candidate() {
        let (fs, r) = resolver(&["C:\\tools\\agent.CMD", "C:\\tools\\native.EXE"]);
        let e = search_env();
        assert!(r.resolve_async("agent", &e, CWD).await.is_some());
        assert!(r.resolve_async("native", &e, CWD).await.is_some());
        assert!(r.resolve_async("missing", &e, CWD).await.is_none());
        assert_eq!(fs.sync_stats.load(Ordering::SeqCst), 0);
        // One listing per folder serves every lookup in the burst.
        let listed = fs.listed.lock().unwrap().clone();
        let unique: HashSet<&String> = listed.iter().collect();
        assert_eq!(unique.len(), listed.len());
        assert_eq!(fs.async_stats.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn locates_in_the_same_order_as_a_launch_and_a_named_extension_only() {
        let (_, r) = resolver(&["C:\\a\\gh.CMD", "C:\\b\\gh.exe"]);
        assert_eq!(r.resolve_async("gh", &search_env(), CWD).await.as_deref(), Some("C:\\a\\gh.CMD"));
        let (_, r) = resolver(&["C:\\a\\gh.CMD", "C:\\b\\gh.exe"]);
        assert_eq!(r.resolve_sync("gh", &search_env(), CWD).as_deref(), Some("C:\\a\\gh.CMD"));
        assert_eq!(r.resolve_sync("gh.exe", &search_env(), CWD).as_deref(), Some("C:\\b\\gh.exe"));
        assert_eq!(r.resolve_sync("missing", &search_env(), CWD), None);
    }

    #[tokio::test]
    async fn launches_what_detection_found_without_searching_again() {
        let (fs, r) = resolver(&["C:\\tools\\native.EXE"]);
        let mut e = search_env();
        crate::desktop_path::apply_desktop_path_for(&mut e, Platform::Windows);
        assert!(r.resolve_async("native", &e, CWD).await.is_some());
        let plan = plan_windows_launch("native", &[], &e, CWD, &r).unwrap();
        assert_eq!(fs.sync_stats.load(Ordering::SeqCst), 1);
        assert_eq!(plan, LaunchPlan::Direct { program: "C:\\tools\\native.EXE".into(), args: vec![] });
    }

    #[tokio::test]
    async fn stops_reporting_a_located_command_once_its_file_is_gone() {
        let (fs, r) = resolver(&["C:\\tools\\agent.CMD"]);
        assert!(r.resolve_async("agent", &search_env(), CWD).await.is_some());
        fs.listed.lock().unwrap().clear();
        assert!(r.resolve_async("agent", &search_env(), CWD).await.is_some());
        assert!(fs.listed.lock().unwrap().is_empty());
        fs.set(&[]);
        assert!(r.resolve_async("agent", &search_env(), CWD).await.is_none());
    }

    #[test]
    fn keys_a_lookup_by_the_path_it_searched() {
        let (_, r) = resolver(&["C:\\tools\\gh.EXE", "C:\\other\\gh.EXE"]);
        r.resolve_sync("gh", &search_env(), CWD);
        let other = env(&[("Path", "C:\\other"), ("PATHEXT", ".EXE;.CMD")]);
        assert_eq!(r.resolve_sync("gh", &other, CWD).as_deref(), Some("C:\\other\\gh.EXE"));
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, name: &str, body: &str) -> String {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        }

        #[tokio::test]
        async fn rejects_an_endless_flood_without_disclosing_output_and_stops_the_child() {
            for stream in ["", ">&2"] {
                let flood = format!("while :; do echo private-fixture-private-fixture {stream}; done");
                let mut child = spawn_cli("/bin/sh", &["-c", &flood], &CliOptions::default()).unwrap();
                let error = capture_cli(&mut child, Duration::from_secs(2), 1024, None).await.unwrap_err();
                assert_eq!(error.to_string(), "CLI output exceeded the size limit. Reduce command output and retry.");
                assert!(child.has_exited());
            }
        }

        #[tokio::test]
        async fn names_the_command_and_the_limit_when_a_short_command_times_out() {
            let dir = tempfile::tempdir().unwrap();
            let command = script(dir.path(), "fake-agent", "sleep 3");
            let error = run_cli(&command, &["status"], Duration::from_secs(1), Default::default()).await.unwrap_err();
            assert_eq!(error.to_string(), "fake-agent did not answer within 1 second.");
        }

        #[tokio::test]
        async fn leaves_a_short_command_that_missed_its_limit_to_finish_by_itself() {
            let dir = tempfile::tempdir().unwrap();
            let done = dir.path().join("done");
            let command = script(dir.path(), "fake-agent", &format!("sleep 1.5; echo done > '{}'", done.display()));
            let error = run_cli(&command, &["status"], Duration::from_millis(500), Default::default()).await.unwrap_err();
            assert_eq!(error.to_string(), "fake-agent did not answer within 500 ms.");
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(done.exists());
        }

        #[tokio::test]
        async fn says_which_limit_an_unnamed_capture_missed() {
            let mut child = spawn_cli("/bin/sh", &["-c", "sleep 5"], &CliOptions::default()).unwrap();
            let error = capture_cli(&mut child, Duration::from_millis(50), 1024, None).await.unwrap_err();
            assert_eq!(error.to_string(), "The CLI did not answer within 50 ms.");
        }

        #[tokio::test]
        async fn counts_utf8_bytes_across_both_pipes_before_retaining_output() {
            let script = "printf '%s' \"$(printf 'é%.0s' $(seq 200))\"; printf '%s' \"$(printf 'é%.0s' $(seq 200))\" >&2";
            let mut child = spawn_cli("/bin/sh", &["-c", script], &CliOptions::default()).unwrap();
            let error = capture_cli(&mut child, Duration::from_secs(2), 700, None).await.unwrap_err();
            assert!(error.to_string().contains("output exceeded the size limit"));
        }

        #[tokio::test]
        async fn waits_for_inherited_output_pipes_to_drain_before_returning() {
            // A grandchild in its own session (not stopped with the group) writes late.
            // The parent waits until the grandchild left the group, then exits first.
            let script = "setsid sh -c 'sleep 0.5; printf late' & sleep 0.2; printf early-";
            if !is_installed("setsid", None).await {
                return;
            }
            let result = run_cli("/bin/sh", &["-c", script], Duration::from_secs(2), Default::default()).await.unwrap();
            assert_eq!(result, CapturedCli { code: Some(0), signal: None, stdout: "early-late".into(), stderr: String::new() });
        }

        #[tokio::test]
        async fn lays_an_extra_environment_over_the_inherited_one_and_keeps_the_desktop_path() {
            let options = RunCliOptions { env: env(&[("HARNESS_RUNCLI_HOME", "account-home")]), cwd: None };
            let result = run_cli("/bin/sh", &["-c", "printf '%s|%s' \"$HARNESS_RUNCLI_HOME\" \"$PATH\""], Duration::from_secs(10), options)
                .await
                .unwrap();
            let (home, path) = result.stdout.split_once('|').unwrap();
            assert_eq!(home, "account-home");
            #[allow(deprecated)]
            let user_bin = std::env::home_dir().unwrap().join(".local").join("bin");
            assert!(path.split(':').any(|entry| Path::new(entry) == user_bin));
        }

        #[tokio::test]
        async fn captures_provider_status_text_written_to_stderr() {
            let result = run_cli("/bin/sh", &["-c", "printf 'provider status' >&2"], Duration::from_secs(5), Default::default())
                .await
                .unwrap();
            assert_eq!(result, CapturedCli { code: Some(0), signal: None, stdout: String::new(), stderr: "provider status".into() });
        }

        #[tokio::test]
        async fn closes_stdin_so_a_command_that_reads_until_eof_can_finish() {
            let result = run_cli("/bin/sh", &["-c", "cat; printf eof"], Duration::from_secs(2), Default::default()).await.unwrap();
            assert_eq!(result.stdout, "eof");
        }

        #[tokio::test]
        async fn leaves_stdin_to_a_capture_caller_that_sends_a_request_body() {
            use tokio::io::AsyncWriteExt;
            let mut child = spawn_cli("/bin/sh", &["-c", "cat"], &CliOptions::default()).unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"request body").await.unwrap();
            drop(stdin);
            let result = capture_cli(&mut child, Duration::from_secs(2), 1024, None).await.unwrap();
            assert_eq!((result.code, result.stdout.as_str()), (Some(0), "request body"));
        }

        #[tokio::test]
        async fn can_replace_the_inherited_environment_for_untrusted_commands() {
            let options = CliOptions {
                env: env(&[("PATH", "/usr/bin:/bin"), ("HARNESS_VISIBLE", "yes")]),
                replace_env: true,
                ..Default::default()
            };
            // SAFETY: test-only; the variable is unique to this test.
            unsafe { std::env::set_var("HARNESS_HIDDEN_PROC", "secret") };
            let mut child =
                spawn_cli("/bin/sh", &["-c", "printf '%s|%s' \"$HARNESS_VISIBLE\" \"$HARNESS_HIDDEN_PROC\""], &options).unwrap();
            let result = capture_cli(&mut child, Duration::from_secs(5), 1024, None).await.unwrap();
            assert_eq!(result.stdout, "yes|");
        }

        #[tokio::test]
        async fn closes_stdin_so_a_version_probe_that_reads_until_eof_can_answer() {
            let dir = tempfile::tempdir().unwrap();
            let command = script(dir.path(), "fake-agent", "cat >/dev/null; echo 'warning: noise'; echo 'fake-agent 1.2.3'");
            assert_eq!(command_version(&command, Duration::from_secs(2)).await.as_deref(), Some("fake-agent 1.2.3"));
        }

        #[tokio::test]
        async fn reads_an_exact_version_from_an_executable_link_without_launching_it() {
            let dir = tempfile::tempdir().unwrap();
            let target = script(dir.path(), "2.3.4", "exit 1");
            let link = dir.path().join("fake-agent");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let link = link.to_string_lossy().into_owned();
            assert!(is_installed(&link, None).await);
            assert_eq!(command_version(&link, Duration::from_secs(2)).await.as_deref(), Some("2.3.4"));
        }

        #[tokio::test]
        async fn finds_a_user_local_shim_that_a_gui_path_would_miss() {
            let home = tempfile::tempdir().unwrap();
            let bin = home.path().join(".local").join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            script(&bin, "harness-gui-path", "exit 0");
            let e = env(&[("HOME", &home.path().to_string_lossy()), ("PATH", "/usr/bin:/bin")]);
            assert!(is_installed("harness-gui-path", Some(&e)).await);
            assert!(locate_command_sync("harness-gui-path", Some(&e)).is_some());
        }

        #[tokio::test]
        async fn does_not_take_a_directory_named_like_the_command_for_a_cli() {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("bin").join("harness-directory-cli")).unwrap();
            let e = env(&[
                ("HOME", &home.path().to_string_lossy()),
                ("PATH", &home.path().join("bin").to_string_lossy()),
            ]);
            assert!(!is_installed("harness-directory-cli", Some(&e)).await);
        }

        #[tokio::test]
        async fn uses_one_executable_for_detection_and_launches_then_clears_it() {
            let dir = tempfile::tempdir().unwrap();
            let executable = script(dir.path(), "custom executable", "echo \"wrapper 1.2.3 $*\"");
            set_command_override("egoista-test-command", Some(&executable));
            assert_eq!(locate_command("egoista-test-command", None).await, Some(PathBuf::from(&executable)));
            assert_eq!(locate_command_sync("egoista-test-command", None), Some(PathBuf::from(&executable)));
            assert!(command_version("egoista-test-command", Duration::from_secs(5)).await.unwrap().contains("1.2.3"));
            let ran = run_cli("egoista-test-command", &["hello world"], Duration::from_secs(5), Default::default()).await.unwrap();
            assert!(ran.stdout.contains("hello world"));
            set_command_override("egoista-test-command", None);
            assert_eq!(locate_command("egoista-test-command", None).await, None);
        }

        #[tokio::test]
        async fn reports_a_missing_executable_as_a_start_failure() {
            let error = run_cli("/nonexistent/egoista-cli", &[] as &[&str], Duration::from_secs(1), Default::default())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "CLI could not start. Check the executable and permissions.");
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::*;

        #[tokio::test]
        async fn preserves_literal_arguments_through_an_actual_forwarding_cmd_shim() {
            let dir = tempfile::tempdir().unwrap();
            let command = dir.path().join("echo args.cmd");
            // Each argument on its own line, as the batch file sees %1..%n after shift.
            std::fs::write(&command, "@echo off\r\n:loop\r\nif \"%~1\"==\"\" if \"%1\"==\"\" goto :eof\r\necho(%~1\r\nshift\r\ngoto loop\r\n").unwrap();
            let args = ["plain", "two words", "a&b|c<d>e^f%PATH%!NAME!(g)"];
            let options = CliOptions { env: env(&[("NAME", "must-not-expand")]), ..Default::default() };
            let mut child = spawn_cli(&command.to_string_lossy(), &args, &options).unwrap();
            let result = capture_cli(&mut child, Duration::from_secs(10), 1 << 20, None).await.unwrap();
            assert_eq!(result.code, Some(0));
            let lines: Vec<&str> = result.stdout.lines().collect();
            assert_eq!(lines, args);
        }

        #[tokio::test]
        async fn does_not_run_a_shim_from_the_working_directory_for_a_missing_command() {
            let workspace = tempfile::tempdir().unwrap();
            std::fs::write(workspace.path().join("harness-missing-tool.cmd"), "@echo off\r\necho shadowed\r\n").unwrap();
            let options = CliOptions { cwd: Some(workspace.path().to_path_buf()), ..Default::default() };
            let mut child = spawn_cli("harness-missing-tool", &[] as &[&str], &options).unwrap();
            let result = capture_cli(&mut child, Duration::from_secs(10), 1 << 20, None).await.unwrap();
            assert!(!result.stdout.contains("shadowed"));
            assert_ne!(result.code, Some(0));
        }
    }
}
