//! Port of `recorded-delta-buffer.ts`: coalesce adjacent provider text deltas
//! before they reach SQLite and the WebSocket.
//!
//! The buffer owns no timer and no clock: the owner passes `now`, sleeps until
//! [`RecordedDeltaBuffer::deadline`] (a `tokio::time::sleep_until` in the server
//! loop) and then calls [`RecordedDeltaBuffer::on_timer`]. One deadline is shared
//! by every streaming thread, as the TS version shared one `setTimeout`.

use std::time::{Duration, Instant};

use egoista_contracts::DomainEvent;

const DEFAULT_DELAY: Duration = Duration::from_millis(4);
const DEFAULT_MAXIMUM_TEXT_LENGTH: usize = 64 * 1024;
const DEFAULT_MAXIMUM_EVENT_COUNT: usize = 256;
const RETRY_DELAY: Duration = Duration::from_millis(1_000);

/// One coalesced `item.delta` and the thread it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedDelta {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub text_delta: String,
}

impl RecordedDelta {
    pub fn event(&self) -> DomainEvent {
        DomainEvent::ItemDelta {
            item_id: self.item_id.clone(),
            text_delta: self.text_delta.clone(),
            turn_id: self.turn_id.clone(),
        }
    }
}

/// Where flushed deltas go. A batch must commit atomically: a failed batch stays
/// buffered for retry.
pub trait DeltaSink {
    type Error: std::fmt::Display;
    fn commit(&mut self, delta: &RecordedDelta) -> Result<(), Self::Error>;
    /// `None` when the sink has no batch commit; deltas then go one by one.
    fn commit_batch(&mut self, _records: &[RecordedDelta]) -> Option<Result<(), Self::Error>> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RecordedDeltaBufferOptions {
    pub delay: Duration,
    pub maximum_text_length: usize,
    pub maximum_event_count: usize,
}

impl Default for RecordedDeltaBufferOptions {
    fn default() -> Self {
        Self {
            delay: DEFAULT_DELAY,
            maximum_text_length: DEFAULT_MAXIMUM_TEXT_LENGTH,
            maximum_event_count: DEFAULT_MAXIMUM_EVENT_COUNT,
        }
    }
}

#[derive(Debug)]
struct PendingDelta {
    delta: RecordedDelta,
    event_count: usize,
}

#[derive(Debug, Default)]
pub struct RecordedDeltaBuffer {
    /// In first-pushed order; a handful of concurrently streaming threads.
    pending: Vec<PendingDelta>,
    deadline: Option<Instant>,
    options: RecordedDeltaBufferOptions,
}

impl RecordedDeltaBuffer {
    pub fn new(options: RecordedDeltaBufferOptions) -> Self {
        Self { pending: Vec::new(), deadline: None, options }
    }

    /// When the owner must call [`Self::on_timer`]; `None` when nothing waits.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn position(&self, thread_id: &str) -> Option<usize> {
        self.pending.iter().position(|pending| pending.delta.thread_id == thread_id)
    }

    /// Buffer one provider fragment. Flushes this thread's earlier item first, and
    /// the item itself once it reaches a safety bound.
    pub fn push<S: DeltaSink>(
        &mut self,
        sink: &mut S,
        thread_id: &str,
        turn_id: &str,
        item_id: &str,
        text_delta: &str,
        now: Instant,
    ) -> Result<(), S::Error> {
        let mut index = self.position(thread_id);
        if let Some(found) = index {
            let pending = &self.pending[found].delta;
            if pending.turn_id != turn_id || pending.item_id != item_id {
                self.flush(sink, thread_id)?;
                index = None;
            }
        }
        let index = match index {
            Some(found) => {
                let pending = &mut self.pending[found];
                pending.delta.text_delta.push_str(text_delta);
                pending.event_count += 1;
                found
            }
            None => {
                self.pending.push(PendingDelta {
                    delta: RecordedDelta {
                        thread_id: thread_id.to_owned(),
                        turn_id: turn_id.to_owned(),
                        item_id: item_id.to_owned(),
                        text_delta: text_delta.to_owned(),
                    },
                    event_count: 1,
                });
                self.schedule(now, self.options.delay);
                self.pending.len() - 1
            }
        };
        let pending = &self.pending[index];
        if pending.delta.text_delta.len() >= self.options.maximum_text_length
            || pending.event_count >= self.options.maximum_event_count
        {
            self.flush(sink, thread_id)?;
        }
        Ok(())
    }

    /// Commit one thread's pending text. On failure it stays buffered.
    pub fn flush<S: DeltaSink>(&mut self, sink: &mut S, thread_id: &str) -> Result<(), S::Error> {
        let Some(index) = self.position(thread_id) else { return Ok(()) };
        sink.commit(&self.pending[index].delta)?;
        self.pending.remove(index);
        if self.pending.is_empty() {
            self.deadline = None;
        }
        Ok(())
    }

