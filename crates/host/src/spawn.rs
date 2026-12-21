//! The one place the host starts a child process (other than PTY shells). Kept small and
//! internal so it can be swapped for `egoista-proc` once that crate lands.
//!
//! Every child runs in a process group of its own on POSIX (so stopping it stops what it
//! started) and without a console window on Windows. Windows `.cmd` shims are not handled
//! here: that logic lives only in `proc` (PORT.md rule 4).

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};

/// How long a child told to stop (SIGTERM) has before it is killed.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What to start.
#[derive(Debug, Clone, Default)]
pub(crate) struct Cmd {
    pub file: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    /// Set on top of the inherited environment.
    pub env: Vec<(OsString, OsString)>,
}

impl Cmd {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Cmd { file: file.into(), ..Cmd::default() }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args.extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    pub fn cwd(mut self, cwd: impl AsRef<Path>) -> Self {
        self.cwd = Some(cwd.as_ref().to_owned());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env.push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.file);
        command.args(&self.args);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command.kill_on_drop(false);
        command
    }
}

/// How a child ended: its exit code, None when a signal ended it.
pub(crate) type Exit = Option<i32>;

/// A running child with its pipes, and its exit once it has been reaped.
pub(crate) struct Started {
    pub pid: u32,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    pub exit: watch::Receiver<Option<Exit>>,
    kill: mpsc::Sender<()>,
}

/// Starts `cmd` with every stdio piped. Its exit is watched by a task of its own.
pub(crate) fn start(cmd: &Cmd) -> io::Result<Started> {
    let mut command = cmd.command();
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let pid = child.id().unwrap_or(0);
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (exit_tx, exit) = watch::channel(None);
    let (kill, mut kill_rx) = mpsc::channel::<()>(1);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                status = child.wait() => {
                    let code = status.ok().and_then(|s| s.code());
                    let _ = exit_tx.send(Some(code));
                    return;
                }
                Some(()) = kill_rx.recv() => {
                    let _ = child.start_kill();
                }
            }
        }
    });
    Ok(Started { pid, stdin, stdout, stderr, exit, kill })
}

impl Started {
    pub fn exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    /// Waits for the child to be reaped.
    pub async fn wait(&self) -> Exit {
        let mut exit = self.exit.clone();
        match exit.wait_for(Option::is_some).await {
            Ok(value) => value.flatten(),
            Err(_) => None,
        }
    }

    /// A handle that can stop the child after its pipes were taken apart.
    pub fn stopper(&self) -> Stopper {
        Stopper { pid: self.pid, exit: self.exit.clone(), kill: self.kill.clone() }
    }

    pub async fn stop(&self) {
        self.stopper().stop().await
    }
}

/// Stops a child started here with everything it started.
#[derive(Clone)]
pub(crate) struct Stopper {
    pid: u32,
    exit: watch::Receiver<Option<Exit>>,
    kill: mpsc::Sender<()>,
}

impl Stopper {
    /// POSIX: SIGTERM to its group, SIGKILL after a grace. Windows: `taskkill /T /F`.
    pub async fn stop(&self) {
        if self.exit.borrow().is_some() {
            #[cfg(unix)]
            signal_group(self.pid, libc::SIGKILL);
            return;
        }
        #[cfg(unix)]
        {
            signal_group(self.pid, libc::SIGTERM);
            let mut exit = self.exit.clone();
            let gone =
                tokio::time::timeout(STOP_GRACE, exit.wait_for(Option::is_some)).await.is_ok();
            // The leader's group may outlive it (a background child): end it too.
            signal_group(self.pid, libc::SIGKILL);
            if !gone {
                let _ = self.kill.send(()).await;
            }
        }
        #[cfg(windows)]
        {
            let _ = taskkill(self.pid).await;
            let _ = self.kill.send(()).await;
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.kill.send(()).await;
        }
    }

    /// Sends one signal to the child's process group (POSIX only; a no-op elsewhere).
    #[allow(unused_variables)]
    pub fn signal(&self, signal: i32) {
        #[cfg(unix)]
        if self.exit.borrow().is_none() {
            signal_group(self.pid, signal);
        }
    }
}

/// Signals a whole process group; a group already gone is not an error.
#[cfg(unix)]
pub(crate) fn signal_group(group: u32, signal: i32) {
    if group > 1 {
        // SAFETY: kill(2) with a negative pid signals a process group; no memory involved.
        unsafe {
            libc::kill(-(group as libc::pid_t), signal);
        }
    }
}

/// Ends a Windows process with its whole tree.
#[cfg(windows)]
pub(crate) async fn taskkill(pid: u32) -> io::Result<()> {
    let cmd = Cmd::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]);
    let mut command = cmd.command();
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command.status().await.map(|_| ())
}

/// What a command run to its end printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ran {
    /// Exit code; None when it was ended by a signal, stopped for taking too long or for
    /// printing too much.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// It was stopped: past its time limit or its output limit.
    pub stopped: bool,
}

impl Ran {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Limits for `run`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub timeout: Duration,
    pub max_output: usize,
}

impl Limits {
    pub fn new(timeout: Duration, max_output: usize) -> Self {
        Limits { timeout, max_output }
    }
}

