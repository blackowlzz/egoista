//! Terminals: a login shell on a PTY per pane, its output streamed to the window in short
//! batches with bounded backpressure, and the close semantics of docs/ARCHITECTURE.md
//! ("Closing a terminal").
//!
//! **Closing a terminal ends its foreground job, not everything it ever started.** Before the
//! hangup the foreground process group is read from the shell (forked as a session leader).
//! The shell gets SIGHUP; still running after a grace it is SIGKILLed, and the close is done
//! once the shell is gone. The foreground job is then stopped in the background: a grace to
//! exit on its own, then SIGTERM, then SIGKILL; a job that still cannot be stopped is logged.
//! On a pane close the shell's grace, the job's grace and the wait after SIGTERM are three
//! seconds each and the wait after SIGKILL one second. A shutdown counts every step from its
//! start: shells still running are SIGKILLed and jobs get SIGTERM from 0.2 s, SIGKILL at 2 s,
//! and the close gives up at 2.3 s. Before each signal the group is listed again; on Linux a
//! job is only signalled while every live member is still in the closed shell's session.
//! Background jobs (their own group through job control), `nohup … &`, `disown` and `setsid`
//! survive, as in a terminal emulator. On Windows the shell's whole tree is ended.
//!
//! Output: a reader thread per terminal decodes UTF-8 and hands chunks over a small bounded
//! channel, so a window that reads slowly blocks the reader and, through the kernel's PTY
//! buffer, the program writing; a task per terminal batches what arrives within 4 ms (at most
//! 64 KiB) into one `pty.data`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::json;
use tokio::sync::{Notify, mpsc, watch};

use crate::{HostError, Push, Result};

/// How long each close step lasts at most.
#[derive(Debug, Clone, Copy)]
pub struct CloseSteps {
    /// After SIGHUP: the shell's grace before SIGKILL; then the job's grace before SIGTERM.
    pub hangup: Duration,
    /// The job's wait after SIGTERM before SIGKILL.
    pub terminate: Duration,
    /// The job's wait after SIGKILL before the close gives up and logs it.
    pub kill: Duration,
}

