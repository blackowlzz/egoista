//! Discovery of the local usage history files a provider CLI keeps.
//!
//! The adapter owns the CLI home, its environment variable and the file
//! layout; the server only fingerprints (size and mtime) and parses the files
//! it is handed.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures_util::future::BoxFuture;

use crate::usage_log::{UsageCheckpoint, UsageLogError, UsageLogRead};

/// Reads every entry of one file.
pub type UsageReader<E> = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Result<Vec<E>, UsageLogError>> + Send + Sync>;

/// Reads on from an earlier read's checkpoint, for logs that are only ever appended to.
pub type UsageLogReader<E> = Arc<
    dyn Fn(PathBuf, Option<UsageCheckpoint>) -> BoxFuture<'static, Result<UsageLogRead<E>, UsageLogError>>
        + Send
        + Sync,
>;

/// One local history file an adapter can parse. Size and mtime are the
/// fingerprint the server compares to skip files that did not change.
pub struct UsageArchiveFile<E> {
    /// The file.
    pub path: PathBuf,
    /// Latest modification time (of the file and its companions), in ms since the epoch.
    pub mtime_ms: f64,
    /// Combined size of the file and its companions.
    pub size: u64,
    /// Reads the whole file.
    pub read: UsageReader<E>,
    /// Reads on from a checkpoint, when the format allows it.
    pub read_from: Option<UsageLogReader<E>>,
}

impl<E> Clone for UsageArchiveFile<E> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            mtime_ms: self.mtime_ms,
            size: self.size,
            read: self.read.clone(),
            read_from: self.read_from.clone(),
        }
    }
}

impl<E> fmt::Debug for UsageArchiveFile<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageArchiveFile")
            .field("path", &self.path)
            .field("mtime_ms", &self.mtime_ms)
            .field("size", &self.size)
            .field("read_from", &self.read_from.is_some())
            .finish()
    }
}

/// What a provider's archive location holds.
pub struct UsageArchive<E> {
    /// Whether the archive exists in the expected shape.
    pub available: bool,
    /// Its files.
    pub files: Vec<UsageArchiveFile<E>>,
}

impl<E> UsageArchive<E> {
    /// No archive at the location.
    pub fn unavailable() -> Self {
        Self { available: false, files: Vec::new() }
    }
}

impl<E> fmt::Debug for UsageArchive<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageArchive").field("available", &self.available).field("files", &self.files).finish()
    }
}

/// Where a provider keeps its local usage history and how to list it.
pub trait UsageHistorySource<E>: Send + Sync {
    /// The provider id.
    fn provider(&self) -> &str;
    /// A human-readable name.
    fn label(&self) -> &str;
    /// The archive location inside a CLI home, or inside the CLI's own default home.
    fn root(&self, home: Option<&Path>) -> PathBuf;
    /// Lists the archive at `root`. A missing archive fails or reports unavailable.
    fn discover(&self, root: PathBuf) -> BoxFuture<'static, io::Result<UsageArchive<E>>>;
}

/// Every non-empty `.jsonl` file below a directory, for per-session logs.
/// A missing root is an error; a file in its place is an unavailable archive.
pub async fn discover_jsonl_archive<E>(
    root: &Path,
    read: UsageReader<E>,
    read_from: Option<UsageLogReader<E>>,
) -> io::Result<UsageArchive<E>> {
    if !tokio::fs::metadata(root).await?.is_dir() {
        return Ok(UsageArchive::unavailable());
    }
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&directory).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(kind) = entry.file_type().await else { continue };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() || !entry.file_name().to_string_lossy().ends_with(".jsonl") {
                continue;
            }
            // A session can disappear between listing and stat during cleanup.
            if let Ok(Some(mut file)) = usage_archive_file(&path, read.clone(), &[], false).await {
                file.read_from = read_from.clone();
                files.push(file);
            }
        }
    }
    Ok(UsageArchive { available: true, files })
}

/// One log file; an empty file counts as no archive, a missing one is an error.
pub async fn discover_file_archive<E>(
    path: &Path,
    read: UsageReader<E>,
    read_from: Option<UsageLogReader<E>>,
) -> io::Result<UsageArchive<E>> {
    match usage_archive_file(path, read, &[], false).await? {
        None => Ok(UsageArchive::unavailable()),
        Some(mut file) => {
            file.read_from = read_from;
            Ok(UsageArchive { available: true, files: vec![file] })
        }
    }
}

