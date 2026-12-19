//! The last lines of a failed check's log, for "Fix CI" (`prs.log`): the window hands them to
//! the chat's agent as plain text, with the check's name and page.
//!
//! Only a GitHub Actions job has a log GitHub hands out; its page names the job
//! (`https://github.com/<owner>/<name>/actions/runs/<run>/job/<job>`). The log is read through
//! the GitHub CLI from the job's own log (`gh api repos/<owner>/<name>/actions/jobs/<job>/logs`).
//! A job's log can run to megabytes: only its end is kept while it streams in.

use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::tools::{Tool, Toolbox, start_tool};

/// How many of the log's last lines go to the agent, and at most how many characters.
pub const LOG_LINES: usize = 60;
pub const LOG_CHARS: usize = 6000;
/// A longer line is cut, so one line doesn't crowd out the rest.
pub const LINE_CHARS: usize = 300;
/// What is kept of the log while it streams in: far more than the lines that go.
const KEEP_CHARS: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(45);

pub mod words {
    pub const NO_GH: &str = "The GitHub CLI isn’t installed.";
    pub const NOT_JOB: &str = "Only a GitHub Actions job has a log to read here.";
    pub const NO_ANSWER: &str = "GitHub didn’t answer.";
    pub const EMPTY: &str = "Its log is empty.";
}

/// The repository and job a check's page names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub repo: String,
    pub job: String,
}

/// The repository and job a check's page names, or None for a page that isn't a job's.
pub fn job_of(url: &str) -> Option<Job> {
    static JOB: OnceLock<Regex> = OnceLock::new();
    let pattern = JOB.get_or_init(|| {
        Regex::new(r"^https://github\.com/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/actions/runs/(\d+)/job/(\d+)(?:[/?#]|$)")
            .expect("pattern")
    });
    let found = pattern.captures(url)?;
    let (owner, name, job) = (&found[1], &found[2], &found[4]);
    if [owner, name].iter().any(|part| *part == "." || *part == "..") {
        return None;
    }
    Some(Job { repo: format!("{owner}/{name}"), job: job.to_owned() })
}

fn stamp() -> &'static Regex {
    static STAMP: OnceLock<Regex> = OnceLock::new();
    STAMP.get_or_init(|| {
        Regex::new(r"^(?:[^\t\n]*\t[^\t\n]*\t)?\x{FEFF}?\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z ?").expect("pattern")
    })
}

fn colour() -> &'static Regex {
    static COLOUR: OnceLock<Regex> = OnceLock::new();
    COLOUR.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("pattern"))
}

/// The end of a job's log as the agent should read it: GitHub's timestamps and terminal
/// colours out, its group markers out, its error and warning marks as words. It ends at the
/// last error GitHub marked, else at the log's end; at most `lines` lines and `chars`
/// characters, whole lines, each cut at `LINE_CHARS`.
pub fn log_tail(raw: &str, lines: usize, chars: usize) -> String {
    let mut all: Vec<(String, bool)> = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = line.strip_prefix('\u{FEFF}').unwrap_or(line);
        let line = stamp().replace(line, "");
        let text = colour().replace_all(&line, "");
        let text = text.trim_end();
        if text.starts_with("##[endgroup]") {
            continue;
        }
        let error = text.starts_with("##[error]");
        let mut text = if let Some(rest) = text.strip_prefix("##[group]") {
            rest.to_owned()
        } else if let Some(rest) = text.strip_prefix("##[error]") {
            format!("Error: {rest}")
        } else if let Some(rest) = text.strip_prefix("##[warning]") {
            format!("Warning: {rest}")
        } else {
            ["##[notice]", "##[debug]", "##[command]"]
                .iter()
                .find_map(|mark| text.strip_prefix(mark))
                .unwrap_or(text)
                .to_owned()
        };
        if text.chars().count() > LINE_CHARS {
            text = format!("{}…", crate::cut(&text, LINE_CHARS - 1));
        }
        all.push((text, error));
    }
    let end = all.iter().rposition(|(_, error)| *error).map_or(all.len(), |at| at + 1);
    let mut picked: std::collections::VecDeque<&str> =
        all[end.saturating_sub(lines)..end].iter().map(|(text, _)| text.as_str()).collect();
    while picked.front().is_some_and(|l| l.trim().is_empty()) {
        picked.pop_front();
    }
    while picked.back().is_some_and(|l| l.trim().is_empty()) {
        picked.pop_back();
    }
    let mut size: usize = picked.iter().map(|l| l.chars().count() + 1).sum();
    while picked.len() > 1 && size > chars {
        size -= picked.pop_front().map_or(0, |l| l.chars().count() + 1);
    }
    let text = picked.into_iter().collect::<Vec<_>>().join("\n");
    let count = text.chars().count();
    if count > chars { text.chars().skip(count - chars).collect() } else { text }
}

