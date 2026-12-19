//! Port of `checkpoint-index.ts` (and `gitEnvironment` from `git-environment.ts`):
//! whether a checkout's index can be trusted to describe its working tree.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

/// `ls-files -v -z` prefixes each nonempty record with its flag and a space.
/// Keeps just the prefix position across pipe chunks, including a split `"H "`.
#[derive(Debug, Default)]
pub struct IndexFlags {
    prefix: u8,
    invalid: bool,
}

impl IndexFlags {
    pub fn push(&mut self, chunk: &[u8]) {
        let mut index = 0;
        while !self.invalid && index < chunk.len() {
            match self.prefix {
                2 => match chunk[index..].iter().position(|&byte| byte == 0) {
                    None => return,
                    Some(end) => {
                        self.prefix = 0;
                        index += end;
                    }
                },
                1 => {
                    self.invalid = chunk[index] != b' ';
                    self.prefix = 2;
                }
                _ => {
                    if chunk[index] != 0 {
                        self.invalid = chunk[index] != b'H';
                        self.prefix = 1;
                    }
                }
            }
            index += 1;
        }
    }

    pub fn trusted(&self) -> bool {
        !self.invalid && self.prefix != 1
    }
}

/// The environment additions every server git command gets: `safe.bareRepository=explicit`
/// through `GIT_CONFIG_COUNT`, so a planted bare repository's config never runs a command.
pub fn git_environment() -> Vec<(String, String)> {
    let count = std::env::var("GIT_CONFIG_COUNT").ok().map_or(Some(0), |value| value.parse::<u64>().ok());
    // Git refuses to run at all with a malformed count, so there is nothing to add to.
    let Some(count) = count else { return Vec::new() };
    vec![
        (format!("GIT_CONFIG_KEY_{count}"), "safe.bareRepository".into()),
        (format!("GIT_CONFIG_VALUE_{count}"), "explicit".into()),
        ("GIT_CONFIG_COUNT".into(), (count + 1).to_string()),
    ]
}

const OUTPUT_LIMIT: usize = 256 * 1024 * 1024;

/// Status can hide edits to assume-unchanged and skip-worktree entries: trust the
/// index only when every entry is a plain `H`. Any failure or timeout is `false`.
pub async fn index_trusts_working_tree(cwd: &Path, timeout: Duration) -> bool {
    let mut command = tokio::process::Command::new("git");
    command
        .args(["ls-files", "-v", "-z"])
        .current_dir(cwd)
        .envs(git_environment())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else { return false };
    let Some(mut stdout) = child.stdout.take() else { return false };
    let read = async {
        let mut flags = IndexFlags::default();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let read = stdout.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            total += read;
            if total > OUTPUT_LIMIT {
                return None;
            }
            flags.push(&buffer[..read]);
        }
        let status = child.wait().await.ok()?;
        Some(status.success() && flags.trusted())
    };
    matches!(tokio::time::timeout(timeout, read).await, Ok(Some(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted(chunks: &[&[u8]]) -> bool {
        let mut flags = IndexFlags::default();
        for chunk in chunks {
            flags.push(chunk);
        }
        flags.trusted()
    }

    #[test]
    fn trusts_only_plain_entries_across_split_chunks() {
        assert!(trusted(&[b"H a\0H b\0"]));
        assert!(trusted(&[b"H", b" a\0H b", b"\0"]));
        assert!(trusted(&[b""]));
        assert!(!trusted(&[b"H a\0S b\0"]));
        assert!(!trusted(&[b"h a\0"]));
        assert!(!trusted(&[b"H"]));
        assert!(!trusted(&[b"Hx\0"]));
        // A file name holding "S " is not a flag.
        assert!(trusted(&[b"H dir/S file\0"]));
    }

    #[tokio::test]
    async fn a_folder_that_is_no_repository_is_not_trusted() {
        let folder = tempfile::tempdir().unwrap();
        assert!(!index_trusts_working_tree(folder.path(), Duration::from_secs(20)).await);
    }
}