    /// Commit everything now; a failure keeps what did not commit and retries in 1 s.
    pub fn flush_all<S: DeltaSink>(&mut self, sink: &mut S, now: Instant) -> Result<(), S::Error> {
        self.deadline = None;
        let result = self.commit_pending(sink);
        if result.is_err() {
            self.schedule(now, RETRY_DELAY);
        }
        result
    }

    /// The shared window elapsed. A failure is logged and retried in 1 s.
    pub fn on_timer<S: DeltaSink>(&mut self, sink: &mut S, now: Instant) {
        if self.deadline.is_none_or(|deadline| deadline > now) {
            return;
        }
        self.deadline = None;
        if let Err(error) = self.commit_pending(sink) {
            tracing::error!(%error, "Could not save streamed text; buffered changes will be retried.");
            self.schedule(now, RETRY_DELAY);
        }
    }

    pub fn discard(&mut self, thread_id: &str) {
        let Some(index) = self.position(thread_id) else { return };
        self.pending.remove(index);
        if self.pending.is_empty() {
            self.deadline = None;
        }
    }

    pub fn discard_all(&mut self) {
        self.pending.clear();
        self.deadline = None;
    }

    fn schedule(&mut self, now: Instant, delay: Duration) {
        if self.deadline.is_none() {
            self.deadline = Some(now + delay);
        }
    }

    fn commit_pending<S: DeltaSink>(&mut self, sink: &mut S) -> Result<(), S::Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.pending.len() > 1 {
            let records: Vec<RecordedDelta> = self.pending.iter().map(|pending| pending.delta.clone()).collect();
            if let Some(result) = sink.commit_batch(&records) {
                result?;
                self.pending.clear();
                return Ok(());
            }
        }
        while let Some(first) = self.pending.first() {
            sink.commit(&first.delta)?;
            self.pending.remove(0);
        }
        self.deadline = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Sink {
        committed: Vec<RecordedDelta>,
        batches: Vec<Vec<RecordedDelta>>,
        batch: bool,
        fail_commits: usize,
        fail_batches: usize,
        fail_thread: Option<String>,
    }

    impl DeltaSink for Sink {
        type Error = String;
        fn commit(&mut self, delta: &RecordedDelta) -> Result<(), String> {
            if self.fail_commits > 0 {
                self.fail_commits -= 1;
                return Err("database is full".into());
            }
            if self.fail_thread.as_deref() == Some(delta.thread_id.as_str()) {
                return Err("database is locked".into());
            }
            self.committed.push(delta.clone());
            Ok(())
        }
        fn commit_batch(&mut self, records: &[RecordedDelta]) -> Option<Result<(), String>> {
            if !self.batch {
                return None;
            }
            self.batches.push(records.to_vec());
            if self.fail_batches > 0 {
                self.fail_batches -= 1;
                return Some(Err("database is locked".into()));
            }
            Some(Ok(()))
        }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn push(buffer: &mut RecordedDeltaBuffer, sink: &mut Sink, thread: &str, text: &str, item: &str, now: Instant) {
        buffer.push(sink, thread, "turn-1", item, text, now).unwrap();
    }

    #[test]
    fn flushes_one_exact_delta_after_the_short_interactive_delay() {
        let start = Instant::now();
        let mut sink = Sink::default();
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "thread-1", "Hello ", "item-1", start);
        push(&mut buffer, &mut sink, "thread-1", "world", "item-1", start);
        buffer.on_timer(&mut sink, start + ms(3));
        assert!(sink.committed.is_empty());
        buffer.on_timer(&mut sink, start + ms(4));
        assert_eq!(sink.committed.len(), 1);
        assert_eq!(sink.committed[0].text_delta, "Hello world");
        assert_eq!(buffer.deadline(), None);
    }

    #[test]
    fn preserves_item_order_and_flushes_at_both_safety_bounds() {
        let now = Instant::now();
        let mut sink = Sink::default();
        let mut buffer = RecordedDeltaBuffer::new(RecordedDeltaBufferOptions {
            delay: ms(60_000),
            maximum_text_length: 4,
            maximum_event_count: 3,
        });
        for (text, item) in [("a", "item-1"), ("b", "item-2"), ("12", "item-2"), ("3", "item-2"), ("x", "item-3"), ("y", "item-3"), ("z", "item-3")] {
            push(&mut buffer, &mut sink, "thread-1", text, item, now);
        }
        let texts: Vec<_> = sink.committed.iter().map(|delta| (delta.text_delta.as_str(), delta.item_id.as_str())).collect();
        assert_eq!(texts, vec![("a", "item-1"), ("b123", "item-2"), ("xyz", "item-3")]);
    }