/// What reading a tool's output came to: its exit code (None: it couldn't run or took too
/// long), the end of what it printed, and the end of what it said on stderr.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tail {
    pub code: Option<i32>,
    pub tail: String,
    pub said: String,
}

fn keep_end(text: &mut String, keep: usize) {
    if text.len() > keep {
        let mut at = text.len() - keep;
        while !text.is_char_boundary(at) {
            at += 1;
        }
        text.drain(..at);
    }
}

/// Runs a tool to its end, keeping only the last `keep` bytes of what it prints.
pub async fn read_tail(tool: &Tool, args: &[String], keep: usize, timeout: Duration) -> Tail {
    let env = [("GH_PROMPT_DISABLED".to_owned(), "1".to_owned()), ("GH_NO_UPDATE_NOTIFIER".to_owned(), "1".to_owned())];
    let Ok(mut child) = start_tool(tool, args, &env) else { return Tail::default() };
    child.stdin.take();
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Tail::default();
    };
    let mut tail = String::new();
    let mut said = String::new();
    let mut pending_out = crate::utf8::Utf8Stream::default();
    let reading = async {
        let mut a = [0u8; 16 * 1024];
        let mut b = [0u8; 4096];
        let (mut out_open, mut err_open) = (true, true);
        while out_open || err_open {
            tokio::select! {
                read = stdout.read(&mut a), if out_open => match read {
                    Ok(0) | Err(_) => out_open = false,
                    Ok(n) => {
                        pending_out.push(&a[..n], &mut tail);
                        if tail.len() > keep * 2 {
                            keep_end(&mut tail, keep);
                        }
                    }
                },
                read = stderr.read(&mut b), if err_open => match read {
                    Ok(0) | Err(_) => err_open = false,
                    Ok(n) => {
                        said.push_str(&String::from_utf8_lossy(&b[..n]));
                        keep_end(&mut said, 4000);
                    }
                },
            }
        }
        child.wait().await
    };
    let code = match tokio::time::timeout(timeout, reading).await {
        Ok(code) => code,
        Err(_) => {
            child.stop().await;
            None
        }
    };
    keep_end(&mut tail, keep);
    Tail { code, tail, said }
}

fn last_line(said: &str) -> String {
    let line = said.trim().split('\n').next_back().unwrap_or("");
    let lower = line.to_ascii_lowercase();
    let line = ["error:", "gh:"]
        .iter()
        .find(|p| lower.starts_with(*p))
        .map_or(line, |p| line[p.len()..].trim_start());
    crate::cut(line.trim(), 200)
}

/// The answer to `prs.log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CheckLog {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CheckLog {
    fn error(error: impl Into<String>) -> Self {
        CheckLog { text: None, error: Some(error.into()) }
    }
}

/// The last lines of the log of the job a failed check's page names, or why there are none.
pub async fn check_log(url: &str, tools: &dyn Toolbox) -> CheckLog {
    check_log_with(url, tools, async |gh: Tool, args: Vec<String>| read_tail(&gh, &args, KEEP_CHARS, TIMEOUT).await).await
}

