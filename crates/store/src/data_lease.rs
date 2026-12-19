//! Port of `data-lease.ts`: one OS-backed SQLite lock per data folder.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode};

use crate::error::{Result, StoreError};

/// Resolve directory and file aliases before choosing a database's lock.
pub fn canonical_data_path(database: impl AsRef<Path>) -> Result<PathBuf> {
    let database = database.as_ref();
    let resolved = if database.is_absolute() {
        database.to_path_buf()
    } else {
        std::env::current_dir()?.join(database)
    };
    let parent = resolved.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    std::fs::create_dir_all(&parent)?;
    if resolved.exists() {
        return Ok(std::fs::canonicalize(&resolved)?);
    }
    let name = resolved.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    Ok(std::fs::canonicalize(&parent)?.join(name))
}

/// Held for the lifetime of the core or maintenance process. A crash releases
/// the lock. The stable lock file is never deleted: replacing it would let two
/// processes lock different files for one database.
#[derive(Debug)]
pub struct DataLease {
    connection: Option<Connection>,
}

impl DataLease {
    /// Idempotent.
    pub fn release(&mut self) {
        if let Some(connection) = self.connection.take() {
            let _ = connection.close();
        }
    }

    pub fn is_held(&self) -> bool {
        self.connection.is_some()
    }
}

impl Drop for DataLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub(crate) fn lease_file(database: impl AsRef<Path>) -> Result<PathBuf> {
    let canonical = canonical_data_path(database)?;
    let mut name = canonical.into_os_string();
    name.push(".owner.sqlite");
    Ok(PathBuf::from(name))
}

/// Take the exclusive lease of `database`, or fail with [`StoreError::DataLeaseHeld`].
pub fn acquire_data_lease(database: impl AsRef<Path>) -> Result<DataLease> {
    let connection = Connection::open(lease_file(database)?)?;
    match connection.execute_batch("PRAGMA busy_timeout = 0; BEGIN EXCLUSIVE") {
        Ok(()) => Ok(DataLease { connection: Some(connection) }),
        Err(error) => {
            let _ = connection.close();
            if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
                Err(StoreError::DataLeaseHeld)
            } else {
                Err(error.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("tastecode.db");
        (root, file)
    }

    #[test]
    fn refuses_concurrent_access_and_releases_on_close() {
        let (_root, file) = database();
        let mut lease = acquire_data_lease(&file).unwrap();
        let error = acquire_data_lease(&file).unwrap_err();
        assert!(error.to_string().starts_with(&format!("Close {}", crate::PRODUCT_NAME)));
        lease.release();
        let mut next = acquire_data_lease(&file).unwrap();
        next.release();
        next.release();
    }

    #[test]
    fn an_exited_owner_needs_no_stale_file_repair() {
        let (_root, file) = database();
        {
            let _lease = acquire_data_lease(&file).unwrap();
        }
        assert!(lease_file(&file).unwrap().exists());
        let lease = acquire_data_lease(&file).unwrap();
        // A raw second locker (another process's view) is refused while held.
        let other = Connection::open(lease_file(&file).unwrap()).unwrap();
        let error = other.execute_batch("PRAGMA busy_timeout = 0; BEGIN EXCLUSIVE").unwrap_err();
        assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
        drop(lease);
        other.execute_batch("BEGIN EXCLUSIVE; COMMIT").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn uses_the_same_lock_through_a_directory_alias() {
        let (root, file) = database();
        let alias = root.path().with_extension("alias");
        std::os::unix::fs::symlink(root.path(), &alias).unwrap();
        let _lease = acquire_data_lease(&file).unwrap();
        let error = acquire_data_lease(alias.join("tastecode.db")).unwrap_err();
        assert!(matches!(error, StoreError::DataLeaseHeld));
        std::fs::remove_file(&alias).unwrap();
    }
}
