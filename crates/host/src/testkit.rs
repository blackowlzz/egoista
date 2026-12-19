//! Test helpers: a fake `git` that records how it was called.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use crate::git::Git;

/// A shell script standing in for git. `body` sees the arguments as `$@` (guards included)
/// and decides what to print and how to exit; every call is logged first.
pub(crate) struct FakeGit {
    _dir: tempfile::TempDir,
    pub file: PathBuf,
    log: PathBuf,
}

impl FakeGit {
    pub fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("git");
        let log = dir.path().join("calls.log");
        let script = format!(
            "#!/bin/sh\n{{ printf 'cwd=%s\\n' \"$PWD\"; for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; echo end; }} >> '{}'\n{}\n",
            log.display(),
            body
        );
        std::fs::write(&file, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        FakeGit { _dir: dir, file, log }
    }

    pub fn git(&self) -> Git {
        let file = self.file.clone();
        Git::with_locator(move || Some(file.clone()))
    }

    /// Every call: its folder and its arguments.
    pub fn calls(&self) -> Vec<(PathBuf, Vec<String>)> {
        let Ok(text) = std::fs::read_to_string(&self.log) else { return Vec::new() };
        let mut calls = Vec::new();
        let mut cwd = PathBuf::new();
        let mut args = Vec::new();
        for line in text.lines() {
            if let Some(dir) = line.strip_prefix("cwd=") {
                cwd = PathBuf::from(dir);
            } else if let Some(arg) = line.strip_prefix("arg=") {
                args.push(arg.to_owned());
            } else if line == "end" {
                calls.push((std::mem::take(&mut cwd), std::mem::take(&mut args)));
            }
        }
        calls
    }

    /// The arguments of every call, guards stripped.
    pub fn commands(&self) -> Vec<Vec<String>> {
        self.calls().into_iter().map(|(_, args)| args.into_iter().skip(4).collect()).collect()
    }
}

/// A git that is not installed.
pub(crate) fn no_git() -> Git {
    Git::with_locator(|| None)
}

pub(crate) fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}
