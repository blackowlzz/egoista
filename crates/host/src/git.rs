//! git for the host. It runs in folders the user merely opens, so it's never started by its
//! bare name: on Windows that looks in the folder it runs in before PATH, and a `git.exe`
//! shipped in a repository would run instead. It's found once on PATH and started by its full
//! path; when it isn't there each call fails as a missing git always has, and nothing falls
//! back to the bare name.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::spawn::{self, Cmd, Limits, Ran};

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

/// Settings every host git command runs with. A folder that arrives with its `.git` brings
/// its own config, and git obeys it: `core.fsmonitor` names a program that `status` and
/// `diff` start, and hooks run on a checkout or a commit. Nothing the folder names may run
/// because it was opened. These outrank the folder's config.
const GUARD: [(&str, &str); 2] = [("core.fsmonitor", "false"), ("core.hooksPath", NULL_DEVICE)];

/// Commands that show a diff: never through an external diff program or a textconv filter.
const SHOWS_DIFF: [&str; 3] = ["diff", "show", "log"];
pub const DIFF_GUARD_ARGS: [&str; 2] = ["--no-ext-diff", "--no-textconv"];

/// The `-c key=value` pairs every git command starts with.
pub fn git_guard_args() -> Vec<String> {
    GUARD.iter().flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")]).collect()
}

/// A git command line with the guards in: settings first, diff options after the command.
pub fn guarded_args<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut out = git_guard_args();
    let Some((command, rest)) = args.split_first() else { return out };
    let command = command.as_ref();
    out.push(command.to_owned());
    if SHOWS_DIFF.contains(&command) {
        out.extend(DIFF_GUARD_ARGS.iter().map(|s| (*s).to_owned()));
    }
    out.extend(rest.iter().map(|s| s.as_ref().to_owned()));
    out
}

/// The same settings as environment variables, for a tool that runs git itself (gh checking
/// out a pull request): added after any the environment already carries.
pub fn git_guard_environment(existing_count: Option<&str>) -> Vec<(String, String)> {
    let first = existing_count.and_then(|c| c.trim().parse::<i64>().ok()).filter(|c| *c > 0);
    let first = first.unwrap_or(0) as usize;
    let mut added = vec![("GIT_CONFIG_COUNT".to_owned(), (first + GUARD.len()).to_string())];
    for (index, (key, value)) in GUARD.iter().enumerate() {
        added.push((format!("GIT_CONFIG_KEY_{}", first + index), (*key).to_owned()));
        added.push((format!("GIT_CONFIG_VALUE_{}", first + index), (*value).to_owned()));
    }
    added
}

/// How git failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GitError {
    /// No git on PATH (or it went): nothing was run.
    #[error("git isn’t installed (not found on PATH)")]
    Missing,
    /// It ran and failed, or was stopped; what it printed is kept.
    #[error("git failed: {}", .stderr.trim())]
    Failed { code: Option<i32>, stdout: String, stderr: String },
}

impl GitError {
    pub fn stdout(&self) -> &str {
        match self {
            GitError::Missing => "",
            GitError::Failed { stdout, .. } => stdout,
        }
    }
    pub fn stderr(&self) -> &str {
        match self {
            GitError::Missing => "",
            GitError::Failed { stderr, .. } => stderr,
        }
    }
}

/// What a git command printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Options for one git command.
#[derive(Debug, Clone)]
pub struct GitOptions {
    pub cwd: PathBuf,
    pub timeout: Duration,
    pub max_buffer: usize,
    pub env: Vec<(OsString, OsString)>,
}

impl GitOptions {
    pub fn new(cwd: impl AsRef<Path>, timeout: Duration) -> Self {
        GitOptions {
            cwd: cwd.as_ref().to_owned(),
            timeout,
            // execFile's default.
            max_buffer: 1024 * 1024,
            env: Vec::new(),
        }
    }
    pub fn max_buffer(mut self, bytes: usize) -> Self {
        self.max_buffer = bytes;
        self
    }
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

type Locator = dyn Fn() -> Option<PathBuf> + Send + Sync;

/// Finds git once and runs it by its full path, guarded.
#[derive(Clone)]
pub struct Git {
    locate: Arc<Locator>,
    found: Arc<Mutex<Option<PathBuf>>>,
}

impl std::fmt::Debug for Git {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Git").field("found", &self.found).finish()
    }
}

impl Default for Git {
    fn default() -> Self {
        Git::system()
    }
}

impl Git {
    /// git as found on this computer's PATH.
    pub fn system() -> Self {
        Git::with_locator(|| spawn::locate_command("git"))
    }

    /// git found by `locate` (tests, or a bundled git).
    pub fn with_locator(locate: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        Git { locate: Arc::new(locate), found: Arc::new(Mutex::new(None)) }
    }

