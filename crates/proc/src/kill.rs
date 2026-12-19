//! Owned child processes and process-tree termination.
//!
//! Every CLI a session starts is an [`OwnedChild`]: on Unix it leads a session
//! (and process group) of its own via `setsid`, so its whole tree can be
//! signalled without ever guessing a group that could include the app. On
//! Windows the tree is stopped with `taskkill /T /F`, because npm CLIs start as
//! `cmd.exe` running a `.cmd` shim and killing only the shim orphans the CLI.
//!
//! Ownership is RAII: when the last [`ChildControl`] for a running child is
//! dropped, its tree is stopped in the background. A short command that should
//! be allowed to finish by itself is handed to [`ChildControl::leave_running`].

use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, Shared};
use futures_util::stream::{FuturesUnordered, StreamExt};
use futures_util::FutureExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout};

/// `CREATE_NO_WINDOW`: a console child gets no window of its own.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;
/// Same values on Linux, macOS and the BSDs.
const EPERM: i32 = 1;
const ESRCH: i32 = 3;

/// How a child ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit code, if it exited normally.
    pub code: Option<i32>,
    /// Terminating signal number (Unix), if a signal ended it.
    pub signal: Option<i32>,
}

impl From<std::process::ExitStatus> for ExitInfo {
    fn from(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        Self { code: status.code(), signal }
    }
}

/// A process tree that could not be stopped.
#[derive(Debug, Clone, thiserror::Error)]
pub enum KillError {
    /// Members of the owned group survived SIGKILL.
    #[error("Owned process group did not stop after forced termination")]
    GroupDidNotStop,
    /// The child survived a forced kill.
    #[error("Child process did not exit after forced termination")]
    DidNotExit,
    /// Signalling the group failed (for example `EPERM`).
    #[error("could not signal the process group: {0}")]
    Signal(Arc<io::Error>),
}

/// Options for [`spawn_owned`].
#[derive(Clone, Copy, Debug, Default)]
pub struct OwnedSpawnOptions {
    /// Unix: leave the process group running when its leader exits, until
    /// [`ChildControl::kill_tree`], the last handle's drop or
    /// [`stop_unfinished_trees`] stops it. For a CLI that exits after every
    /// turn while a server it started is meant to stay up.
    pub keep_group_after_exit: bool,
}

/// Spawn `command` as an owned process tree.
///
/// Unix: the child calls `setsid`, so it leads a new session and process
/// group. Windows: the child gets no console window. Stdio is whatever the
/// caller configured. Must be called inside a Tokio runtime.
pub fn spawn_owned(mut command: Command, options: OwnedSpawnOptions) -> io::Result<OwnedChild> {
    command.kill_on_drop(false);
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn()?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (exit_tx, exit_rx) = watch::channel(None);
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let group = if cfg!(unix) { pid.map(|pid| Arc::new(Group::register(pid as i32))) } else { None };
    let registration = Registration::new(pid);
    tokio::spawn(reap(child, Reaper {
        pid,
        exit: exit_tx,
        commands: commands_rx,
        group: group.clone(),
        keep_group: options.keep_group_after_exit,
        registration,
    }));
    Ok(OwnedChild {
        control: ChildControl {
            shared: Arc::new(ControlShared {
                pid,
                exit: exit_rx,
                commands: commands_tx,
                group,
                stop_lock: tokio::sync::Mutex::new(()),
            }),
        },
        stdin,
        stdout,
        stderr,
    })
}

/// A spawned, owned child: its stdio pipes plus a [`ChildControl`] (reachable
/// through `Deref`). Take the pipes out of the public fields as needed.
pub struct OwnedChild {
    control: ChildControl,
    /// The child's stdin, if piped.
    pub stdin: Option<ChildStdin>,
    /// The child's stdout, if piped.
    pub stdout: Option<ChildStdout>,
    /// The child's stderr, if piped.
    pub stderr: Option<ChildStderr>,
}

impl OwnedChild {
    /// A cloneable handle that controls this child.
    pub fn control(&self) -> &ChildControl {
        &self.control
    }

    /// Split into the control handle and the three pipes.
    pub fn into_parts(
        self,
    ) -> (ChildControl, Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        (self.control, self.stdin, self.stdout, self.stderr)
    }
}

impl Deref for OwnedChild {
    type Target = ChildControl;
    fn deref(&self) -> &ChildControl {
        &self.control
    }
}

impl DerefMut for OwnedChild {
    fn deref_mut(&mut self) -> &mut ChildControl {
        &mut self.control
    }
}

impl std::fmt::Debug for OwnedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedChild").field("pid", &self.control.pid()).finish_non_exhaustive()
    }
}

/// Cloneable control over an owned child: exit status, waiting and tree
/// termination. When the last clone is dropped while the tree still runs,
/// the tree is stopped in the background.
#[derive(Clone)]
pub struct ChildControl {
    shared: Arc<ControlShared>,
}

struct ControlShared {
    pid: Option<u32>,
    exit: watch::Receiver<Option<ExitInfo>>,
    commands: mpsc::UnboundedSender<DirectSignal>,
    group: Option<Arc<Group>>,
    stop_lock: tokio::sync::Mutex<()>,
}