impl CloseSteps {
    /// A pane or chat closing.
    pub const PANE: CloseSteps =
        CloseSteps { hangup: Duration::from_secs(3), terminate: Duration::from_secs(3), kill: Duration::from_secs(1) };
    /// Shutdown: when each step ends at the latest, counted from the start of the shutdown.
    pub const SHUTDOWN: CloseSteps = CloseSteps {
        hangup: Duration::from_millis(200),
        terminate: Duration::from_millis(2_000),
        kill: Duration::from_millis(2_300),
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
enum Step {
    Hangup,
    Terminate,
    Kill,
}

impl CloseSteps {
    fn of(&self, step: Step) -> Duration {
        match step {
            Step::Hangup => self.hangup,
            Step::Terminate => self.terminate,
            Step::Kill => self.kill,
        }
    }
}

/// How terminals start and stop.
#[derive(Debug, Clone)]
pub struct TerminalConfig {
    pub shell: PathBuf,
    pub args: Vec<String>,
    /// Set on top of the host's environment.
    pub env: Vec<(String, String)>,
    pub pane_steps: CloseSteps,
    pub shutdown_steps: CloseSteps,
    /// How long a closed shell may take to go before its close fails.
    pub close_timeout: Duration,
    /// How long output is gathered before it goes out.
    pub flush: Duration,
    /// The most output sent in one `pty.data`.
    pub batch: usize,
    /// How often a closed terminal's job is listed while it is being stopped.
    pub poll: Duration,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        let (shell, args) = terminal_shell();
        TerminalConfig {
            shell,
            args,
            env: vec![
                ("TERM".to_owned(), "xterm-256color".to_owned()),
                ("TERM_PROGRAM".to_owned(), crate::PRODUCT_NAME.to_owned()),
            ],
            pane_steps: CloseSteps::PANE,
            shutdown_steps: CloseSteps::SHUTDOWN,
            close_timeout: Duration::from_secs(10),
            flush: Duration::from_millis(4),
            batch: 64 * 1024,
            poll: Duration::from_millis(100),
        }
    }
}

/// The user's shell: `$SHELL -l` (bash without one); on Windows PowerShell 7 when it's on
/// PATH, else Windows PowerShell, `-NoLogo`.
pub fn terminal_shell() -> (PathBuf, Vec<String>) {
    if cfg!(windows) {
        let dirs = crate::spawn::split_path(std::env::var_os("PATH").as_deref());
        let pwsh = dirs.iter().any(|dir| std::fs::symlink_metadata(dir.join("pwsh.exe")).is_ok());
        let shell = if pwsh { "pwsh.exe" } else { "powershell.exe" };
        return (PathBuf::from(shell), vec!["-NoLogo".to_owned()]);
    }
    let shell = std::env::var_os("SHELL").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/bin/bash"));
    (shell, vec!["-l".to_owned()])
}

/// Output chunks waiting for the batching task: a reader that gets this far ahead waits.
const OUTPUT_QUEUE: usize = 8;
/// Keystrokes waiting for the writer thread.
const INPUT_QUEUE: usize = 256;
/// After the shell exits, how long its last output may take to arrive.
const LAST_OUTPUT: Duration = Duration::from_millis(250);

struct Term {
    master: StdMutex<Box<dyn MasterPty + Send>>,
    input: mpsc::Sender<Vec<u8>>,
    killer: StdMutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    /// The shell's exit code, once it's gone.
    exit: watch::Receiver<Option<u32>>,
    closing: AtomicBool,
}

impl Term {
    fn exited(&self) -> bool {
        self.exit.borrow().is_some()
    }
}

/// The foreground process group of a closed shell, and that shell's session.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    group: u32,
    session: String,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Ended,
    Running,
    Foreign,
    Unreadable,
}

#[cfg(unix)]
impl JobState {
    fn why(self) -> &'static str {
        match self {
            JobState::Ended => "it ended",
            JobState::Running => "it survived SIGKILL",
            JobState::Foreign => "its group now holds another session",
            JobState::Unreadable => "its processes could not be listed",
        }
    }
}

struct Shared {
    config: TerminalConfig,
    push: Push,
    terms: StdMutex<HashMap<String, Arc<Term>>>,
    /// When the shutdown began.
    shutdown: watch::Sender<Option<Instant>>,
    /// Closes still waiting on their shells.
    closes: Pending,
    /// Jobs of closed terminals still being stopped.
    jobs: Pending,
}

/// Work under way that can be waited for.
#[derive(Default)]
struct Pending {
    count: AtomicUsize,
    done: Notify,
}

impl Pending {
    fn start(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
    }