    #[test]
    fn flushes_or_discards_each_thread_independently() {
        let now = Instant::now();
        let mut sink = Sink::default();
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "thread-1", "kept", "item-1", now);
        push(&mut buffer, &mut sink, "thread-2", "discarded", "item-1", now);
        buffer.discard("thread-2");
        buffer.flush_all(&mut sink, now).unwrap();
        assert_eq!(sink.committed.len(), 1);
        assert_eq!(sink.committed[0].thread_id, "thread-1");
    }

    #[test]
    fn shares_one_deadline_and_lets_a_later_thread_join_the_window() {
        let start = Instant::now();
        let mut sink = Sink::default();
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "thread-1", "one", "item-1", start);
        push(&mut buffer, &mut sink, "thread-2", "two", "item-1", start + ms(3));
        assert_eq!(buffer.deadline(), Some(start + ms(4)));
        buffer.on_timer(&mut sink, start + ms(4));
        let threads: Vec<_> = sink.committed.iter().map(|delta| delta.thread_id.as_str()).collect();
        assert_eq!(threads, vec!["thread-1", "thread-2"]);
        assert_eq!(buffer.deadline(), None);
    }

    #[test]
    fn commits_a_many_thread_window_as_one_ordered_batch_and_one_thread_without() {
        let now = Instant::now();
        let mut sink = Sink { batch: true, ..Sink::default() };
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "thread-1", "one", "item-1", now);
        push(&mut buffer, &mut sink, "thread-2", "two", "item-1", now);
        buffer.on_timer(&mut sink, now + ms(4));
        assert!(sink.committed.is_empty());
        assert_eq!(sink.batches.len(), 1);
        assert_eq!(sink.batches[0].iter().map(|d| d.text_delta.as_str()).collect::<Vec<_>>(), vec!["one", "two"]);
        push(&mut buffer, &mut sink, "thread-1", "solo", "item-1", now);
        buffer.on_timer(&mut sink, now + ms(8));
        assert_eq!(sink.batches.len(), 1);
        assert_eq!(sink.committed.len(), 1);
    }

    #[test]
    fn retries_a_timer_failure_with_the_buffered_text() {
        let start = Instant::now();
        let mut sink = Sink { fail_commits: 1, ..Sink::default() };
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "thread-1", "one", "item-1", start);
        buffer.on_timer(&mut sink, start + ms(4));
        assert!(sink.committed.is_empty());
        push(&mut buffer, &mut sink, "thread-1", " two", "item-1", start + ms(4));
        assert_eq!(buffer.deadline(), Some(start + ms(1_004)));
        buffer.on_timer(&mut sink, start + ms(1_004));
        assert_eq!(sink.committed[0].text_delta, "one two");
        assert_eq!(buffer.deadline(), None);
    }

    #[test]
    fn retains_an_atomic_failed_batch_for_an_explicit_retry() {
        let now = Instant::now();
        let mut sink = Sink { batch: true, fail_batches: 1, ..Sink::default() };
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "one", "one", "item-1", now);
        push(&mut buffer, &mut sink, "two", "two", "item-1", now);
        assert_eq!(buffer.flush_all(&mut sink, now).unwrap_err(), "database is locked");
        buffer.flush_all(&mut sink, now).unwrap();
        assert_eq!(sink.batches.len(), 2);
        assert_eq!(sink.batches[0], sink.batches[1]);
    }

    #[test]
    fn does_not_repeat_earlier_successes_when_a_sequential_flush_fails() {
        let now = Instant::now();
        let mut sink = Sink { fail_thread: Some("two".into()), ..Sink::default() };
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "one", "one", "item-1", now);
        push(&mut buffer, &mut sink, "two", "two", "item-1", now);
        assert!(buffer.flush_all(&mut sink, now).is_err());
        sink.fail_thread = None;
        buffer.flush_all(&mut sink, now).unwrap();
        let saved: Vec<_> = sink.committed.iter().map(|delta| delta.thread_id.as_str()).collect();
        assert_eq!(saved, vec!["one", "two"]);
    }

    #[test]
    fn keeps_an_individual_failed_flush_until_it_succeeds() {
        let now = Instant::now();
        let mut sink = Sink { fail_commits: 1, ..Sink::default() };
        let mut buffer = RecordedDeltaBuffer::default();
        push(&mut buffer, &mut sink, "one", "one", "item-1", now);
        assert!(buffer.flush(&mut sink, "one").is_err());
        buffer.flush(&mut sink, "one").unwrap();
        assert_eq!(sink.committed.len(), 1);
        assert_eq!(sink.committed[0].text_delta, "one");
    }
}