#[derive(Clone, Copy, Debug)]
enum DirectSignal {
    Terminate,
    Kill,
}

impl std::fmt::Debug for ChildControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildControl")
            .field("pid", &self.pid())
            .field("exit", &self.exit_info())
            .finish()
    }
}

impl ChildControl {
    /// The OS process id.
    pub fn pid(&self) -> Option<u32> {
        self.shared.pid
    }

    /// Whether the child itself has exited (its tree may live on).
    pub fn has_exited(&self) -> bool {
        self.shared.exit.borrow().is_some()
    }

    /// How the child ended, once it has.
    pub fn exit_info(&self) -> Option<ExitInfo> {
        *self.shared.exit.borrow()
    }

    /// Wait for the child to exit.
    pub async fn wait(&self) -> ExitInfo {
        let mut exit = self.shared.exit.clone();
        if let Ok(info) = exit.wait_for(Option::is_some).await {
            return info.unwrap_or_default();
        }
        exit.borrow().unwrap_or_default()
    }

    /// Unix: whether this child's process group is still owned, that is, its
    /// members have not all ended. Always false on Windows.
    pub fn holds_process_group(&self) -> bool {
        self.shared.group.as_ref().is_some_and(|group| group.held())
    }

    /// Forcefully kill this process only (not its tree).
    pub fn start_kill(&self) {
        let _ = self.shared.commands.send(DirectSignal::Kill);
    }

    /// Terminate the whole tree and wait for it, with bounded escalation:
    /// Unix SIGTERM to the group, 500 ms grace, SIGKILL, 1 s; Windows
    /// `taskkill /T /F` (a second run joins a slow first one; the shim itself
    /// is only killed once every run failed).
    ///
    /// Concurrent calls are serialized and a finished stop is not repeated. A
    /// failed stop can be retried.
    pub async fn kill_tree(&self) -> Result<(), KillError> {
        let _guard = self.shared.stop_lock.lock().await;
        terminate(self, self.late_kill(), &Os::real(), true).await
    }

    /// Stop waiting for a short command without stopping it.
    ///
    /// A version or sign-in probe that misses its limit on a loaded PC is
    /// nearly always slow, not stuck: it answers a few seconds later and exits.
    /// The command now finishes by itself. One still running after `limit` is
    /// stuck: its tree is stopped then, with a single `taskkill` run.
    pub fn leave_running(&self, limit: Duration) {
        leave_running_with(Arc::new(self.clone()), limit, Os::real());
    }

    fn late_kill(&self) -> impl FnOnce() + Send + 'static {
        let control = self.clone();
        move || {
            if !control.has_exited() {
                let _ = control.shared.commands.send(DirectSignal::Terminate);
            }
        }
    }
}

/// [`ChildControl::kill_tree`] as a free function.
pub async fn kill_tree(child: &ChildControl) -> Result<(), KillError> {
    child.kill_tree().await
}

/// How long a short command that missed its time limit may go on by itself
/// before its tree is stopped after all.
pub const LEFT_RUNNING_LIMIT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Registries for the app's own exit.

static OPEN_GROUPS: LazyLock<Mutex<HashSet<i32>>> = LazyLock::new(Default::default);
static UNFINISHED: LazyLock<Mutex<HashMap<u64, u32>>> = LazyLock::new(Default::default);
static NEXT_REGISTRATION: AtomicU64 = AtomicU64::new(1);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// An owned child whose exit this process has not seen.
struct Registration(u64);

impl Registration {
    fn new(pid: Option<u32>) -> Self {
        let id = NEXT_REGISTRATION.fetch_add(1, Ordering::Relaxed);
        if let Some(pid) = pid {
            lock(&UNFINISHED).insert(id, pid);
        }
        Self(id)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&UNFINISHED).remove(&self.0);
    }
}

/// A POSIX process group this process created and has not retired.
pub(crate) struct Group {
    pgid: i32,
    held: AtomicBool,
}

impl Group {
    fn register(pgid: i32) -> Self {
        lock(&OPEN_GROUPS).insert(pgid);
        Self { pgid, held: AtomicBool::new(true) }
    }

    pub(crate) fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    /// Never signal this id again: the system may hand it out once empty.
    fn retire(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            lock(&OPEN_GROUPS).remove(&self.pgid);
        }
    }
}

