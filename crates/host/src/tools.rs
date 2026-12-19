//! Finding and starting command-line tools (gh, claude), and talking to one over its stdin
//! and stdout a line of JSON at a time.
//!
//! The host never opens a file that holds a sign-in and never sees a token: it asks the tools,
//! which keep their own sign-ins. Starts on one sign-in go one at a time (`one_at_a_time`), and
//! a process is let go by closing its input and waiting for it to finish; it's only told to
//! stop if it hangs.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};

use crate::spawn::{self, Cmd, Limits, Started};

/// A tool that was found: its file, and the PATH to start it with. `shim` is a Windows `.cmd`
/// that only runs through the shell (not started here: see `proc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub file: PathBuf,
    /// The PATH it was found with, set on its environment.
    pub path: Option<OsString>,
    pub shim: bool,
}

impl Tool {
    pub fn at(file: impl Into<PathBuf>) -> Self {
        Tool { file: file.into(), path: None, shim: false }
    }
}

/// What a tool run to its end said. `code` is None when it couldn't run or took too long.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Options for `Toolbox::run`.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    pub cwd: Option<PathBuf>,
}

impl RunOptions {
    pub fn timeout(ms: u64) -> Self {
        RunOptions { timeout: Some(Duration::from_millis(ms)), ..RunOptions::default() }
    }
    pub fn cwd(mut self, cwd: impl AsRef<Path>) -> Self {
        self.cwd = Some(cwd.as_ref().to_owned());
        self
    }
    pub fn env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }
}

/// How the host finds and runs tools; swapped for a fake in tests.
#[async_trait]
pub trait Toolbox: Send + Sync {
    async fn locate(&self, name: &str) -> Option<Tool>;
    async fn run(&self, tool: &Tool, args: &[String], options: RunOptions) -> ToolRun;
}

/// The most a tool may print before it counts as runaway and is stopped.
const OUTPUT_MAX: usize = 4 << 20;

/// Tools as found on this computer.
#[derive(Default)]
pub struct SystemTools {
    found: StdMutex<HashMap<String, Tool>>,
    shell_dirs: tokio::sync::OnceCell<Vec<PathBuf>>,
}

impl SystemTools {
    pub fn new() -> Self {
        SystemTools::default()
    }
}

#[async_trait]
impl Toolbox for SystemTools {
    async fn locate(&self, name: &str) -> Option<Tool> {
        if let Some(known) = self.found.lock().unwrap_or_else(|e| e.into_inner()).get(name)
            && known.file.exists() {
                return Some(known.clone());
            }
        self.found.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
        let mut dirs = quick_dirs();
        let mut hit = find_tool(name, &dirs);
        let needs_shell = match &hit {
            None => true,
            Some((file, _)) => !cfg!(windows) && is_script(file) && find_tool("node", &dirs).is_none(),
        };
        if needs_shell {
            let more = self.shell_dirs.get_or_init(shell_dirs).await;
            dirs = unique(dirs.into_iter().chain(more.iter().cloned()).collect());
            hit = find_tool(name, &dirs);
        }
        let (file, shim) = hit?;
        let tool = Tool { file, path: std::env::join_paths(&dirs).ok(), shim };
        self.found.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_owned(), tool.clone());
        Some(tool)
    }

    async fn run(&self, tool: &Tool, args: &[String], options: RunOptions) -> ToolRun {
        run_tool(tool, args, options).await
    }
}

/// Folders tools get installed to that an app opened from Finder or a launcher isn't told
/// about (its PATH is the system's bare one).
fn usual_dirs() -> Vec<PathBuf> {
    let home = crate::home_dir();
    if cfg!(windows) {
        let env = |key: &str, fallback: PathBuf| std::env::var_os(key).map(PathBuf::from).unwrap_or(fallback);
        let roaming = env("APPDATA", home.join("AppData").join("Roaming"));
        let local = env("LOCALAPPDATA", home.join("AppData").join("Local"));
        let program_files = env("ProgramFiles", PathBuf::from("C:\\Program Files"));
        return vec![
            home.join(".local").join("bin"),
            roaming.join("npm"),
            local.join("pnpm"),
            home.join(".bun").join("bin"),
            local.join("Volta").join("bin"),
            home.join("scoop").join("shims"),
            local.join("Microsoft").join("WinGet").join("Links"),
            local.join("Programs").join("GitHub CLI"),
            program_files.join("GitHub CLI"),
            program_files.join("nodejs"),
        ];
    }
    vec![
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".volta/bin"),
        home.join("Library/pnpm"),
        home.join(".local/share/pnpm"),
    ]
}