/// Runs `cmd` to its end with stdin closed (or fed `input`), keeping what it prints. Errs only
/// when it could not be started; past its time or output limit it is stopped as a tree.
pub(crate) async fn run(cmd: &Cmd, limits: Limits, input: Option<&[u8]>) -> io::Result<Ran> {
    let mut started = start(cmd)?;
    let stopper = started.stopper();
    let stdin = started.stdin.take();
    let input = input.map(<[u8]>::to_vec);
    tokio::spawn(async move {
        if let Some(mut stdin) = stdin {
            if let Some(input) = input {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(&input).await;
            }
            drop(stdin);
        }
    });
    let mut stdout = started.stdout.take();
    let mut stderr = started.stderr.take();
    let mut out = Vec::new();
    let mut err = Vec::new();
    // Boxed: the read buffers and the select! state are large, and this future is nested inside
    // others already (git.read joins several). Kept on a worker's stack they overflowed it.
    let reading = Box::pin(read_both(&mut stdout, &mut stderr, &mut out, &mut err, limits.max_output));
    let stopped = tokio::time::timeout(limits.timeout, reading).await.unwrap_or(true);
    if stopped {
        stopper.stop().await;
        drop(stdout);
        drop(stderr);
        started.wait().await;
        return Ok(Ran { code: None, stdout: out, stderr: err, stopped: true });
    }
    let remaining = limits.timeout;
    let code = match tokio::time::timeout(remaining, started.wait()).await {
        Ok(code) => code,
        Err(_) => {
            stopper.stop().await;
            return Ok(Ran { code: None, stdout: out, stderr: err, stopped: true });
        }
    };
    Ok(Ran { code, stdout: out, stderr: err, stopped: false })
}

/// Reads both pipes to their ends; true when either passed `max`.
async fn read_both(
    stdout: &mut Option<ChildStdout>,
    stderr: &mut Option<ChildStderr>,
    out: &mut Vec<u8>,
    err: &mut Vec<u8>,
    max: usize,
) -> bool {
    let mut a = vec![0u8; 16 * 1024];
    let mut b = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            read = async { stdout.as_mut().unwrap().read(&mut a).await }, if stdout.is_some() => {
                match read {
                    Ok(0) | Err(_) => *stdout = None,
                    Ok(n) => out.extend_from_slice(&a[..n]),
                }
            }
            read = async { stderr.as_mut().unwrap().read(&mut b).await }, if stderr.is_some() => {
                match read {
                    Ok(0) | Err(_) => *stderr = None,
                    Ok(n) => err.extend_from_slice(&b[..n]),
                }
            }
            else => return false,
        }
        if out.len() > max || err.len() > max {
            return true;
        }
    }
}

/// A program on `dirs` by name: the first that is a file (and executable on POSIX). On Windows
/// only `extensions` count (`.exe`, `.com`, ...), never a bare name.
pub(crate) fn find_in(name: &str, dirs: &[PathBuf], extensions: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        if extensions.is_empty() {
            let file = dir.join(name);
            if is_executable(&file) {
                return Some(file);
            }
        } else {
            for extension in extensions {
                let file = dir.join(format!("{name}{extension}"));
                if is_executable(&file) {
                    return Some(file);
                }
            }
        }
    }
    None
}

pub(crate) fn is_executable(file: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(file) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(file.as_os_str().as_bytes()) else { return false };
        // SAFETY: access(2) reads a valid NUL-terminated path.
        unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The directories of a PATH value.
pub(crate) fn split_path(value: Option<&OsStr>) -> Vec<PathBuf> {
    value
        .map(|v| std::env::split_paths(v).filter(|p| !p.as_os_str().is_empty()).collect())
        .unwrap_or_default()
}

/// Looks a command up on the process PATH, as `locateCommand` does: an absolute path or
/// nothing. On Windows only `.COM` and `.EXE` count (a `.cmd` cannot start without a shell).
pub(crate) fn locate_command(name: &str) -> Option<PathBuf> {
    let dirs = split_path(std::env::var_os("PATH").as_deref());
    let found = if cfg!(windows) {
        find_in(name, &dirs, &[".com", ".exe"])
    } else {
        find_in(name, &dirs, &[])
    }?;
    found.is_absolute().then_some(found)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_and_keeps_output() {
        let cmd = Cmd::new("/bin/sh").args(["-c", "printf out; printf err >&2; exit 3"]);
        let ran = run(&cmd, Limits::new(Duration::from_secs(5), 1 << 20), None).await.unwrap();
        assert_eq!(ran.code, Some(3));
        assert_eq!(ran.stdout(), "out");
        assert_eq!(ran.stderr(), "err");
        assert!(!ran.stopped);
    }

    #[tokio::test]
    async fn stops_a_command_past_its_time() {
        let cmd = Cmd::new("/bin/sh").args(["-c", "printf early; sleep 30"]);
        let started = std::time::Instant::now();
        let ran = run(&cmd, Limits::new(Duration::from_millis(300), 1 << 20), None).await.unwrap();
        assert!(ran.stopped);
        assert_eq!(ran.code, None);
        assert_eq!(ran.stdout(), "early");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn stops_a_runaway_printer() {
        let cmd = Cmd::new("/bin/sh").args(["-c", "yes"]);
        let ran = run(&cmd, Limits::new(Duration::from_secs(10), 64 * 1024), None).await.unwrap();
        assert!(ran.stopped);
    }

    #[tokio::test]
    async fn feeds_stdin() {
        let cmd = Cmd::new("/bin/cat");
        let ran =
            run(&cmd, Limits::new(Duration::from_secs(5), 1 << 20), Some(b"hi")).await.unwrap();
        assert_eq!(ran.stdout(), "hi");
    }
}