/// Pids per taskkill run, well inside the Windows command-line limit.
#[cfg_attr(not(windows), allow(dead_code))]
const TASKKILL_PIDS_PER_RUN: usize = 200;
/// How long the exit may wait for taskkill; it has needed 30 s on a loaded PC.
#[cfg(windows)]
const EXIT_TASKKILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Stop every owned tree still running. Synchronous; call it from the app's
/// shutdown path (after the window closed, before `exit`).
///
/// A process that exits must not leave the trees it owns running: a launch
/// still starting, a read in flight or a stop not finished yet would otherwise
/// be left behind. Unix: SIGKILL to every owned group. Windows: one waited-for
/// `taskkill /T /F` per 200 pids, while the shims are still alive.
pub fn stop_unfinished_trees() {
    #[cfg(unix)]
    {
        let groups: Vec<i32> = lock(&OPEN_GROUPS).iter().copied().collect();
        for group in groups {
            // SAFETY: plain syscall; a negative pid names a group we own.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
    #[cfg(windows)]
    {
        let pids: Vec<u32> = lock(&UNFINISHED).values().copied().collect();
        for args in taskkill_batches(&pids) {
            run_taskkill_before_exit(&args);
        }
    }
}

/// `taskkill` argument lists for `pids`, at most 200 per run.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn taskkill_batches(pids: &[u32]) -> Vec<Vec<String>> {
    pids.chunks(TASKKILL_PIDS_PER_RUN)
        .map(|batch| {
            let mut args: Vec<String> =
                batch.iter().flat_map(|pid| ["/pid".to_string(), pid.to_string()]).collect();
            args.extend(["/T".to_string(), "/F".to_string()]);
            args
        })
        .collect()
}

#[cfg(windows)]
fn run_taskkill_before_exit(args: &[String]) {
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new("taskkill")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let Ok(mut child) = child else { return };
    let deadline = std::time::Instant::now() + EXIT_TASKKILL_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---------------------------------------------------------------------------
// The reaper: owns the tokio Child, publishes its exit, applies kill commands.

struct Reaper {
    pid: Option<u32>,
    exit: watch::Sender<Option<ExitInfo>>,
    commands: mpsc::UnboundedReceiver<DirectSignal>,
    group: Option<Arc<Group>>,
    keep_group: bool,
    registration: Registration,
}

/// How often a group kept after its leader's exit is checked for members.
const KEPT_GROUP_POLL: Duration = Duration::from_secs(2);

async fn reap(mut child: Child, mut reaper: Reaper) {
    let mut handle_alive = true;
    let mut drop_stop: Option<BoxFuture<'static, bool>> = None;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            command = reaper.commands.recv(), if handle_alive => match command {
                Some(signal) => direct_signal(&mut child, reaper.pid, signal),
                None => {
                    // Every handle is gone while the child runs: stop its tree.
                    handle_alive = false;
                    drop_stop = Some(stop_dropped_tree(reaper.pid, reaper.group.clone()));
                }
            },
            stopped = async { drop_stop.as_mut().expect("guarded").await }, if drop_stop.is_some() => {
                drop_stop = None;
                if !stopped {
                    let _ = child.start_kill();
                }
            }
        }
    };
    let info = status.map(ExitInfo::from).unwrap_or_default();
    reaper.exit.send_replace(Some(info));
    drop(reaper.registration);
    let Some(group) = reaper.group else { return };
    if !reaper.keep_group || !handle_alive {
        // The leader can exit before a background command. Its descendants
        // share its owned lifetime, and the group is retired before pid reuse.
        let _ = terminate_group(&group, &*Os::real().signals).await;
        return;
    }
    // Kept: retire the group once its last member is gone, or stop it once
    // nobody can reach it any more.
    loop {
        tokio::select! {
            _ = sleep(KEPT_GROUP_POLL) => {
                if !group.held() {
                    return;
                }
                match RealSignals.signal(group.pgid, 0) {
                    Err(ESRCH) => {
                        group.retire();
                        return;
                    }
                    // EPERM while the last member disappears: look again next time.
                    _ => continue,
                }
            }
            command = reaper.commands.recv() => {
                if command.is_none() {
                    let _ = terminate_group(&group, &*Os::real().signals).await;
                    return;
                }
            }
        }
    }
}

fn direct_signal(child: &mut Child, pid: Option<u32>, signal: DirectSignal) {
    if matches!(signal, DirectSignal::Kill) || cfg!(not(unix)) {
        let _ = child.start_kill();
        return;
    }
    #[cfg(unix)]
    if let (Ok(None), Some(pid)) = (child.try_wait(), pid) {
        // Not yet reaped, so the pid still names this child.
        // SAFETY: plain syscall.
        unsafe { libc::kill(pid as i32, SIGTERM) };
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Kill-on-drop. Resolves to whether the tree was stopped.
fn stop_dropped_tree(pid: Option<u32>, group: Option<Arc<Group>>) -> BoxFuture<'static, bool> {
    async move {
        if let Some(group) = group {
            return terminate_group(&group, &*Os::real().signals).await.is_ok();
        }
        if cfg!(windows)
            && let Some(pid) = pid {
                let run = RealTaskkill.launch(pid);
                return run.exit.await == Some(0);
            }
        false
    }
    .boxed()
}

// ---------------------------------------------------------------------------
// Termination, generic so the escalation is testable with fakes.

/// A process [`terminate`] can stop.
pub(crate) trait Killable: Send + Sync {
    fn pid(&self) -> Option<u32>;
    fn has_exited(&self) -> bool;
    /// Signal only this process: SIGTERM/SIGKILL, TerminateProcess on Windows.
    fn kill(&self, forceful: bool);
    fn wait_exit(&self) -> BoxFuture<'_, ()>;
    fn group(&self) -> Option<&Group> {
        None
    }
}

impl Killable for ChildControl {
    fn pid(&self) -> Option<u32> {
        self.shared.pid
    }
    fn has_exited(&self) -> bool {
        ChildControl::has_exited(self)
    }
    fn kill(&self, forceful: bool) {
        let signal = if forceful { DirectSignal::Kill } else { DirectSignal::Terminate };
        let _ = self.shared.commands.send(signal);
    }
    fn wait_exit(&self) -> BoxFuture<'_, ()> {
        async move {
            self.wait().await;
        }
        .boxed()
    }
    fn group(&self) -> Option<&Group> {
        self.shared.group.as_deref()
    }
}