fn unique(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    dirs.into_iter().filter(|d| seen.insert(d.clone())).collect()
}

/// The folders known without asking anything: the app's own PATH, then the usual ones.
fn quick_dirs() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").or_else(|| std::env::var_os("Path"));
    unique(spawn::split_path(path.as_deref()).into_iter().chain(usual_dirs()).collect())
}

/// The PATH the user's shell sets up (version managers put node, and tools installed with it,
/// on it), asked of an interactive login shell once and read from between two marks. On
/// Windows a new terminal's PATH is the one saved in the registry, the machine's then yours.
async fn shell_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        let machine =
            registry_path("HKLM\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment");
        let user = registry_path("HKCU\\Environment");
        let (machine, user) = tokio::join!(machine, user);
        return machine.into_iter().chain(user).collect();
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let cmd = Cmd::new(shell).args(["-ilc", "printf \"\\n<yolren-path>%s</yolren-path>\\n\" \"$PATH\""]);
    let Ok(ran) = spawn::run(&cmd, Limits::new(Duration::from_secs(5), 1 << 20), None).await else {
        return Vec::new();
    };
    let out = ran.stdout();
    let Some(start) = out.find("<yolren-path>") else { return Vec::new() };
    let rest = &out[start + "<yolren-path>".len()..];
    let Some(end) = rest.find("</yolren-path>") else { return Vec::new() };
    spawn::split_path(Some(std::ffi::OsStr::new(&rest[..end])))
}

/// One PATH value from the registry, its %VARIABLES% filled in.
async fn registry_path(key: &str) -> Vec<PathBuf> {
    let cmd = Cmd::new("reg").args(["query", key, "/v", "Path"]);
    let Ok(ran) = spawn::run(&cmd, Limits::new(Duration::from_secs(5), 1 << 20), None).await else {
        return Vec::new();
    };
    let out = ran.stdout();
    let pattern = regex::Regex::new(r"(?i)\sPath\s+REG_(?:EXPAND_)?SZ\s+(.*)").expect("pattern");
    let Some(value) = pattern.captures(&out).and_then(|c| c.get(1)).map(|m| m.as_str().trim().to_owned())
    else {
        return Vec::new();
    };
    let vars = regex::Regex::new(r"%([^%]+)%").expect("pattern");
    let filled = vars.replace_all(&value, |c: &regex::Captures<'_>| {
        std::env::var(&c[1]).unwrap_or_else(|_| c[0].to_owned())
    });
    spawn::split_path(Some(std::ffi::OsStr::new(filled.as_ref())))
}

/// A file that can be run, by name, in the first of `dirs` that has it. On Windows an
/// `.exe`, else a `.cmd` (npm's shim for a script, which only runs through the shell).
fn find_tool(name: &str, dirs: &[PathBuf]) -> Option<(PathBuf, bool)> {
    if cfg!(windows) {
        for dir in dirs {
            for (extension, shim) in [(".exe", false), (".cmd", true)] {
                let file = dir.join(format!("{name}{extension}"));
                if file.is_file() {
                    return Some((file, shim));
                }
            }
        }
        return None;
    }
    spawn::find_in(name, dirs, &[]).map(|file| (file, false))
}

/// Starts with `#!`: a script, which needs its interpreter (node) on the PATH as well.
fn is_script(file: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 2];
    std::fs::File::open(file).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"#!"
}

fn command_for(tool: &Tool, args: &[String], env: &[(String, String)], cwd: Option<&Path>) -> std::io::Result<Cmd> {
    if tool.shim {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "a .cmd shim starts only through egoista-proc",
        ));
    }
    let mut cmd = Cmd::new(&tool.file).args(args);
    if let Some(path) = &tool.path {
        cmd = cmd.env("PATH", path);
    }
    for (key, value) in env {
        cmd = cmd.env(key, value);
    }
    if let Some(cwd) = cwd {
        cmd = cmd.cwd(cwd);
    }
    Ok(cmd)
}

