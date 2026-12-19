//! Port of `history-refresh-schedule.ts`: when the next provider-history refresh runs.
//!
//! A refresh that finds a change keeps the 15 s cadence; one that finds nothing
//! doubles the wait, up to 2 min. Client activity brings it back to 15 s.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The cadence while saved sessions keep changing or a client is active.
pub const HISTORY_REFRESH_MIN: Duration = Duration::from_millis(15_000);
/// The slowest cadence, reached after a few refreshes that found nothing new.
pub const HISTORY_REFRESH_MAX: Duration = Duration::from_millis(120_000);

#[derive(Debug)]
struct State {
    delay: Duration,
    due_at: Option<Instant>,
    running: bool,
    /// Set by activity during a refresh, so the refresh that ends does not slow down.
    active_during_run: bool,
    stopped: bool,
}

struct Inner {
    state: Mutex<State>,
    wake: Notify,
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Drives `refresh` (which resolves whether anything changed; map a failure to
/// `false`) on its own tokio task.
pub struct HistoryRefreshSchedule {
    inner: Arc<Inner>,
    refresh: Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl HistoryRefreshSchedule {
    pub fn new<F, Fut>(refresh: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    delay: HISTORY_REFRESH_MIN,
                    due_at: None,
                    running: false,
                    active_during_run: false,
                    stopped: true,
                }),
                wake: Notify::new(),
            }),
            refresh: Arc::new(move || Box::pin(refresh())),
            task: Mutex::new(None),
        }
    }

    /// The first refresh runs one minimum interval from now. Needs a tokio runtime.
    pub fn start(&self) {
        {
            let mut state = self.inner.state();
            if !state.stopped {
                return;
            }
            state.stopped = false;
            state.delay = HISTORY_REFRESH_MIN;
            state.due_at = Some(Instant::now() + HISTORY_REFRESH_MIN);
        }
        let inner = self.inner.clone();
        let refresh = self.refresh.clone();
        let task = tokio::spawn(run(inner, refresh));
        if let Some(previous) = self.task.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).replace(task) {
            previous.abort();
        }
    }

    /// A client is using the app: refresh at the fast cadence again.
    pub fn activity(&self) {
        let mut state = self.inner.state();
        if state.stopped {
            return;
        }
        state.delay = HISTORY_REFRESH_MIN;
        // A refresh under way schedules the next one at the fast cadence when it ends.
        if state.running {
            state.active_during_run = true;
            return;
        }
        let soon = Instant::now() + HISTORY_REFRESH_MIN;
        if state.due_at.is_some_and(|due| due <= soon) {
            return;
        }
        state.due_at = Some(soon);
        drop(state);
        self.inner.wake.notify_one();
    }

    pub fn stop(&self) {
        {
            let mut state = self.inner.state();
            state.stopped = true;
            state.due_at = None;
        }
        if let Some(task) = self.task.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            task.abort();
        }
    }

    /// The wait before the next refresh, for tests and diagnostics.
    pub fn delay(&self) -> Duration {
        self.inner.state().delay
    }
}

impl Drop for HistoryRefreshSchedule {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::type_complexity)]
async fn run(
    inner: Arc<Inner>,
    refresh: Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>,
) {
    loop {
        let due = {
            let state = inner.state();
            if state.stopped {
                return;
            }
            state.due_at
        };
        match due {
            Some(due) => {
                tokio::select! {
                    _ = tokio::time::sleep_until(due) => {}
                    _ = inner.wake.notified() => continue,
                }
            }
            None => {
                inner.wake.notified().await;
                continue;
            }
        }
        {
            let mut state = inner.state();
            if state.stopped {
                return;
            }
            // Activity moved the deadline while this one was armed.
            if state.due_at != due {
                continue;
            }
            state.due_at = None;
            state.running = true;
            state.active_during_run = false;
        }
        let changed = refresh().await;
        let mut state = inner.state();
        state.running = false;
        if state.stopped {
            return;
        }
        state.delay = if changed || state.active_during_run {
            HISTORY_REFRESH_MIN
        } else {
            (state.delay * 2).min(HISTORY_REFRESH_MAX)
        };
        state.due_at = Some(Instant::now() + state.delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Harness {
        schedule: HistoryRefreshSchedule,
        calls: Arc<AtomicUsize>,
        changes: Arc<Mutex<VecDeque<bool>>>,
    }

    fn harness() -> Harness {
        let calls = Arc::new(AtomicUsize::new(0));
        let changes = Arc::new(Mutex::new(VecDeque::new()));
        let (counter, queue) = (calls.clone(), changes.clone());
        let schedule = HistoryRefreshSchedule::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let changed = queue.lock().unwrap().pop_front().unwrap_or(false);
            async move { changed }
        });
        Harness { schedule, calls, changes }
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    impl Harness {
        async fn runs_in(&self, ms: u64) -> usize {
            settle().await;
            let before = self.calls.load(Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(ms)).await;
            settle().await;
            self.calls.load(Ordering::SeqCst) - before
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slows_from_15_s_to_2_min_while_nothing_changes() {
        let h = harness();
        h.schedule.start();
        let mut waits = Vec::new();
        for _ in 0..6 {
            let delay = h.schedule.delay().as_millis() as u64;
            waits.push(delay);
            assert_eq!(h.runs_in(delay - 1).await, 0);
            assert_eq!(h.runs_in(1).await, 1);
        }
        assert_eq!(waits, vec![15_000, 30_000, 60_000, 120_000, 120_000, 120_000]);
        assert_eq!(h.schedule.delay(), HISTORY_REFRESH_MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_fast_cadence_after_a_refresh_that_found_a_change() {
        let h = harness();
        h.schedule.start();
        h.runs_in(15_000).await;
        assert_eq!(h.schedule.delay(), Duration::from_millis(30_000));
        h.changes.lock().unwrap().push_back(true);
        h.runs_in(30_000).await;
        assert_eq!(h.schedule.delay(), HISTORY_REFRESH_MIN);
        assert_eq!(h.runs_in(15_000).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn comes_back_to_15_s_when_a_client_becomes_active() {
        let h = harness();
        h.schedule.start();
        for _ in 0..4 {
            let delay = h.schedule.delay().as_millis() as u64;
            h.runs_in(delay).await;
        }
        assert_eq!(h.schedule.delay(), HISTORY_REFRESH_MAX);
        h.runs_in(10_000).await;
        h.schedule.activity();
        assert_eq!(h.runs_in(14_999).await, 0);
        assert_eq!(h.runs_in(1).await, 1);
        // Activity does not postpone a refresh that is already due sooner.
        h.runs_in(20_000).await;
        h.schedule.activity();
        assert_eq!(h.runs_in(10_000).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn runs_nothing_after_stop_even_when_a_client_asks() {
        let h = harness();
        h.schedule.start();
        h.schedule.stop();
        h.schedule.activity();
        assert_eq!(h.runs_in(240_000).await, 0);
    }
}