/// Signals a process group: `kill(-pgid, signal)`, returning errno on failure.
pub(crate) trait GroupSignals: Send + Sync {
    fn signal(&self, pgid: i32, signal: i32) -> Result<(), i32>;
}

pub(crate) struct RealSignals;

impl GroupSignals for RealSignals {
    #[cfg(unix)]
    fn signal(&self, pgid: i32, signal: i32) -> Result<(), i32> {
        // SAFETY: plain syscall; pgid is a group this process created.
        if unsafe { libc::kill(-pgid, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(ESRCH))
        }
    }
    #[cfg(not(unix))]
    fn signal(&self, _pgid: i32, _signal: i32) -> Result<(), i32> {
        Err(ESRCH)
    }
}

/// One `taskkill /T /F` run. `exit` resolves with its exit code, or `None`
/// when it could not start; `release` lets it go on without being awaited.
pub(crate) struct TaskkillRun {
    pub(crate) exit: Shared<BoxFuture<'static, Option<i32>>>,
    pub(crate) release: Box<dyn Fn() + Send + Sync>,
}

pub(crate) trait TaskkillLauncher: Send + Sync {
    fn launch(&self, pid: u32) -> TaskkillRun;
}

pub(crate) struct RealTaskkill;

impl TaskkillLauncher for RealTaskkill {
    fn launch(&self, pid: u32) -> TaskkillRun {
        let mut command = Command::new("taskkill");
        command
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let exit = match command.spawn() {
            Ok(mut killer) => async move { killer.wait().await.ok().and_then(|s| s.code()) }.boxed(),
            Err(_) => futures_util::future::ready(None).boxed(),
        };
        TaskkillRun { exit: exit.shared(), release: Box::new(|| ()) }
    }
}

/// The operating-system hooks [`terminate`] uses.
#[derive(Clone)]
pub(crate) struct Os {
    pub(crate) windows: bool,
    pub(crate) taskkill: Arc<dyn TaskkillLauncher>,
    pub(crate) signals: Arc<dyn GroupSignals>,
}

impl Os {
    pub(crate) fn real() -> Self {
        Self { windows: cfg!(windows), taskkill: Arc::new(RealTaskkill), signals: Arc::new(RealSignals) }
    }
}

/// Terminate only a tree we own, then wait for bounded TERM/KILL escalation.
pub(crate) async fn terminate<K: Killable + ?Sized>(
    child: &K,
    late_kill: impl FnOnce() + Send + 'static,
    os: &Os,
    retry: bool,
) -> Result<(), KillError> {
    if let Some(group) = child.group().filter(|group| group.held()) {
        // Keep the group after its leader exits: children can still be alive.
        // Never derive a group from an arbitrary pid.
        return terminate_group(group, &*os.signals).await;
    }
    if child.has_exited() {
        return Ok(());
    }
    if os.windows
        && let Some(pid) = child.pid() {
            let outcome = stop_windows_tree(pid, Box::new(late_kill), &*os.taskkill, retry).await;
            // taskkill still owns this stop. Killing the shim now would orphan the
            // CLI it started, so the stop is left to the run that is still going.
            if outcome == TaskkillOutcome::Running {
                return Ok(());
            }
            if outcome == TaskkillOutcome::Stopped && exits_within(child, 500).await {
                return Ok(());
            }
        }
    // Unregistered children have no group ownership. Never signal a guessed
    // group, which could include the app or another task.
    child.kill(false);
    if child.pid().is_none() {
        return Ok(());
    }
    if exits_within(child, 500).await {
        return Ok(());
    }
    child.kill(true);
    if !exits_within(child, 1_000).await {
        return Err(KillError::DidNotExit);
    }
    Ok(())
}

async fn exits_within<K: Killable + ?Sized>(child: &K, ms: u64) -> bool {
    child.has_exited() || timeout(Duration::from_millis(ms), child.wait_exit()).await.is_ok()
}

async fn terminate_group(group: &Group, signals: &dyn GroupSignals) -> Result<(), KillError> {
    if !group.held() {
        return Ok(());
    }
    let pgid = group.pgid;
    if signal_group(pgid, SIGTERM, signals).await? && !wait_for_group_exit(pgid, 500, signals).await? {
        signal_group(pgid, SIGKILL, signals).await?;
        if !wait_for_group_exit(pgid, 1_000, signals).await?
            && !only_zombies_remain(pgid, signals).await
        {
            return Err(KillError::GroupDidNotStop);
        }
    }
    group.retire();
    Ok(())
}