    fn finish(&self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.done.notify_waiters();
        }
    }

    async fn settled(&self) {
        loop {
            let notified = self.done.notified();
            if self.count.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// A window's terminals.
#[derive(Clone)]
pub struct Terminals {
    shared: Arc<Shared>,
}

impl Terminals {
    pub fn new(config: TerminalConfig, push: Push) -> Self {
        Terminals {
            shared: Arc::new(Shared {
                config,
                push,
                terms: StdMutex::new(HashMap::new()),
                shutdown: watch::Sender::new(None),
                closes: Pending::default(),
                jobs: Pending::default(),
            }),
        }
    }

    pub fn shell(&self) -> &Path {
        &self.shared.config.shell
    }

    fn get(&self, id: &str) -> Option<Arc<Term>> {
        self.shared.terms.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
    }

    /// Opens a terminal at `cwd` (home when it's gone). Its output arrives as `pty.data`, its
    /// end as `pty.exit`.
    pub fn open(&self, id: &str, cols: u16, rows: u16, cwd: Option<&str>) -> Result<()> {
        let config = &self.shared.config;
        let size = PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size).map_err(|e| HostError::Terminal(e.to_string()))?;
        let mut command = CommandBuilder::new(&config.shell);
        command.args(&config.args);
        // A folder that was moved or deleted: the terminal opens at home instead.
        let cwd = cwd.filter(|c| crate::is_folder(c)).map_or_else(crate::home_dir, PathBuf::from);
        command.cwd(cwd);
        for (key, value) in &config.env {
            command.env(key, value);
        }
        let mut child = pair.slave.spawn_command(command).map_err(|e| HostError::Terminal(e.to_string()))?;
        // The shell holds the only slave end: its output ends when it (and what it started) go.
        drop(pair.slave);
        let master = pair.master;
        let reader = master.try_clone_reader().map_err(|e| HostError::Terminal(e.to_string()))?;
        let writer = master.take_writer().map_err(|e| HostError::Terminal(e.to_string()))?;
        let pid = child.process_id();
        let killer = child.clone_killer();

        let (exit_tx, exit) = watch::channel(None);
        std::thread::Builder::new()
            .name(format!("pty-wait-{id}"))
            .spawn(move || {
                let code = match child.wait() {
                    // node-pty reports a signalled shell with exit code 0.
                    Ok(status) if status.signal().is_some() => 0,
                    Ok(status) => status.exit_code(),
                    Err(_) => 1,
                };
                let _ = exit_tx.send(Some(code));
            })
            .map_err(HostError::Io)?;

        let (input, input_rx) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE);
        spawn_writer(id, writer, input_rx)?;
        let (data_tx, data_rx) = mpsc::channel::<String>(OUTPUT_QUEUE);
        spawn_reader(id, reader, data_tx, config.batch)?;

        let term = Arc::new(Term {
            master: StdMutex::new(master),
            input,
            killer: StdMutex::new(killer),
            pid,
            exit,
            closing: AtomicBool::new(false),
        });
        let replaced = self.shared.terms.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_owned(), term.clone());
        if let Some(old) = replaced {
            // The window reused an id: the old terminal goes.
            self.close_term(old);
        }
        tokio::spawn(stream_output(self.shared.clone(), id.to_owned(), term, data_rx));
        Ok(())
    }

    /// Types into a terminal, waiting while its input queue is full.
    pub async fn write(&self, id: &str, data: &str) {
        if let Some(term) = self.get(id) {
            let _ = term.input.send(data.as_bytes().to_vec()).await;
        }
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) {
        if let Some(term) = self.get(id) {
            let size = PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 };
            let _ = term.master.lock().unwrap_or_else(|e| e.into_inner()).resize(size);
        }
    }

    /// Closes a terminal: done once its shell is gone; its foreground job is stopped after.
    pub fn close(&self, id: &str) -> Option<tokio::task::JoinHandle<()>> {
        let term = self.get(id)?;
        Some(self.close_term(term))
    }

    fn close_term(&self, term: Arc<Term>) -> tokio::task::JoinHandle<()> {
        let shared = self.shared.clone();
        let first = !term.closing.swap(true, Ordering::AcqRel);
        if first {
            shared.closes.start();
        }
        tokio::spawn(async move {
            if first {
                end_terminal(&shared, &term).await;
                shared.closes.finish();
            }
        })
    }

    /// Ids of the terminals still open.
    pub fn ids(&self) -> Vec<String> {
        self.shared.terms.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect()
    }

    /// Closes every terminal under the shutdown schedule and waits for their shells and jobs.
    pub async fn close_all(&self) {
        self.shared.shutdown.send_if_modified(|at| {
            if at.is_none() {
                *at = Some(Instant::now());
                true
            } else {
                false
            }
        });
        let terms: Vec<Arc<Term>> = self.shared.terms.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for term in terms {
            self.close_term(term);
        }
        // Closes begun before the shutdown finish on its schedule too.
        self.shared.closes.settled().await;
        self.jobs_settled().await;
    }

    /// Waits until every closed terminal's job has been dealt with.
    pub async fn jobs_settled(&self) {
        self.shared.jobs.settled().await;
    }
}