/// `check_log` with how the log is read handed in.
pub async fn check_log_with(
    url: &str,
    tools: &dyn Toolbox,
    read: impl AsyncFnOnce(Tool, Vec<String>) -> Tail,
) -> CheckLog {
    let Some(target) = job_of(url) else { return CheckLog::error(words::NOT_JOB) };
    let Some(gh) = tools.locate("gh").await else { return CheckLog::error(words::NO_GH) };
    let done = read(gh, vec!["api".to_owned(), format!("repos/{}/actions/jobs/{}/logs", target.repo, target.job)]).await;
    if done.code != Some(0) {
        let said = last_line(&done.said);
        return CheckLog::error(if said.is_empty() { words::NO_ANSWER.to_owned() } else { said });
    }
    let text = log_tail(&done.tail, LOG_LINES, LOG_CHARS);
    if text.is_empty() { CheckLog::error(words::EMPTY) } else { CheckLog { text: Some(text), error: None } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fake::FakeTools;

    const JOB_URL: &str = "https://github.com/owner/app/actions/runs/41598902266/job/126277628867";

    fn job_log(body: &[String]) -> String {
        let mut second = 0;
        let mut stamp = || {
            let s = format!("2026-11-03T07:50:{:02}.6717470Z ", 10 + (second % 50));
            second += 1;
            s
        };
        let mut lines = vec![
            format!("\u{FEFF}{}##[group]Run pnpm -r test", stamp()),
            format!("{}\u{1b}[36;1mpnpm -r test\u{1b}[0m", stamp()),
            format!("{}shell: /bin/bash -e {{0}}", stamp()),
            format!("{}##[endgroup]", stamp()),
        ];
        for line in body {
            lines.push(format!("{}{line}", stamp()));
        }
        lines.push(format!("{}##[error]Process completed with exit code 1.", stamp()));
        lines.push(format!("\u{FEFF}{}Post job cleanup.", stamp()));
        lines.push(format!("{}[command]/usr/bin/git version", stamp()));
        lines.push(format!("{}Cleaning up orphan processes", stamp()));
        lines.join("\r\n") + "\r\n"
    }

    fn strings(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn reads_the_repository_and_job_of_an_actions_jobs_page() {
        let job = Job { repo: "owner/app".into(), job: "126277628867".into() };
        assert_eq!(job_of(JOB_URL), Some(job.clone()));
        assert_eq!(job_of(&format!("{JOB_URL}?pr=12")), Some(job));
    }

    #[test]
    fn refuses_any_other_page() {
        for url in [
            "https://github.com/owner/app/actions/runs/41598902266",
            "https://github.com/owner/app/pull/12/checks",
            "https://vercel.com/owner/app/deployments/1",
            "http://github.com/owner/app/actions/runs/1/job/2",
            "https://github.com/../app/actions/runs/1/job/2",
            "https://github.com/owner/app/actions/runs/1/job/2x",
        ] {
            assert_eq!(job_of(url), None, "{url}");
        }
    }

    #[test]
    fn ends_at_the_failure_without_timestamps_colours_markers_or_clean_up() {
        let tail = log_tail(
            &job_log(&strings(&[
                " FAIL  src/usage-history.test.ts > adds up to a full read",
                "Error: Test timed out in 5000ms.",
                " Test Files  1 failed | 29 passed (30)",
            ])),
            LOG_LINES,
            LOG_CHARS,
        );
        assert_eq!(
            tail,
            [
                "Run pnpm -r test",
                "pnpm -r test",
                "shell: /bin/bash -e {0}",
                " FAIL  src/usage-history.test.ts > adds up to a full read",
                "Error: Test timed out in 5000ms.",
                " Test Files  1 failed | 29 passed (30)",
                "Error: Process completed with exit code 1.",
            ]
            .join("\n")
        );
    }

    #[test]
    fn keeps_only_the_last_lines_whole_within_the_character_budget() {
        let body: Vec<String> = (0..200).map(|at| format!("line {at}")).collect();
        let tail = log_tail(&job_log(&body), LOG_LINES, LOG_CHARS);
        let lines: Vec<&str> = tail.split('\n').collect();
        assert_eq!(lines.len(), 60);
        assert_eq!(lines[58], "line 199");
        assert_eq!(lines[59], "Error: Process completed with exit code 1.");

        let wide: Vec<String> = (0..50).map(|at| format!("{at} {}", "x".repeat(200))).collect();
        let short = log_tail(&job_log(&wide), 60, 1000);
        assert!(short.len() <= 1000);
        let shape = Regex::new(r"^(\d+ x+|Error: .*)$").unwrap();
        assert!(short.split('\n').all(|line| shape.is_match(line)));
    }

    #[test]
    fn cuts_a_very_long_line() {
        let mut body: Vec<String> = (0..40).map(|at| format!("test: line {at}")).collect();
        body.push(format!("test: ::error file=src/a.test.ts,title=a > fails::AssertionError{}", "%0A x".repeat(2000)));
        body.push(format!("test: ::error file=src/b.test.ts,title=b > fails::AssertionError{}", "%0A y".repeat(2000)));
        body.push("test: Failed".to_owned());
        let tail = log_tail(&job_log(&body), LOG_LINES, LOG_CHARS);
        let lines: Vec<&str> = tail.split('\n').collect();
        assert!(lines.contains(&"test: line 39"));
        let notes: Vec<&&str> = lines.iter().filter(|l| l.contains("::error")).collect();
        assert_eq!(notes.len(), 2);
        for note in notes {
            assert_eq!(note.chars().count(), LINE_CHARS);
            assert!(note.ends_with('…'));
        }
    }

    #[test]
    fn takes_the_end_of_a_log_with_no_error_mark_and_reads_prefixed_lines() {
        assert_eq!(log_tail("2026-11-03T07:50:45.1Z one\n2026-11-03T07:50:46.1Z two\n", LOG_LINES, LOG_CHARS), "one\ntwo");
        let prefixed = [
            "check (windows-latest)\tFormat\t\u{FEFF}2026-11-03T23:30:41.3464872Z Found 3 errors.",
            "check (windows-latest)\tFormat\t2026-11-03T23:30:44.9598487Z ##[error]Process completed with exit code 1.",
        ]
        .join("\n");
        assert_eq!(log_tail(&prefixed, LOG_LINES, LOG_CHARS), "Found 3 errors.\nError: Process completed with exit code 1.");
    }

    #[test]
    fn is_empty_for_an_empty_log() {
        assert_eq!(log_tail("", LOG_LINES, LOG_CHARS), "");
        assert_eq!(log_tail("\r\n\r\n", LOG_LINES, LOG_CHARS), "");
    }

    #[tokio::test]
    async fn reads_the_jobs_own_log_from_githubs_jobs_api() {
        let tools = FakeTools::new(|_, _| unreachable!());
        let mut asked = None;
        let answer = check_log_with(JOB_URL, &tools, async |gh, args| {
            asked = Some((gh, args));
            Tail { code: Some(0), tail: job_log(&strings(&["boom"])), said: String::new() }
        })
        .await;
        let (gh, args) = asked.unwrap();
        assert_eq!(gh, Tool::at("gh"));
        assert_eq!(args, strings(&["api", "repos/owner/app/actions/jobs/126277628867/logs"]));
        let text = answer.text.unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(&lines[lines.len() - 2..], &["boom", "Error: Process completed with exit code 1."]);
    }

    #[tokio::test]
    async fn says_why_theres_no_log_in_words_to_show() {
        let tools = FakeTools::new(|_, _| unreachable!());
        let gone = check_log_with(JOB_URL, &tools, async |_, _| Tail {
            code: Some(1),
            tail: String::new(),
            said: "gh: HTTP 410: Gone (https://api.github.com/repos/owner/app/actions/jobs/1/logs)\n".into(),
        })
        .await;
        assert_eq!(gone, CheckLog::error("HTTP 410: Gone (https://api.github.com/repos/owner/app/actions/jobs/1/logs)"));
        let late = check_log_with(JOB_URL, &tools, async |_, _| Tail::default()).await;
        assert_eq!(late, CheckLog::error(words::NO_ANSWER));
        let empty = check_log_with(JOB_URL, &tools, async |_, _| Tail { code: Some(0), tail: "\r\n".into(), said: String::new() }).await;
        assert_eq!(empty, CheckLog::error(words::EMPTY));
        let missing = FakeTools::missing();
        assert_eq!(check_log_with(JOB_URL, &missing, async |_, _| Tail::default()).await, CheckLog::error(words::NO_GH));
    }

    #[tokio::test]
    async fn never_runs_gh_for_a_page_that_isnt_an_actions_job() {
        let tools = FakeTools::new(|_, _| unreachable!());
        let answer = check_log_with("https://github.com/owner/app/pull/12/checks", &tools, async |_, _| unreachable!()).await;
        assert_eq!(answer, CheckLog::error(words::NOT_JOB));
        assert!(tools.located.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_only_the_end_of_what_a_tool_prints() {
        let tool = Tool::at("/bin/sh");
        let args = strings(&["-c", "i=0; while [ $i -lt 2000 ]; do echo line$i; i=$((i+1)); done; echo said >&2"]);
        let tail = read_tail(&tool, &args, 100, Duration::from_secs(10)).await;
        assert_eq!(tail.code, Some(0));
        assert!(tail.tail.len() <= 100);
        assert!(tail.tail.ends_with("line1999\n"));
        assert_eq!(tail.said, "said\n");
    }
}