/// Runs a tool to its end: its exit code (None if it couldn't run or took too long) and what
/// it printed. Never fails.
pub async fn run_tool(tool: &Tool, args: &[String], options: RunOptions) -> ToolRun {
    let Ok(cmd) = command_for(tool, args, &options.env, options.cwd.as_deref()) else {
        return ToolRun::default();
    };
    let timeout = options.timeout.unwrap_or(Duration::from_secs(15));
    match spawn::run(&cmd, Limits::new(timeout, OUTPUT_MAX), None).await {
        Ok(ran) => ToolRun {
            code: if ran.stopped { None } else { ran.code },
            stdout: ran.stdout(),
            stderr: ran.stderr(),
        },
        Err(_) => ToolRun::default(),
    }
}

/// Starts a tool that runs a while (a sign-in), its output piped back.
pub(crate) fn start_tool(tool: &Tool, args: &[String], env: &[(String, String)]) -> std::io::Result<Started> {
    spawn::start(&command_for(tool, args, env, None)?)
}

/// Runs `task` once everything asked before it for the same `key` has finished: a key is a
/// sign-in folder, so no two processes ever start on one sign-in together. Other keys don't
/// wait.
pub async fn one_at_a_time<T, F>(key: &str, task: F) -> T
where
    F: std::future::Future<Output = T>,
{
    static LINES: OnceLock<StdMutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let line = LINES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.to_owned())
        .or_default()
        .clone();
    let _turn = line.lock().await;
    task.await
}

/// A future that fails with `what took too long` past `ms`.
pub async fn within<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
    timeout: Duration,
    what: &str,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err(format!("{what} took too long")),
    }
}

/// After its input closes, how long a process has to finish by itself.
const FINISH: Duration = Duration::from_secs(6);
/// The most of one line that's kept (a runaway line is dropped, not buffered for ever).
const LINE_MAX: usize = 8 << 20;

/// A tool running with its stdin and stdout as lines of JSON. `messages` yields each line
/// that parses to an object; anything else it prints is ignored.
pub struct JsonLines {
    stdin: Mutex<Option<tokio::process::ChildStdin>>,
    started: Started,
    pub messages: mpsc::Receiver<Map<String, Value>>,
    said: Arc<StdMutex<String>>,
}

impl JsonLines {
    pub fn start(tool: &Tool, args: &[String], env: &[(String, String)], cwd: Option<&Path>) -> std::io::Result<Self> {
        let mut started = spawn::start(&command_for(tool, args, env, cwd)?)?;
        let stdin = started.stdin.take();
        let (tx, messages) = mpsc::channel(64);
        if let Some(mut stdout) = started.stdout.take() {
            tokio::spawn(async move {
                let mut buffer: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    let n = match stdout.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buffer.extend_from_slice(&chunk[..n]);
                    while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=end).collect();
                        let text = String::from_utf8_lossy(&line);
                        let text = text.trim();
                        if !text.starts_with('{') {
                            continue;
                        }
                        if let Ok(Value::Object(message)) = serde_json::from_str(text)
                            && tx.send(message).await.is_err() {
                                return;
                            }
                    }
                    if buffer.len() > LINE_MAX {
                        buffer.clear();
                    }
                }
            });
        }
        let said = Arc::new(StdMutex::new(String::new()));
        if let Some(mut stderr) = started.stderr.take() {
            let said = said.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        return;
                    }
                    let mut kept = said.lock().unwrap_or_else(|e| e.into_inner());
                    kept.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    let cut = kept.len().saturating_sub(2000);
                    if cut > 0 {
                        let at = (cut..kept.len()).find(|i| kept.is_char_boundary(*i)).unwrap_or(kept.len());
                        kept.drain(..at);
                    }
                }
            });
        }
        Ok(JsonLines { stdin: Mutex::new(stdin), started, messages, said })
    }

    pub fn alive(&self) -> bool {
        !self.started.exited()
    }

    /// The last of what it wrote to stderr.
    pub fn said(&self) -> String {
        self.said.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Waits for it to exit.
    pub async fn exited(&self) -> Option<i32> {
        self.started.wait().await
    }

    pub async fn write(&self, message: &Value) -> bool {
        if !self.alive() {
            return false;
        }
        let mut stdin = self.stdin.lock().await;
        let Some(pipe) = stdin.as_mut() else { return false };
        let mut line = serde_json::to_vec(message).unwrap_or_default();
        line.push(b'\n');
        pipe.write_all(&line).await.is_ok()
    }

    /// Lets it go: its input closes and it finishes what it's doing (writing a renewed sign-in
    /// among it). Only one still there after the wait is stopped as a tree. `now` skips the
    /// wait, for a process that holds no sign-in yet.
    pub async fn close(&self, now: bool) {
        if !self.alive() {
            return;
        }
        self.stdin.lock().await.take();
        let wait = if now { Duration::from_millis(300) } else { FINISH };
        if tokio::time::timeout(wait, self.started.wait()).await.is_ok() {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(4), self.started.stop()).await;
    }
}