fn spawn_writer(id: &str, mut writer: Box<dyn Write + Send>, mut input: mpsc::Receiver<Vec<u8>>) -> Result<()> {
    std::thread::Builder::new()
        .name(format!("pty-write-{id}"))
        .spawn(move || {
            while let Some(bytes) = input.blocking_recv() {
                if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                    return;
                }
            }
        })
        .map(|_| ())
        .map_err(HostError::Io)
}

fn spawn_reader(id: &str, mut reader: Box<dyn Read + Send>, data: mpsc::Sender<String>, batch: usize) -> Result<()> {
    std::thread::Builder::new()
        .name(format!("pty-read-{id}"))
        .spawn(move || {
            let mut buffer = vec![0u8; batch.clamp(4096, 64 * 1024)];
            let mut decoder = crate::utf8::Utf8Stream::default();
            loop {
                let n = match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut text = String::with_capacity(n);
                decoder.push(&buffer[..n], &mut text);
                if !text.is_empty() && data.blocking_send(text).is_err() {
                    return;
                }
            }
            let mut rest = String::new();
            decoder.finish(&mut rest);
            if !rest.is_empty() {
                let _ = data.blocking_send(rest);
            }
        })
        .map(|_| ())
        .map_err(HostError::Io)
}

/// Batches a terminal's output into `pty.data` and says `pty.exit` once its shell is gone.
async fn stream_output(shared: Arc<Shared>, id: String, term: Arc<Term>, mut data: mpsc::Receiver<String>) {
    let mut exit = term.exit.clone();
    let push = &shared.push;
    let flush = shared.config.flush;
    let batch = shared.config.batch;
    let send = |text: String| {
        let message = json!({ "type": "pty.data", "id": id, "data": text });
        async move { push.send(message).await }
    };
    // Gathers what else arrives within the flush window, up to a batch.
    async fn gather(data: &mut mpsc::Receiver<String>, mut text: String, flush: Duration, batch: usize) -> (String, bool) {
        let deadline = tokio::time::Instant::now() + flush;
        while text.len() < batch {
            match tokio::time::timeout_at(deadline, data.recv()).await {
                Ok(Some(more)) => text.push_str(&more),
                Ok(None) => return (text, true),
                Err(_) => break,
            }
        }
        (text, false)
    }
    let mut reader_done = false;
    loop {
        tokio::select! {
            biased;
            chunk = data.recv(), if !reader_done => match chunk {
                Some(first) => {
                    let (text, ended) = gather(&mut data, first, flush, batch).await;
                    reader_done = ended;
                    send(text).await;
                }
                None => reader_done = true,
            },
            _ = async { let _ = exit.wait_for(Option::is_some).await; } => break,
        }
    }
    // The shell is gone: its last output may still be on the way (a job it left may hold the
    // PTY open, so this doesn't wait for the end of the output).
    while !reader_done {
        match tokio::time::timeout(LAST_OUTPUT, data.recv()).await {
            Ok(Some(first)) => {
                let (text, ended) = gather(&mut data, first, flush, batch).await;
                reader_done = ended;
                send(text).await;
            }
            Ok(None) | Err(_) => break,
        }
    }
    let code = exit.borrow().unwrap_or(0);
    {
        let mut terms = shared.terms.lock().unwrap_or_else(|e| e.into_inner());
        if terms.get(&id).is_some_and(|t| Arc::ptr_eq(t, &term)) {
            terms.remove(&id);
        }
    }
    push.send(json!({ "type": "pty.exit", "id": id, "code": code })).await;
}

/// When a step that started at `started` ends at the latest; a shutdown shortens it.
fn step_end(shared: &Shared, step: Step, started: Instant) -> Instant {
    let end = started + shared.config.pane_steps.of(step);
    match *shared.shutdown.borrow() {
        Some(at) => end.min(at + shared.config.shutdown_steps.of(step)),
        None => end,
    }
}