    /// git's full path, looked up once (again only while it isn't found). None: no git.
    pub fn file(&self) -> Option<PathBuf> {
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = found.as_ref() {
            return Some(file.clone());
        }
        // Only a full path: a relative one would be looked up in the working folder again.
        let file = (self.locate)().filter(|file| file.is_absolute())?;
        *found = Some(file.clone());
        Some(file)
    }

    /// Forgets the git found (it went: uninstalled or moved).
    pub fn forget(&self) {
        *self.found.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Runs git by its full path in `cwd` with the guards in. Fails with what it printed
    /// when it exits non-zero, is stopped or isn't installed.
    pub async fn run<S: AsRef<str>>(
        &self,
        args: &[S],
        options: &GitOptions,
    ) -> Result<GitOutput, GitError> {
        let Some(git) = self.file() else { return Err(GitError::Missing) };
        let mut cmd = Cmd::new(&git).args(guarded_args(args)).cwd(&options.cwd);
        cmd.env.clone_from(&options.env);
        let ran = match spawn::run(&cmd, Limits::new(options.timeout, options.max_buffer), None)
            .await
        {
            Ok(ran) => ran,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound && !options.cwd.is_dir() {
                    // The folder is gone, not git.
                    return Err(GitError::Failed {
                        code: None,
                        stdout: String::new(),
                        stderr: error.to_string(),
                    });
                }
                if error.kind() == std::io::ErrorKind::NotFound {
                    self.forget();
                    return Err(GitError::Missing);
                }
                return Err(GitError::Failed {
                    code: None,
                    stdout: String::new(),
                    stderr: error.to_string(),
                });
            }
        };
        into_result(ran)
    }

    /// git's output in a folder, even when it exits with an error; empty without git.
    pub async fn output<S: AsRef<str>>(&self, args: &[S], cwd: &Path, timeout: Duration) -> String {
        let options = GitOptions::new(cwd, timeout).max_buffer(32 * 1024 * 1024);
        match self.run(args, &options).await {
            Ok(out) => out.stdout,
            Err(error) => error.stdout().to_owned(),
        }
    }
}

fn into_result(ran: Ran) -> Result<GitOutput, GitError> {
    let stdout = ran.stdout();
    let stderr = ran.stderr();
    if ran.ok() {
        Ok(GitOutput { stdout, stderr })
    } else {
        Err(GitError::Failed { code: ran.code, stdout, stderr })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const GUARD_ARGS: [&str; 4] =
        ["-c", "core.fsmonitor=false", "-c", concat!("core.hooksPath=", "/dev/null")];

    #[test]
    #[cfg(unix)]
    fn shows_diffs_without_an_external_diff_program_or_textconv() {
        let guard: Vec<String> = GUARD_ARGS.iter().map(|s| (*s).to_owned()).collect();
        let with = |rest: &[&str]| {
            let mut all = guard.clone();
            all.extend(rest.iter().map(|s| (*s).to_owned()));
            all
        };
        assert_eq!(
            guarded_args(&["diff", "-M", "HEAD", "--", "a"]),
            with(&["diff", "--no-ext-diff", "--no-textconv", "-M", "HEAD", "--", "a"])
        );
        assert_eq!(
            guarded_args(&["show", "HEAD"]),
            with(&["show", "--no-ext-diff", "--no-textconv", "HEAD"])
        );
        assert_eq!(guarded_args(&["branch"]), with(&["branch"]));
    }

    #[test]
    fn adds_its_settings_after_any_the_environment_already_has() {
        let env = git_guard_environment(Some("1"));
        let expect: Vec<(String, String)> = [
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_1", "core.fsmonitor"),
            ("GIT_CONFIG_VALUE_1", "false"),
            ("GIT_CONFIG_KEY_2", "core.hooksPath"),
            ("GIT_CONFIG_VALUE_2", NULL_DEVICE),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        assert_eq!(env, expect);
        assert_eq!(git_guard_environment(None)[0].1, "2");
        assert_eq!(git_guard_environment(Some("nope"))[0].1, "2");
    }

    #[test]
    fn looks_git_up_once_and_again_only_while_missing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let git = Git::with_locator(move || {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            (n > 0).then(|| std::env::temp_dir().join("git"))
        });
        assert_eq!(git.file(), None);
        assert!(git.file().is_some());
        assert!(git.file().is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn refuses_a_relative_answer() {
        let git = Git::with_locator(|| Some(PathBuf::from("git.exe")));
        assert_eq!(git.file(), None);
    }

    #[tokio::test]
    async fn fails_as_missing_without_running_anything() {
        let git = Git::with_locator(|| None);
        let error = git
            .run(&["status"], &GitOptions::new(std::env::temp_dir(), Duration::from_secs(1)))
            .await
            .unwrap_err();
        assert!(matches!(error, GitError::Missing));
        assert_eq!(error.stdout(), "");
    }
}