fn errno_error(errno: i32) -> KillError {
    KillError::Signal(Arc::new(io::Error::from_raw_os_error(errno)))
}

async fn signal_group(pgid: i32, signal: i32, signals: &dyn GroupSignals) -> Result<bool, KillError> {
    match signals.signal(pgid, signal) {
        Ok(()) => Ok(true),
        Err(ESRCH) => Ok(false),
        // macOS can report EPERM while the last member is disappearing. A new
        // ESRCH probe, not EPERM itself, must confirm that it is gone.
        Err(EPERM) if wait_for_group_exit(pgid, 100, signals).await? => Ok(false),
        Err(errno) => Err(errno_error(errno)),
    }
}

async fn wait_for_group_exit(pgid: i32, ms: u64, signals: &dyn GroupSignals) -> Result<bool, KillError> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let denied = match signals.signal(pgid, 0) {
            Err(ESRCH) => return Ok(true),
            Ok(()) => None,
            Err(EPERM) => Some(EPERM),
            Err(errno) => return Err(errno_error(errno)),
        };
        if Instant::now() >= deadline {
            return match denied {
                Some(errno) => Err(errno_error(errno)),
                None => Ok(false),
            };
        }
        sleep(Duration::from_millis(25)).await;
    }
}

/// `kill(pgid, 0)` includes zombies, which cannot run code or hold files but
/// only their parent can reap. Check with `ps` instead of declaring a
/// surviving, possibly live group stopped.
async fn only_zombies_remain(pgid: i32, signals: &dyn GroupSignals) -> bool {
    // One -o per column: BSD ps takes everything after the first `=` as a header.
    let mut command = Command::new("ps");
    command
        .args(["-A", "-o", "pid=", "-o", "pgid=", "-o", "stat="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = match timeout(Duration::from_millis(500), command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let members: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let _pid = columns.next()?.parse::<i64>().ok()?;
            let group = columns.next()?.parse::<i32>().ok()?;
            let state = columns.next()?;
            (group == pgid).then_some(state)
        })
        .collect();
    if members.is_empty() {
        return matches!(signals.signal(pgid, 0), Err(ESRCH));
    }
    members.iter().all(|state| state.starts_with('Z'))
}

// taskkill usually needs half a second, but it has taken 30 s on a loaded PC.
// A second run starts when the first is slow or fails, and the caller stops
// waiting after the whole budget.
const TASKKILL_RETRY_AFTER: Duration = Duration::from_secs(5);
const TASKKILL_BUDGET: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskkillOutcome {
    /// A run exited cleanly.
    Stopped,
    /// Every run exited with an error and none is still running.
    Failed,
    /// The budget ran out with taskkill still busy.
    Running,
}

/// Stop a Windows process tree with `taskkill /T /F`, never by killing taskkill.
///
/// Every npm CLI starts as cmd.exe running a shim, so `pid` is the shim and the
/// real CLI is its child. Windows does not stop children with their parent,
/// and once the shim is gone `taskkill /T` cannot find the tree. A slow run
/// keeps going while a second one is tried. After the budget the runs are left
/// to finish on their own, and `on_late_failure` runs if every one then fails.
async fn stop_windows_tree(
    pid: u32,
    on_late_failure: Box<dyn FnOnce() + Send>,
    launcher: &dyn TaskkillLauncher,
    retry: bool,
) -> TaskkillOutcome {
    let started = Instant::now();
    let mut runs = vec![launcher.launch(pid)];
    if retry {
        if taskkill_outcome(&runs, Some(TASKKILL_RETRY_AFTER)).await == TaskkillOutcome::Stopped {
            return TaskkillOutcome::Stopped;
        }
        runs.push(launcher.launch(pid));
    }
    let remaining = TASKKILL_BUDGET.saturating_sub(started.elapsed());
    let outcome = taskkill_outcome(&runs, Some(remaining)).await;
    if outcome == TaskkillOutcome::Running {
        for run in &runs {
            (run.release)();
        }
        let exits: Vec<TaskkillRun> = runs
            .iter()
            .map(|run| TaskkillRun { exit: run.exit.clone(), release: Box::new(|| ()) })
            .collect();
        tokio::spawn(async move {
            if taskkill_outcome(&exits, None).await == TaskkillOutcome::Failed {
                on_late_failure();
            }
        });
    }
    outcome
}

/// Wait, up to `limit` when given, for any run to exit cleanly or for all to fail.
async fn taskkill_outcome(runs: &[TaskkillRun], limit: Option<Duration>) -> TaskkillOutcome {
    let total = runs.len();
    let wait = async {
        let mut pending: FuturesUnordered<_> = runs.iter().map(|run| run.exit.clone()).collect();
        let mut failed = 0;
        while let Some(code) = pending.next().await {
            if code == Some(0) {
                return TaskkillOutcome::Stopped;
            }
            failed += 1;
            if failed == total {
                return TaskkillOutcome::Failed;
            }
        }
        TaskkillOutcome::Failed
    };
    match limit {
        Some(limit) => timeout(limit, wait).await.unwrap_or(TaskkillOutcome::Running),
        None => wait.await,
    }
}

pub(crate) trait LeaveRunning: Killable + 'static {
    fn stop_lock(&self) -> Option<&tokio::sync::Mutex<()>> {
        None
    }
    fn late_kill_fn(self: &Arc<Self>) -> Box<dyn FnOnce() + Send> {
        let this = self.clone();
        Box::new(move || {
            if !this.has_exited() {
                this.kill(false);
            }
        })
    }
}