/// Waits for the shell's exit within a step; false when the step ran out first.
async fn shell_gone_within(shared: &Shared, term: &Term, step: Step, started: Instant) -> bool {
    let mut exit = term.exit.clone();
    let mut shutdown = shared.shutdown.subscribe();
    loop {
        let end = step_end(shared, step, started);
        if Instant::now() >= end {
            return term.exited();
        }
        tokio::select! {
            _ = async { let _ = exit.wait_for(Option::is_some).await; } => return true,
            _ = tokio::time::sleep_until(end.into()) => {}
            _ = shutdown.changed() => {}
        }
    }
}

async fn end_terminal(shared: &Arc<Shared>, term: &Arc<Term>) {
    #[cfg(unix)]
    {
        end_terminal_unix(shared, term).await;
    }
    #[cfg(windows)]
    {
        // Taskkill walks the tree from the shell, so the shell stays until it has; the PTY is
        // closed only if that fails.
        if let Some(pid) = term.pid {
            if crate::spawn::taskkill(pid).await.is_err() {
                let _ = term.killer.lock().unwrap_or_else(|e| e.into_inner()).kill();
            }
        } else {
            let _ = term.killer.lock().unwrap_or_else(|e| e.into_inner()).kill();
        }
        let _ = shell_gone_within(shared, term, Step::Hangup, Instant::now()).await;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = shared;
        let _ = term.killer.lock().unwrap_or_else(|e| e.into_inner()).kill();
    }
}

#[cfg(unix)]
async fn end_terminal_unix(shared: &Arc<Shared>, term: &Arc<Term>) {
    // SIGHUP alone may be ignored by a foreground job (a server that reloads on it outlives
    // the pane). Read which job holds the terminal now: once the shell exits, nothing says.
    let shell = match term.pid {
        Some(pid) if !term.exited() => owned_shell(processes::inspect(pid).await, pid),
        _ => None,
    };
    let job = shell.as_ref().filter(|s| s.foreground > 1).map(|s| Job { group: s.foreground, session: s.session.clone() });
    if let Err(error) = term.killer.lock().unwrap_or_else(|e| e.into_inner()).kill() {
        tracing::debug!("[terminal] hangup failed: {error}");
    }
    let started = Instant::now();
    // During a shutdown the job's steps end at fixed times anyway: hand it over at once.
    let mut handed_over = false;
    if shared.shutdown.borrow().is_some()
        && let Some(job) = &job {
            track_job(shared, job.clone());
            handed_over = true;
        }
    let mut shutdown = shared.shutdown.subscribe();
    if shell.is_some() {
        let gone = tokio::select! {
            gone = shell_gone_within(shared, term, Step::Hangup, started) => gone,
            _ = async { let _ = shutdown.wait_for(Option::is_some).await; }, if !handed_over => {
                if let Some(job) = &job {
                    track_job(shared, job.clone());
                    handed_over = true;
                }
                shell_gone_within(shared, term, Step::Hangup, started).await
            }
        };
        if !gone {
            // A shell that ignores SIGHUP would keep its PTY and job alive. Ask again first: a
            // pid that is no longer our session leader is not ours to kill.
            if let Some(pid) = term.pid
                && !term.exited() && owned_shell(processes::inspect(pid).await, pid).is_some() && !term.exited() {
                    // SAFETY: kill(2) on our own unreaped child.
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
        }
    }
    let mut exit = term.exit.clone();
    if tokio::time::timeout(shared.config.close_timeout, exit.wait_for(Option::is_some)).await.is_err() {
        tracing::warn!("[terminal] shutdown timed out for a terminal's shell");
    }
    // The shell's exit sent its foreground job SIGHUP. Background jobs are left to the shell,
    // as a terminal emulator leaves them. The close is done; the job may take seconds more.
    if !handed_over
        && let Some(job) = job {
            track_job(shared, job);
        }
}

#[cfg(unix)]
fn track_job(shared: &Arc<Shared>, job: Job) {
    shared.jobs.start();
    let shared = shared.clone();
    tokio::spawn(async move {
        stop_job(&shared, &job).await;
        shared.jobs.finish();
    });
}

/// Stops what is left of a closed terminal's job; one that cannot be stopped is logged.
#[cfg(unix)]
async fn stop_job(shared: &Shared, job: &Job) {
    let mut state = await_job(shared, job, Step::Hangup).await;
    if state == JobState::Running {
        crate::spawn::signal_group(job.group, libc::SIGTERM);
        state = await_job(shared, job, Step::Terminate).await;
    }
    if state == JobState::Running {
        crate::spawn::signal_group(job.group, libc::SIGKILL);
        state = await_job(shared, job, Step::Kill).await;
    }
    if state != JobState::Ended {
        tracing::warn!("[terminal] left job {} of a closed terminal: {}", job.group, state.why());
    }
}

/// Waits up to one step for the job to end. `Running` means it is still the closed shell's
/// job, read just now, so the caller may signal it.
#[cfg(unix)]
async fn await_job(shared: &Shared, job: &Job, step: Step) -> JobState {
    let started = Instant::now();
    let mut shutdown = shared.shutdown.subscribe();
    loop {
        // Members that exited stay in the group as zombies until their parent reaps them.
        let members: Option<Vec<processes::Row>> = processes::list()
            .await
            .map(|rows| rows.into_iter().filter(|row| row.group == job.group && !row.zombie).collect());
        if let Some(members) = &members {
            if members.is_empty() {
                return JobState::Ended;
            }
            // A recycled group id now names someone else's processes (Linux only: macOS
            // reports session 0 for every process).
            if members.iter().any(|m| m.session != job.session) {
                return JobState::Foreign;
            }
        }
        let end = step_end(shared, step, started);
        let now = Instant::now();
        if now >= end {
            return if members.is_some() { JobState::Running } else { JobState::Unreadable };
        }
        let pause = (end - now).min(shared.config.poll);
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = shutdown.changed() => {}
        }
    }
}