/// Opens a page in the user's browser. Only https: the address comes from an agent's tool,
/// and goes to the system's opener as one argument, never through a shell.
pub fn open_in_browser(address: &str) -> bool {
    let Ok(url) = url::Url::parse(address) else { return false };
    if url.scheme() != "https" {
        return false;
    }
    let href = url.as_str().to_owned();
    let cmd = if cfg!(target_os = "macos") {
        Cmd::new("open").args([href])
    } else if cfg!(windows) {
        Cmd::new("rundll32").args(["url.dll,FileProtocolHandler".to_owned(), href])
    } else {
        Cmd::new("xdg-open").args([href])
    };
    detach(cmd);
    true
}

/// Starts a command and forgets it (an opener that returns at once).
pub(crate) fn detach(cmd: Cmd) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = spawn::run(&cmd, Limits::new(Duration::from_secs(30), 1 << 16), None).await;
        });
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A toolbox that answers from a script, for tests.
    use super::*;

    pub type Answer = Box<dyn Fn(&[String], &RunOptions) -> ToolRun + Send + Sync>;

    pub struct FakeTools {
        pub tool: Option<Tool>,
        pub answer: Answer,
        pub calls: StdMutex<Vec<(Vec<String>, RunOptions)>>,
        pub located: StdMutex<Vec<String>>,
    }

    impl FakeTools {
        pub fn new(answer: impl Fn(&[String], &RunOptions) -> ToolRun + Send + Sync + 'static) -> Self {
            FakeTools {
                tool: Some(Tool::at("gh")),
                answer: Box::new(answer),
                calls: StdMutex::new(Vec::new()),
                located: StdMutex::new(Vec::new()),
            }
        }
        pub fn missing() -> Self {
            let mut tools = FakeTools::new(|_, _| ToolRun::default());
            tools.tool = None;
            tools
        }
        pub fn calls(&self) -> Vec<(Vec<String>, RunOptions)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Toolbox for FakeTools {
        async fn locate(&self, name: &str) -> Option<Tool> {
            self.located.lock().unwrap().push(name.to_owned());
            self.tool.clone()
        }
        async fn run(&self, _tool: &Tool, args: &[String], options: RunOptions) -> ToolRun {
            self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
            (self.answer)(args, &options)
        }
    }

    pub fn ok(stdout: impl Into<String>) -> ToolRun {
        ToolRun { code: Some(0), stdout: stdout.into(), stderr: String::new() }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_a_tool_and_never_fails() {
        let tool = Tool::at("/bin/sh");
        let ran = run_tool(&tool, &["-c".into(), "echo hi; exit 2".into()], RunOptions::default()).await;
        assert_eq!(ran.code, Some(2));
        assert_eq!(ran.stdout, "hi\n");
        let missing = run_tool(&Tool::at("/nonexistent/tool"), &[], RunOptions::default()).await;
        assert_eq!(missing, ToolRun::default());
    }

    #[tokio::test]
    async fn runs_tasks_on_one_key_one_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let (running, most) = (running.clone(), most.clone());
            tasks.push(tokio::spawn(async move {
                one_at_a_time("seat", async {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn talks_json_lines() {
        let tool = Tool::at("/bin/sh");
        let script = r#"while read line; do echo "noise"; echo "$line"; done"#;
        let mut lines = JsonLines::start(&tool, &["-c".into(), script.into()], &[], None).unwrap();
        assert!(lines.write(&serde_json::json!({"type": "ping", "n": 1})).await);
        let message = lines.messages.recv().await.unwrap();
        assert_eq!(message["type"], "ping");
        lines.close(true).await;
        assert!(!lines.alive());
    }
}