/// Fingerprints one file. Companion files (a SQLite WAL, for example) fold
/// into the fingerprint so appends there still mark the archive as changed.
/// `None` for something that is not a file, or an empty one unless `allow_empty`.
pub async fn usage_archive_file<E>(
    path: &Path,
    read: UsageReader<E>,
    companions: &[PathBuf],
    allow_empty: bool,
) -> io::Result<Option<UsageArchiveFile<E>>> {
    let meta = tokio::fs::metadata(path).await?;
    if !meta.is_file() || (!allow_empty && meta.len() == 0) {
        return Ok(None);
    }
    let mut mtime_ms = mtime_ms(&meta);
    let mut size = meta.len();
    for companion in companions {
        // A database without a WAL is the common clean-shutdown state.
        if let Ok(companion) = tokio::fs::metadata(companion).await {
            mtime_ms = mtime_ms.max(self::mtime_ms(&companion));
            size += companion.len();
        }
    }
    Ok(Some(UsageArchiveFile { path: path.to_path_buf(), mtime_ms, size, read, read_from: None }))
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |since| since.as_secs_f64() * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::time::{Duration, SystemTime};

    fn reader() -> UsageReader<()> {
        Arc::new(|_| async { Ok(Vec::new()) }.boxed())
    }

    fn resumer() -> UsageLogReader<()> {
        Arc::new(|_, _| async { Ok(UsageLogRead { entries: Vec::new(), appended: false, checkpoint: None }) }.boxed())
    }

    #[tokio::test]
    async fn lists_every_non_empty_jsonl_file_below_a_directory() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        std::fs::create_dir_all(r.join("project").join("subagents")).unwrap();
        std::fs::write(r.join("top.jsonl"), "{}\n").unwrap();
        std::fs::write(r.join("project").join("session.jsonl"), "{}\n").unwrap();
        std::fs::write(r.join("project").join("subagents").join("agent.jsonl"), "{}\n").unwrap();
        std::fs::write(r.join("project").join("empty.jsonl"), "").unwrap();
        std::fs::write(r.join("project").join("notes.json"), "{}").unwrap();

        let read = reader();
        let archive = discover_jsonl_archive(r, read.clone(), None).await.unwrap();
        assert!(archive.available);
        let mut found: Vec<PathBuf> = archive.files.iter().map(|f| f.path.strip_prefix(r).unwrap().to_path_buf()).collect();
        found.sort();
        let mut expected = vec![
            PathBuf::from("top.jsonl"),
            Path::new("project").join("session.jsonl"),
            Path::new("project").join("subagents").join("agent.jsonl"),
        ];
        expected.sort();
        assert_eq!(found, expected);
        assert!(archive.files.iter().all(|f| Arc::ptr_eq(&f.read, &read) && f.size == 3 && f.read_from.is_none()));
    }

    #[tokio::test]
    async fn rejects_a_missing_directory_and_reports_a_file_in_its_place_as_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("sessions");
        std::fs::write(&file, "{}\n").unwrap();
        assert!(discover_jsonl_archive(&root.path().join("missing"), reader(), None).await.is_err());
        let archive = discover_jsonl_archive(&file, reader(), None).await.unwrap();
        assert!(!archive.available && archive.files.is_empty());
    }

    #[tokio::test]
    async fn treats_an_empty_single_log_as_no_archive() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("unified.jsonl");
        std::fs::write(&log, "").unwrap();
        assert!(!discover_file_archive(&log, reader(), None).await.unwrap().available);
        std::fs::write(&log, "{}\n").unwrap();
        let archive = discover_file_archive(&log, reader(), None).await.unwrap();
        assert!(archive.available);
        assert_eq!(archive.files.len(), 1);
        assert!(discover_file_archive(&root.path().join("missing.jsonl"), reader(), None).await.is_err());
    }

    #[tokio::test]
    async fn hands_every_log_the_reader_that_continues_from_a_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("project")).unwrap();
        std::fs::write(root.path().join("project").join("session.jsonl"), "{}\n").unwrap();
        let log = root.path().join("unified.jsonl");
        std::fs::write(&log, "{}\n").unwrap();
        let read_from = resumer();
        let sessions = discover_jsonl_archive(root.path(), reader(), Some(read_from.clone())).await.unwrap();
        assert_eq!(sessions.files.len(), 2);
        assert!(sessions.files.iter().all(|f| f.read_from.as_ref().is_some_and(|r| Arc::ptr_eq(r, &read_from))));
        let single = discover_file_archive(&log, reader(), Some(read_from.clone())).await.unwrap();
        assert!(single.files[0].read_from.as_ref().is_some_and(|r| Arc::ptr_eq(r, &read_from)));
        assert!(discover_file_archive(&log, reader(), None).await.unwrap().files[0].read_from.is_none());
    }

    #[tokio::test]
    async fn folds_companion_files_into_the_fingerprint() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("history.db");
        let wal = root.path().join("history.db-wal");
        std::fs::write(&database, "").unwrap();
        std::fs::write(&wal, "appended").unwrap();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_786_179_600);
        std::fs::File::options().write(true).open(&database).unwrap().set_modified(base).unwrap();
        std::fs::File::options().write(true).open(&wal).unwrap().set_modified(base + Duration::from_secs(3600)).unwrap();

        assert!(usage_archive_file(&database, reader(), std::slice::from_ref(&wal), false).await.unwrap().is_none());
        let missing = root.path().join("history.db-missing");
        let file = usage_archive_file(&database, reader(), &[wal, missing], true).await.unwrap().unwrap();
        assert_eq!(file.path, database);
        assert_eq!(file.size, 8);
        assert_eq!(file.mtime_ms, (1_786_179_600.0 + 3600.0) * 1000.0);
    }
}