impl LeaveRunning for ChildControl {
    fn stop_lock(&self) -> Option<&tokio::sync::Mutex<()>> {
        Some(&self.shared.stop_lock)
    }
}

pub(crate) fn leave_running_with<K: LeaveRunning>(child: Arc<K>, limit: Duration, os: Os) {
    if child.has_exited() {
        return;
    }
    tokio::spawn(async move {
        tokio::select! {
            _ = child.wait_exit() => {}
            _ = sleep(limit) => {
                if child.has_exited() {
                    return;
                }
                let _guard = match child.stop_lock() {
                    Some(lock) => Some(lock.lock().await),
                    None => None,
                };
                let late = child.late_kill_fn();
                let _ = terminate(&*child, late, &os, false).await;
            }
        }
    });
}

#[cfg(all(test, unix))]
pub(crate) fn is_unfinished(child: &ChildControl) -> bool {
    child.pid().is_some_and(|pid| lock(&UNFINISHED).values().any(|p| *p == pid))
}

#[cfg(all(test, unix))]
pub(crate) fn group_is_open(pgid: i32) -> bool {
    lock(&OPEN_GROUPS).contains(&pgid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A process that only exits when told to, recording kills.
    struct Fake {
        pid: Option<u32>,
        exited: watch::Sender<bool>,
        kills: Mutex<Vec<bool>>,
        exits_on_kill: bool,
    }

    impl Fake {
        fn new(pid: Option<u32>, exits_on_kill: bool) -> Arc<Self> {
            Arc::new(Self { pid, exited: watch::channel(false).0, kills: Mutex::new(Vec::new()), exits_on_kill })
        }
        fn exit(&self) {
            self.exited.send_replace(true);
        }
        fn kill_count(&self) -> usize {
            lock(&self.kills).len()
        }
    }

    impl Killable for Fake {
        fn pid(&self) -> Option<u32> {
            self.pid
        }
        fn has_exited(&self) -> bool {
            *self.exited.borrow()
        }
        fn kill(&self, forceful: bool) {
            lock(&self.kills).push(forceful);
            if self.exits_on_kill {
                self.exit();
            }
        }
        fn wait_exit(&self) -> BoxFuture<'_, ()> {
            let mut rx = self.exited.subscribe();
            async move {
                let _ = rx.wait_for(|exited| *exited).await;
            }
            .boxed()
        }
    }

    impl LeaveRunning for Fake {}

    /// taskkill runs exiting after (delay ms, code), or never.
    struct Plan {
        steps: Vec<Option<(u64, i32)>>,
        child: Arc<Fake>,
        launches: AtomicUsize,
        released: Arc<Mutex<Vec<bool>>>,
    }

    impl TaskkillLauncher for Plan {
        fn launch(&self, _pid: u32) -> TaskkillRun {
            let index = self.launches.fetch_add(1, Ordering::SeqCst);
            lock(&self.released).push(false);
            let step = self.steps.get(index).copied().flatten();
            let child = self.child.clone();
            let exit = match step {
                None => futures_util::future::pending().boxed(),
                Some((delay, code)) => async move {
                    sleep(Duration::from_millis(delay)).await;
                    if code == 0 {
                        child.exit();
                    }
                    Some(code)
                }
                .boxed(),
            };
            let released = self.released.clone();
            TaskkillRun { exit: exit.shared(), release: Box::new(move || lock(&released)[index] = true) }
        }
    }

    fn windows_os(plan: Arc<Plan>) -> Os {
        Os { windows: true, taskkill: plan, signals: Arc::new(RealSignals) }
    }

    fn plan(child: &Arc<Fake>, steps: Vec<Option<(u64, i32)>>) -> Arc<Plan> {
        Arc::new(Plan { steps, child: child.clone(), launches: AtomicUsize::new(0), released: Default::default() })
    }

    fn noop() -> impl FnOnce() + Send + 'static {
        || ()
    }

    fn late(child: &Arc<Fake>) -> impl FnOnce() + Send + 'static {
        let child = child.clone();
        move || {
            if !child.has_exited() {
                child.kill(false);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stops_the_tree_with_one_taskkill_when_it_answers_in_time() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![Some((400, 0))]);
        terminate(&*child, late(&child), &windows_os(plan.clone()), true).await.unwrap();
        assert_eq!(plan.launches.load(Ordering::SeqCst), 1);
        assert_eq!(child.kill_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn never_kills_the_shim_while_a_slow_taskkill_still_walks_the_tree() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![Some((8_000, 0)), None]);
        let os = windows_os(plan.clone());
        let stop = tokio::spawn({
            let child = child.clone();
            async move { terminate(&*child, noop(), &os, true).await }
        });
        sleep(Duration::from_millis(4_999)).await;
        assert_eq!(plan.launches.load(Ordering::SeqCst), 1);
        sleep(Duration::from_millis(2)).await;
        // The first run is slow, not dead: a second one joins it.
        assert_eq!(plan.launches.load(Ordering::SeqCst), 2);
        stop.await.unwrap().unwrap();
        assert_eq!(child.kill_count(), 0);
        assert_eq!(*lock(&plan.released), [false, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn kills_the_shim_itself_only_after_every_taskkill_run_failed() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![Some((100, 1)), Some((100, 128))]);
        let started = Instant::now();
        terminate(&*child, late(&child), &windows_os(plan.clone()), true).await.unwrap();
        assert_eq!(plan.launches.load(Ordering::SeqCst), 2);
        assert_eq!(child.kill_count(), 1);
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_a_stuck_taskkill_to_finish_instead_of_orphaning_the_tree() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![None, None]);
        terminate(&*child, late(&child), &windows_os(plan.clone()), true).await.unwrap();
        assert_eq!(child.kill_count(), 0);
        assert_eq!(*lock(&plan.released), [true, true]);
    }

    #[tokio::test(start_paused = true)]
    async fn kills_the_shim_once_runs_that_outlived_the_budget_all_failed() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![Some((20_000, 1)), Some((21_000, 1))]);
        terminate(&*child, late(&child), &windows_os(plan), true).await.unwrap();
        assert_eq!(child.kill_count(), 0);
        sleep(Duration::from_secs(20)).await;
        assert_eq!(child.kill_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_a_command_that_missed_its_limit_to_finish() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![Some((400, 0))]);
        leave_running_with(child.clone(), Duration::from_secs(60), windows_os(plan.clone()));
        sleep(Duration::from_secs(30)).await;
        child.exit();
        sleep(Duration::from_secs(60)).await;
        assert_eq!(plan.launches.load(Ordering::SeqCst), 0);
        assert_eq!(child.kill_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_a_command_still_running_after_the_limit_with_one_taskkill_run() {
        let child = Fake::new(Some(4242), true);
        let plan = plan(&child, vec![None]);
        leave_running_with(child.clone(), Duration::from_secs(60), windows_os(plan.clone()));
        sleep(Duration::from_millis(59_999)).await;
        assert_eq!(plan.launches.load(Ordering::SeqCst), 0);
        sleep(Duration::from_millis(2)).await;
        assert_eq!(plan.launches.load(Ordering::SeqCst), 1);
        // No second run joins a slow one, and the shim is never killed under it.
        sleep(Duration::from_secs(30)).await;
        assert_eq!(plan.launches.load(Ordering::SeqCst), 1);
        assert_eq!(child.kill_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_an_unregistered_child_that_never_confirms_exit() {
        for windows in [false, true] {
            let child = Fake::new(Some(1), false);
            let os = if windows {
                windows_os(plan(&child, vec![Some((0, 128)), Some((0, 128))]))
            } else {
                Os { windows: false, taskkill: Arc::new(RealTaskkill), signals: Arc::new(RealSignals) }
            };
            let error = terminate(&*child, noop(), &os, true).await.unwrap_err();
            assert!(error.to_string().contains("did not exit"));
            assert_eq!(*lock(&child.kills), [false, true]);
            child.exit();
            terminate(&*child, noop(), &os, true).await.unwrap();
        }
    }

    #[tokio::test]
    async fn does_not_infer_a_process_group_from_an_unregistered_child() {
        let child = Fake::new(None, false);
        terminate(&*child, noop(), &Os::real(), true).await.unwrap();
        assert_eq!(child.kill_count(), 1);
    }

    #[test]
    fn batches_taskkill_pids_with_tree_and_force_flags() {
        let pids: Vec<u32> = (1..=450).collect();
        let batches = taskkill_batches(&pids);
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|args| args[args.len() - 2..] == ["/T", "/F"]));
        assert_eq!(&batches[0][..4], ["/pid", "1", "/pid", "2"]);
        assert_eq!(batches[2].len(), 50 * 2 + 2);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::path::{Path, PathBuf};

        fn heartbeat(file: &Path, ignore_term: bool) -> String {
            format!(
                "{}i=0; while :; do i=$((i+1)); echo $i > '{}'; sleep 0.03; done",
                if ignore_term { "trap '' TERM; " } else { "" },
                file.display()
            )
        }

        fn sh(script: &str, options: OwnedSpawnOptions) -> OwnedChild {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(script)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            spawn_owned(command, options).unwrap()
        }

        async fn wait_for_file(file: &Path) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !file.exists() {
                assert!(Instant::now() < deadline, "test child did not start");
                sleep(Duration::from_millis(20)).await;
            }
        }

        fn read(file: &Path) -> String {
            std::fs::read_to_string(file).unwrap_or_default()
        }

        async fn still(file: &Path) -> bool {
            let before = read(file);
            sleep(Duration::from_millis(300)).await;
            read(file) == before
        }

        fn temp() -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let leaf = dir.path().join("leaf");
            (dir, leaf)
        }

        #[tokio::test]
        async fn stops_a_live_parent_and_its_child() {
            let (_dir, leaf) = temp();
            let child = sh(&format!("({}) & wait", heartbeat(&leaf, false)), Default::default());
            wait_for_file(&leaf).await;
            child.kill_tree().await.unwrap();
            assert!(child.has_exited());
            assert!(still(&leaf).await);
        }

        #[tokio::test]
        async fn stops_grandchildren_after_their_leader_exits_and_leaves_another_group_alive() {
            let (_dir, leaf) = temp();
            let other_file = leaf.with_file_name("other");
            let child = sh(&format!("({}) & sleep 0.2; exit 0", heartbeat(&leaf, true)), Default::default());
            let other = sh(&heartbeat(&other_file, false), Default::default());
            wait_for_file(&leaf).await;
            wait_for_file(&other_file).await;
            child.wait().await;
            child.kill_tree().await.unwrap();
            assert!(still(&leaf).await);
            assert!(!still(&other_file).await);
            other.kill_tree().await.unwrap();
        }

        #[tokio::test]
        async fn keeps_a_group_after_its_leader_exits_when_asked() {
            let (_dir, leaf) = temp();
            let child = sh(
                &format!("({}) & sleep 0.2; exit 0", heartbeat(&leaf, false)),
                OwnedSpawnOptions { keep_group_after_exit: true },
            );
            child.wait().await;
            wait_for_file(&leaf).await;
            // The leader is gone; a server it started keeps running.
            assert!(!still(&leaf).await);
            assert!(child.holds_process_group());
            child.kill_tree().await.unwrap();
            assert!(still(&leaf).await);
            assert!(!child.holds_process_group());
        }

        #[tokio::test]
        async fn stops_the_tree_when_the_last_handle_is_dropped() {
            let (_dir, leaf) = temp();
            let child = sh(&format!("({}) & wait", heartbeat(&leaf, false)), Default::default());
            wait_for_file(&leaf).await;
            let pgid = child.pid().unwrap() as i32;
            drop(child);
            let deadline = Instant::now() + Duration::from_secs(5);
            while group_is_open(pgid) {
                assert!(Instant::now() < deadline, "the dropped tree kept running");
                sleep(Duration::from_millis(25)).await;
            }
            assert!(still(&leaf).await);
        }

        #[tokio::test]
        async fn names_only_the_children_whose_exit_it_has_not_seen() {
            let done = sh("exit 0", Default::default());
            let running = sh("sleep 30", Default::default());
            done.wait().await;
            assert!(!is_unfinished(&done));
            assert!(is_unfinished(&running));
            assert!(group_is_open(running.pid().unwrap() as i32));
            running.kill_tree().await.unwrap();
            assert!(!is_unfinished(&running));
        }

        #[tokio::test]
        async fn stops_the_groups_it_still_owns_at_exit() {
            let (_dir, leaf) = temp();
            let child = sh(&heartbeat(&leaf, true), Default::default());
            wait_for_file(&leaf).await;
            let pgid = child.pid().unwrap() as i32;
            assert!(group_is_open(pgid));
            // What stop_unfinished_trees does for each open group, for this one only:
            // other tests' children share the registry.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
            assert!(still(&leaf).await);
            child.kill_tree().await.unwrap();
        }

        /// Forwards probes to the real group but swallows real signals, or denies everything.
        struct Stubborn {
            pgid: i32,
            deny: bool,
        }

        impl GroupSignals for Stubborn {
            fn signal(&self, pgid: i32, signal: i32) -> Result<(), i32> {
                if pgid == self.pgid && self.deny {
                    return Err(EPERM);
                }
                if pgid == self.pgid && signal != 0 {
                    return Ok(());
                }
                RealSignals.signal(pgid, signal)
            }
        }

        #[tokio::test]
        async fn rejects_a_surviving_owned_group_and_permits_a_cleanup_retry() {
            let child = sh("sleep 30", Default::default());
            let pgid = child.pid().unwrap() as i32;
            let os = Os {
                windows: false,
                taskkill: Arc::new(RealTaskkill),
                signals: Arc::new(Stubborn { pgid, deny: false }),
            };
            let error = terminate(child.control(), noop(), &os, true).await.unwrap_err();
            assert!(error.to_string().contains("did not stop"));
            assert!(!child.has_exited());
            child.kill_tree().await.unwrap();
            assert!(child.wait().await.signal.is_some());
        }

        #[tokio::test]
        async fn does_not_treat_permission_denied_probes_as_a_stopped_group() {
            let child = sh("sleep 30", Default::default());
            let pgid = child.pid().unwrap() as i32;
            let os = Os {
                windows: false,
                taskkill: Arc::new(RealTaskkill),
                signals: Arc::new(Stubborn { pgid, deny: true }),
            };
            match terminate(child.control(), noop(), &os, true).await {
                Err(KillError::Signal(error)) => assert_eq!(error.raw_os_error(), Some(EPERM)),
                other => panic!("expected EPERM, got {other:?}"),
            }
            child.kill_tree().await.unwrap();
        }
    }
}
