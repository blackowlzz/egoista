//! Port of `data-location.ts`: where the history database lives, and the
//! one-time move from the legacy `PersonalHarness/harness.db`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::data_lease::acquire_data_lease;
use crate::error::{Result, StoreError};

fn migrate_database(current: PathBuf, legacy: PathBuf) -> Result<PathBuf> {
    if current.exists() || !legacy.exists() {
        return Ok(current);
    }
    let _legacy_lease = acquire_data_lease(&legacy)?;
    let _current_lease = acquire_data_lease(&current)?;
    if current.exists() || !legacy.exists() {
        return Ok(current);
    }
    // Recover a crashed writer's WAL before moving the main file. A checkpoint
    // failure leaves the legacy database and its sidecars together for retry.
    {
        let database = Connection::open(&legacy)?;
        let busy: i64 =
            database.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        database.close().map_err(|(_, error)| error)?;
        if busy != 0 {
            return Err(StoreError::LegacyDatabaseBusy);
        }
    }
    match std::fs::rename(&legacy, &current) {
        Ok(()) => {
            // The checkpoint above emptied them; a later open must not pair the
            // moved database with a stale legacy sidecar.
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = legacy.clone().into_os_string();
                sidecar.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(sidecar));
            }
            Ok(current)
        }
        Err(_) => Ok(legacy),
    }
}

/// The XDG spec treats an empty or relative XDG_DATA_HOME as unset. Anything else would
/// resolve against the working directory and open a fresh database there.
fn absolute(directory: Option<OsString>) -> Option<PathBuf> {
    let directory = PathBuf::from(directory?);
    (!directory.as_os_str().is_empty() && directory.is_absolute()).then_some(directory)
}

/// Shared by the server and explicit history maintenance commands. `env` reads
/// one environment variable (`std::env::var_os` in the app).
pub fn store_location_with(env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(dir) = env("HARNESS_DATA_DIR").filter(|value| !value.is_empty()) {
        let dir = Path::new(&dir);
        return migrate_database(dir.join("tastecode.db"), dir.join("harness.db"));
    }
    let home = dirs::home_dir().ok_or_else(|| StoreError::Other("no home directory".into()))?;
    let base = if cfg!(windows) {
        absolute(env("APPDATA")).unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        absolute(env("XDG_DATA_HOME")).unwrap_or_else(|| home.join(".local").join("share"))
    };
    migrate_database(
        base.join("TasteCode").join("tastecode.db"),
        base.join("PersonalHarness").join("harness.db"),
    )
}

/// [`store_location_with`] over the process environment.
pub fn store_location() -> Result<PathBuf> {
    store_location_with(|name| std::env::var_os(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_lease::acquire_data_lease;

    fn crashed_database(root: &Path) -> PathBuf {
        let legacy = root.join("harness.db");
        let db = Connection::open(&legacy).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE saved (value TEXT); INSERT INTO saved VALUES ('durable')",
        )
        .unwrap();
        // Simulate a crash: the WAL is left behind with the committed row.
        std::mem::forget(db);
        assert!(root.join("harness.db-wal").exists());
        legacy
    }

    fn env_for(root: &Path) -> impl Fn(&str) -> Option<OsString> + '_ {
        move |name| (name == "HARNESS_DATA_DIR").then(|| root.as_os_str().to_owned())
    }

    #[test]
    fn recovers_committed_wal_data_before_moving_a_crashed_legacy_database() {
        let root = tempfile::tempdir().unwrap();
        let legacy = crashed_database(root.path());
        let current = store_location_with(env_for(root.path())).unwrap();
        assert_eq!(current, root.path().join("tastecode.db"));
        assert!(!legacy.exists());
        let db = Connection::open(&current).unwrap();
        let value: String = db.query_row("SELECT value FROM saved", [], |row| row.get(0)).unwrap();
        assert_eq!(value, "durable");
        assert!(!root.path().join("harness.db-wal").exists());
        assert!(!root.path().join("harness.db-shm").exists());
    }

    #[test]
    fn does_not_migrate_while_either_data_lease_is_held() {
        for owner in ["legacy", "current"] {
            let root = tempfile::tempdir().unwrap();
            let legacy = crashed_database(root.path());
            let current = root.path().join("tastecode.db");
            let _lease = acquire_data_lease(if owner == "legacy" { &legacy } else { &current }).unwrap();
            let error = store_location_with(env_for(root.path())).unwrap_err();
            assert!(matches!(error, StoreError::DataLeaseHeld), "{owner}");
            assert!(legacy.exists());
            assert!(!current.exists());
        }
    }

    #[test]
    fn never_overwrites_an_existing_current_database_with_legacy_data() {
        let root = tempfile::tempdir().unwrap();
        let legacy = crashed_database(root.path());
        let current = root.path().join("tastecode.db");
        Connection::open(&current)
            .unwrap()
            .execute_batch("CREATE TABLE current_data (value TEXT)")
            .unwrap();
        assert_eq!(store_location_with(env_for(root.path())).unwrap(), current);
        assert!(legacy.exists());
        assert!(root.path().join("harness.db-wal").exists());
    }

    #[test]
    fn ignores_an_empty_or_relative_platform_data_directory() {
        for value in ["", "relative-data"] {
            let location = store_location_with(|name| {
                (name == "XDG_DATA_HOME" || name == "APPDATA").then(|| OsString::from(value))
            })
            .unwrap();
            assert!(location.is_absolute());
            assert!(location.starts_with(dirs::home_dir().unwrap()));
        }
    }
}
