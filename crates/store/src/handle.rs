//! [`StoreHandle`]: the store on a dedicated writer thread, for async callers.
//!
//! Every call runs on one OS thread that owns the connection, like the TS
//! server's single event loop. Consecutive appends waiting in the queue are
//! committed in one transaction (each in its own savepoint, so one failing
//! append does not take the others with it); timed maintenance (deferred replay
//! writes) and bounded delete batches run between requests.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use egoista_contracts::DomainEvent;
use tokio::sync::{mpsc, oneshot};

use crate::error::{Result, StoreError};
use crate::store::{SerializedEventAppend, Store};

/// Appends folded into one transaction at most.
const MAX_APPEND_BATCH: usize = 256;
const QUEUE_DEPTH: usize = 1_024;

type Job = Box<dyn FnOnce(&mut Store) + Send>;

enum Command {
    Call(Job),
    Append { thread_id: String, event: Box<DomainEvent>, reply: oneshot::Sender<Result<SerializedEventAppend>> },
    Close(oneshot::Sender<Result<()>>),
}

/// Cheap to clone; the store closes when [`StoreHandle::close`] runs or the last
/// handle is dropped.
#[derive(Clone)]
pub struct StoreHandle {
    sender: mpsc::Sender<Command>,
    location: Arc<PathBuf>,
}

impl std::fmt::Debug for StoreHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreHandle").field("location", &self.location).finish()
    }
}

impl StoreHandle {
    /// Opens the store on its writer thread and waits for the open to finish.
    pub async fn open(location: impl Into<PathBuf>) -> Result<Self> {
        let location = location.into();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (sender, receiver) = mpsc::channel(QUEUE_DEPTH);
        let path = location.clone();
        std::thread::Builder::new()
            .name("egoista-store".into())
            .spawn(move || match Store::open(&path) {
                Ok(store) => {
                    let _ = ready_tx.send(Ok(()));
                    run(store, receiver);
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            })?;
        ready_rx.await.map_err(|_| StoreError::Closed)??;
        Ok(Self { sender, location: Arc::new(location) })
    }

    /// Runs `action` on the writer thread.
    pub async fn call<T, F>(&self, action: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
    {
        let (reply, response) = oneshot::channel();
        let job: Job = Box::new(move |store| {
            let _ = reply.send(action(store));
        });
        self.sender.send(Command::Call(job)).await.map_err(|_| StoreError::Closed)?;
        response.await.map_err(|_| StoreError::Closed)?
    }

    /// Appends one event; appends queued together commit in one transaction.
    pub async fn append(&self, thread_id: impl Into<String>, event: DomainEvent) -> Result<SerializedEventAppend> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(Command::Append { thread_id: thread_id.into(), event: Box::new(event), reply })
            .await
            .map_err(|_| StoreError::Closed)?;
        response.await.map_err(|_| StoreError::Closed)?
    }

    /// Writes waiting replays and the index watermark, then closes the database.
    pub async fn close(&self) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.sender.send(Command::Close(reply)).await.map_err(|_| StoreError::Closed)?;
        response.await.map_err(|_| StoreError::Closed)?
    }

    pub fn location(&self) -> &std::path::Path {
        &self.location
    }
}

fn run(mut store: Store, mut receiver: mpsc::Receiver<Command>) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "[store] could not start the writer loop");
            return;
        }
    };
    let mut carried: Option<Command> = None;
    loop {
        let command = match carried.take() {
            Some(command) => Some(command),
            None => {
                // Background work runs only while nothing waits.
                if let Ok(command) = receiver.try_recv() {
                    Some(command)
                } else if store.has_thread_delete_work() {
                    if let Err(error) = store.run_thread_delete_turn() {
                        tracing::warn!(%error, "[store] removing deleted chats failed; will retry");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                } else {
                    let deadline = store.next_maintenance_at().map(tokio::time::Instant::from_std);
                    runtime.block_on(async {
                        match deadline {
                            Some(deadline) => tokio::select! {
                                command = receiver.recv() => command.map(Some),
                                _ = tokio::time::sleep_until(deadline) => Some(None),
                            },
                            None => receiver.recv().await.map(Some),
                        }
                    })
                    .unwrap_or_else(|| Some(Command::Close(oneshot::channel().0)))
                }
            }
        };
        store.run_maintenance(std::time::Instant::now());
        let Some(command) = command else { continue };
        match command {
            Command::Call(job) => job(&mut store),
            Command::Append { thread_id, event, reply } => {
                let mut batch = vec![(thread_id, event, reply)];
                while batch.len() < MAX_APPEND_BATCH {
                    match receiver.try_recv() {
                        Ok(Command::Append { thread_id, event, reply }) => batch.push((thread_id, event, reply)),
                        Ok(other) => {
                            carried = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                append_batch(&mut store, batch);
            }
            Command::Close(reply) => {
                let _ = reply.send(store.close());
                return;
            }
        }
    }
}

type PendingAppend = (String, Box<DomainEvent>, oneshot::Sender<Result<SerializedEventAppend>>);

fn append_batch(store: &mut Store, batch: Vec<PendingAppend>) {
    if batch.len() == 1 {
        let (thread_id, event, reply) = batch.into_iter().next().expect("one append");
        let _ = reply.send(store.append_with_serialized_event(&thread_id, &event));
        return;
    }
    // One commit for the whole window; each append nests as a savepoint.
    if store.connection().execute_batch("BEGIN IMMEDIATE").is_err() {
        for (thread_id, event, reply) in batch {
            let _ = reply.send(store.append_with_serialized_event(&thread_id, &event));
        }
        return;
    }
    let results: Vec<Result<SerializedEventAppend>> =
        batch.iter().map(|(thread_id, event, _)| store.append_with_serialized_event(thread_id, event)).collect();
    match store.connection().execute_batch("COMMIT") {
        Ok(()) => {
            for ((_, _, reply), result) in batch.into_iter().zip(results) {
                let _ = reply.send(result);
            }
        }
        Err(error) => {
            let _ = store.connection().execute_batch("ROLLBACK");
            store.forget_uncommitted_writes();
            let message = error.to_string();
            for (_, _, reply) in batch {
                let _ = reply.send(Err(StoreError::Other(message.clone())));
            }
        }
    }
}