/// The shell behind a PTY, only while this process forked it as a session leader.
#[cfg(unix)]
fn owned_shell(row: Option<processes::Row>, pid: u32) -> Option<processes::Row> {
    let me = std::process::id();
    row.filter(|shell| shell.pid == pid && shell.leader && shell.parent == me && shell.group == pid)
}

#[cfg(unix)]
mod processes {
    //! POSIX processes as `ps` reports them: Linux reads `/proc` directly, elsewhere `ps`.

    #[cfg(not(target_os = "linux"))]
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Row {
        pub pid: u32,
        pub parent: u32,
        pub group: u32,
        /// Its terminal's foreground process group.
        pub foreground: u32,
        /// Only ever compared. Linux gives the session id; macOS `ps` prints 0 for every
        /// process, so there the session check guards nothing.
        pub session: String,
        pub leader: bool,
        pub zombie: bool,
    }

    #[cfg(target_os = "linux")]
    fn stat_row(pid: u32) -> Option<Row> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid pgrp session tty_nr tpgid …`; comm may hold spaces and ')'.
        let rest = &text[text.rfind(')')? + 2..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<i64>().ok();
        let state = fields.first()?;
        let session = number(3)?;
        Some(Row {
            pid,
            parent: number(1)? as u32,
            group: number(2)? as u32,
            foreground: number(5)?.max(0) as u32,
            session: session.to_string(),
            leader: session == i64::from(pid),
            zombie: state.starts_with('Z'),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn inspect(pid: u32) -> Option<Row> {
        stat_row(pid)
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn list() -> Option<Vec<Row>> {
        tokio::task::spawn_blocking(|| {
            let entries = std::fs::read_dir("/proc").ok()?;
            Some(
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .filter_map(stat_row)
                    .collect(),
            )
        })
        .await
        .ok()
        .flatten()
    }

    // One -o per column: BSD ps takes everything after the first `=` as that column's header.
    #[cfg(not(target_os = "linux"))]
    const COLUMNS: [&str; 12] = ["-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "tpgid=", "-o", "sess=", "-o", "stat="];

    #[cfg(not(target_os = "linux"))]
    async fn ps(args: &[&str]) -> Option<Vec<Row>> {
        let cmd = crate::spawn::Cmd::new("ps").args(args).args(COLUMNS);
        let ran = crate::spawn::run(&cmd, crate::spawn::Limits::new(Duration::from_secs(1), 4 << 20), None).await.ok()?;
        if ran.stopped {
            return None;
        }
        Some(rows(&ran.stdout()))
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) async fn inspect(pid: u32) -> Option<Row> {
        ps(&["-p", &pid.to_string()]).await?.into_iter().find(|r| r.pid == pid)
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) async fn list() -> Option<Vec<Row>> {
        ps(&["-A"]).await
    }

    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(super) fn rows(stdout: &str) -> Vec<Row> {
        stdout
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() != 6 {
                    return None;
                }
                let n = |at: usize| fields[at].parse::<i64>().ok();
                let (pid, parent, group, foreground) = (n(0)?, n(1)?, n(2)?, n(3)?);
                Some(Row {
                    pid: pid as u32,
                    parent: parent as u32,
                    group: group as u32,
                    foreground: foreground.max(0) as u32,
                    session: fields[4].to_owned(),
                    leader: fields[5].contains('s'),
                    zombie: fields[5].starts_with('Z'),
                })
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_ps_rows() {
            let out = "  100     1   100   120 100 Ss\n  120   100   120   120 100 S+\n  130   100   130   120 100 Z\nbad line\n";
            let rows = rows(out);
            assert_eq!(rows.len(), 3);
            assert!(rows[0].leader);
            assert_eq!(rows[0].foreground, 120);
            assert!(rows[2].zombie);
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn reads_this_process_from_proc() {
            let me = inspect(std::process::id()).await.unwrap();
            assert_eq!(me.pid, std::process::id());
            assert!(list().await.unwrap().iter().any(|r| r.pid == me.pid));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn config() -> TerminalConfig {
        TerminalConfig {
            shell: PathBuf::from("/bin/sh"),
            args: Vec::new(),
            env: vec![("TERM".into(), "dumb".into()), ("PS1".into(), "$ ".into())],
            pane_steps: CloseSteps {
                hangup: Duration::from_millis(300),
                terminate: Duration::from_millis(500),
                kill: Duration::from_millis(500),
            },
            shutdown_steps: CloseSteps::SHUTDOWN,
            close_timeout: Duration::from_secs(5),
            flush: Duration::from_millis(4),
            batch: 64 * 1024,
            poll: Duration::from_millis(20),
        }
    }

    /// Reads pushed messages until `until` matches one; everything seen so far.
    async fn read_until(rx: &mut mpsc::Receiver<serde_json::Value>, until: impl Fn(&serde_json::Value, &str) -> bool) -> (String, Vec<serde_json::Value>) {
        let mut output = String::new();
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let message = tokio::time::timeout_at(deadline, rx.recv()).await.expect("in time").expect("open");
            if message["type"] == "pty.data" {
                output.push_str(message["data"].as_str().unwrap());
            }
            seen.push(message.clone());
            if until(&message, &output) {
                return (output, seen);
            }
        }
    }

    fn alive(pid: i32) -> bool {
        // A zombie still answers kill(0); read its state.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat[stat.rfind(')').unwrap() + 2..].starts_with('Z'),
            // SAFETY: probing with signal 0.
            Err(_) => unsafe { libc::kill(pid, 0) == 0 },
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn streams_output_takes_input_and_says_when_the_shell_exits() {
        let (push, mut rx) = Push::channel(64);
        let terminals = Terminals::new(config(), push);
        terminals.open("t1", 80, 24, Some("/")).unwrap();
        terminals.write("t1", "echo hel''lo; pwd\n").await;
        let (output, _) = read_until(&mut rx, |_, out| out.contains("hello")).await;
        assert!(output.contains("hello"));
        terminals.resize("t1", 100, 30);
        terminals.write("t1", "stty size; exit 7\n").await;
        let (output, seen) = read_until(&mut rx, |m, _| m["type"] == "pty.exit").await;
        assert!(output.contains("30 100"), "{output}");
        assert_eq!(seen.last().unwrap(), &json!({ "type": "pty.exit", "id": "t1", "code": 7 }));
        assert!(terminals.ids().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closing_ends_a_foreground_job_that_ignores_the_hangup() {
        let (push, mut rx) = Push::channel(256);
        let terminals = Terminals::new(config(), push);
        terminals.open("t2", 80, 24, None).unwrap();
        // The job ignores SIGHUP: only the close's SIGTERM ends it.
        terminals.write("t2", "sh -c 'trap \"\" HUP; echo JOB=$$; exec sleep 60'\n").await;
        let pattern = regex::Regex::new(r"JOB=(\d+)").unwrap();
        let (output, _) = read_until(&mut rx, |_, out| pattern.is_match(out)).await;
        let job: i32 = pattern.captures(&output).unwrap()[1].parse().unwrap();
        assert!(alive(job));
        let started = Instant::now();
        terminals.close("t2").unwrap().await.unwrap();
        terminals.jobs_settled().await;
        assert!(!alive(job), "the foreground job outlived its terminal");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_background_job_with_its_own_group_survives() {
        let (push, mut rx) = Push::channel(256);
        let terminals = Terminals::new(config(), push);
        terminals.open("t3", 80, 24, None).unwrap();
        // setsid leaves the terminal's group (and session) from anywhere.
        terminals.write("t3", "setsid sh -c 'echo BG=$$; exec sleep 30' </dev/null & \n").await;
        let pattern = regex::Regex::new(r"BG=(\d+)").unwrap();
        let (output, _) = read_until(&mut rx, |_, out| pattern.is_match(out)).await;
        let background: i32 = pattern.captures(&output).unwrap()[1].parse().unwrap();
        terminals.close("t3").unwrap().await.unwrap();
        terminals.jobs_settled().await;
        assert!(alive(background));
        // SAFETY: cleaning up the test's own process.
        unsafe {
            libc::kill(background, libc::SIGKILL);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_closes_every_terminal_on_its_schedule() {
        let (push, mut rx) = Push::channel(256);
        let mut config = config();
        config.pane_steps = CloseSteps::PANE;
        let terminals = Terminals::new(config, push);
        terminals.open("a", 80, 24, None).unwrap();
        terminals.write("a", "sh -c 'trap \"\" HUP; echo JOB=$$; exec sleep 60'\n").await;
        let pattern = regex::Regex::new(r"JOB=(\d+)").unwrap();
        let (output, _) = read_until(&mut rx, |_, out| pattern.is_match(out)).await;
        let job: i32 = pattern.captures(&output).unwrap()[1].parse().unwrap();
        terminals.open("b", 80, 24, None).unwrap();
        let started = Instant::now();
        terminals.close_all().await;
        assert!(!alive(job));
        // SIGTERM goes out at 0.2 s on the shutdown schedule, not after the pane's 3 s.
        assert!(started.elapsed() < Duration::from_millis(2_500), "{:?}", started.elapsed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opens_at_home_when_the_folder_is_gone() {
        let (push, mut rx) = Push::channel(64);
        let terminals = Terminals::new(config(), push);
        terminals.open("t4", 80, 24, Some("/definitely/not/here")).unwrap();
        terminals.write("t4", "pwd; exit\n").await;
        let (output, _) = read_until(&mut rx, |m, _| m["type"] == "pty.exit").await;
        assert!(output.contains(&*crate::home_dir().to_string_lossy()), "{output}");
    }
}
