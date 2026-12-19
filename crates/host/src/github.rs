//! GitHub through the GitHub CLI (`gh`), signed in as the user: pull requests, their detail,
//! checking one out, accounts, and signing in with a device code.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

use crate::git::{Git, GitOptions, git_guard_environment};
use crate::tools::{RunOptions, Toolbox, start_tool};

static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();

fn fields(value: Option<&Value>) -> &Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map,
        _ => EMPTY.get_or_init(Map::new),
    }
}

fn str_of(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn nodes(value: Option<&Value>) -> &[Value] {
    fields(value).get("nodes").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// `Number(x) || 0` for what GitHub sends: numbers, and numeric strings.
fn number(value: Option<&Value>) -> f64 {
    let n = match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    };
    if n.is_finite() { n } else { 0.0 }
}

fn count(value: Option<&Value>) -> u64 {
    number(value).max(0.0) as u64
}

/// Milliseconds since the epoch of an ISO 8601 time (`Date.parse`); None if it isn't one.
pub(crate) fn parse_time(text: &str) -> Option<f64> {
    static ISO: OnceLock<Regex> = OnceLock::new();
    let pattern = ISO.get_or_init(|| {
        Regex::new(r"^(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)(?:\.(\d+))?(Z|[+-]\d\d:\d\d)$").expect("pattern")
    });
    let found = pattern.captures(text.trim())?;
    let num = |i: usize| found[i].parse::<i64>().ok();
    let (year, month, day) = (num(1)?, num(2)?, num(3)?);
    let (hour, minute, second) = (num(4)?, num(5)?, num(6)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let millis = found.get(7).map_or(0.0, |m| {
        let digits = &m.as_str()[..m.as_str().len().min(3)];
        format!("{digits:0<3}").parse::<f64>().unwrap_or(0.0)
    });
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    let zone = &found[8];
    if zone != "Z" {
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let offset = zone[1..3].parse::<i64>().ok()? * 3600 + zone[4..6].parse::<i64>().ok()? * 60;
        seconds -= sign * offset;
    }
    Some(seconds as f64 * 1000.0 + millis)
}

fn last_line(said: &str) -> String {
    let line = said.trim().split('\n').next_back().unwrap_or("");
    let lower = line.to_ascii_lowercase();
    let line = ["error:", "gh:"].iter().find(|p| lower.starts_with(*p)).map_or(line, |p| line[p.len()..].trim_start());
    crate::cut(line, 200)
}

const AVATARS: &str = "https://avatars.githubusercontent.com/";

fn avatar_of(value: Option<&Value>) -> Option<String> {
    let url = str_of(value);
    url.starts_with(AVATARS).then(|| url.to_owned())
}

fn signed_out(said: &str) -> bool {
    static SIGNED_OUT: OnceLock<Regex> = OnceLock::new();
    SIGNED_OUT
        .get_or_init(|| Regex::new(r"(?i)auth login|not logged|401|Bad credentials").expect("pattern"))
        .is_match(said)
}

const QUERY: &str = "query($q: String!, $n: Int!) {
  search(query: $q, type: ISSUE, first: $n) {
    nodes {
      ... on PullRequest {
        number title url state isDraft updatedAt additions deletions
        headRefName baseRefName reviewDecision
        author { login avatarUrl(size: 48) }
        repository { nameWithOwner }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
    }
  }
}";

/// A pull request in the list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub url: String,
    pub number: u64,
    pub title: String,
    pub repo: String,
    pub author: String,
    pub state: &'static str,
    pub updated: f64,
    pub branch: String,
    pub base: String,
    pub added: u64,
    pub removed: u64,
    pub review: &'static str,
    pub checks: &'static str,
    pub mine: bool,
    pub reviewing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

fn pr_of(raw: &Value) -> Option<PullRequest> {
    let node = fields(Some(raw));
    let url = str_of(node.get("url"));
    let repo = str_of(fields(node.get("repository")).get("nameWithOwner"));
    if !url.starts_with("https://") || repo.is_empty() {
        return None;
    }
    let state = str_of(node.get("state"));
    let review = str_of(node.get("reviewDecision"));
    let last_commit = fields(node.get("commits")).get("nodes").and_then(Value::as_array).and_then(|n| n.first());
    let rollup = str_of(fields(fields(fields(last_commit).get("commit")).get("statusCheckRollup")).get("state"));
    let author = fields(node.get("author"));
    Some(PullRequest {
        avatar: avatar_of(author.get("avatarUrl")),
        url: url.to_owned(),
        number: count(node.get("number")),
        title: crate::cut(str_of(node.get("title")), 300),
        repo: repo.to_owned(),
        author: str_of(author.get("login")).to_owned(),
        state: match state {
            "MERGED" => "merged",
            "CLOSED" => "closed",
            _ if node.get("isDraft") == Some(&Value::Bool(true)) => "draft",
            _ => "open",
        },
        updated: parse_time(str_of(node.get("updatedAt"))).unwrap_or(0.0),
        branch: str_of(node.get("headRefName")).to_owned(),
        base: str_of(node.get("baseRefName")).to_owned(),
        added: count(node.get("additions")),
        removed: count(node.get("deletions")),
        review: match review {
            "APPROVED" => "approved",
            "CHANGES_REQUESTED" => "changes",
            "REVIEW_REQUIRED" => "required",
            _ => "",
        },
        checks: match rollup {
            "SUCCESS" => "passing",
            "FAILURE" | "ERROR" => "failing",
            "PENDING" | "EXPECTED" => "pending",
            _ => "",
        },
        mine: false,
        reviewing: false,
        folder: None,
    })
}

/// The `owner/name` of a GitHub remote address, lowercased.
pub fn repo_of(remote: &str) -> Option<String> {
    static REMOTE: OnceLock<Regex> = OnceLock::new();
    let pattern = REMOTE
        .get_or_init(|| Regex::new(r"(?i)github\.com[:/]([^/\s]+)/([^/\s]+?)(?:\.git)?/?$").expect("pattern"));
    let found = pattern.captures(remote.trim())?;
    Some(format!("{}/{}", &found[1], &found[2]).to_lowercase())
}

async fn repo_of_folder(git: &Git, folder: &str) -> Option<String> {
    let options = GitOptions::new(folder, Duration::from_millis(4000));
    let out = git.run(&["config", "--get", "remote.origin.url"], &options).await.ok()?;
    repo_of(&out.stdout)
}

/// The pull request list (`prs.list`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequests {
    pub state: &'static str,
    pub prs: Vec<PullRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PullRequests {
    fn state(state: &'static str) -> Self {
        PullRequests { state, prs: Vec::new(), login: None, error: None }
    }
}

fn s(v: &str) -> String {
    v.to_owned()
}

/// Your open pull requests, those waiting for your review and your recently closed ones, each
/// with the open folder that holds its repository. The searches and the folders' remotes are
/// asked at once.
pub async fn list_pull_requests(tools: &dyn Toolbox, git: &Git, folders: &[String]) -> PullRequests {
    let Some(gh) = tools.locate("gh").await else { return PullRequests::state("no-gh") };
    let who = tools.run(&gh, &[s("api"), s("user"), s("--jq"), s(".login")], RunOptions::timeout(15_000)).await;
    let login = who.stdout.trim().to_owned();
    if who.code != Some(0) || login.is_empty() {
        let said = format!("{}{}", who.stderr, who.stdout);
        if signed_out(&said) {
            return PullRequests::state("signed-out");
        }
        return PullRequests { error: Some(last_line(&said)), ..PullRequests::state("failed") };
    }
    let search = |q: &'static str, n: u32| {
        let gh = gh.clone();
        async move {
            let args = vec![s("api"), s("graphql"), s("-f"), format!("query={QUERY}"), s("-f"), format!("q={q}"), s("-F"), format!("n={n}")];
            let done = tools.run(&gh, &args, RunOptions::timeout(25_000)).await;
            if done.code != Some(0) {
                let said = last_line(&done.stderr);
                return Err(if said.is_empty() { s("gh failed") } else { said });
            }
            let parsed: Value = serde_json::from_str(&done.stdout).map_err(|e| e.to_string())?;
            let found = nodes(fields(fields(Some(&parsed)).get("data")).get("search"));
            Ok::<_, String>(found.iter().filter_map(pr_of).collect::<Vec<_>>())
        }
    };
    let repos = futures_join_all(folders.iter().take(40).map(|folder| async move {
        (folder.clone(), repo_of_folder(git, folder).await)
    }));
    let (mine, reviewing, closed, repos) = tokio::join!(
        search("is:pr is:open author:@me archived:false sort:updated-desc", 50),
        search("is:pr is:open review-requested:@me archived:false sort:updated-desc", 50),
        search("is:pr is:closed author:@me archived:false sort:updated-desc", 15),
        repos,
    );
    let (mine, reviewing, closed) = match (mine, reviewing, closed) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            return PullRequests { login: Some(login), error: Some(crate::cut(&e, 200)), ..PullRequests::state("failed") };
        }
    };
    let mut order: Vec<String> = Vec::new();
    let mut by_url: HashMap<String, PullRequest> = HashMap::new();
    for mut pr in mine.into_iter().chain(closed) {
        pr.mine = true;
        if !by_url.contains_key(&pr.url) {
            order.push(pr.url.clone());
        }
        by_url.insert(pr.url.clone(), pr);
    }
    for pr in reviewing {
        let url = pr.url.clone();
        let entry = by_url.entry(url.clone()).or_insert_with(|| {
            order.push(url);
            pr
        });
        entry.reviewing = true;
    }
    let mut folder_of: HashMap<String, String> = HashMap::new();
    for (folder, repo) in repos {
        if let Some(repo) = repo {
            folder_of.entry(repo).or_insert(folder);
        }
    }
    let mut prs: Vec<PullRequest> = order
        .into_iter()
        .filter_map(|url| by_url.remove(&url))
        .map(|mut pr| {
            pr.folder = folder_of.get(&pr.repo.to_lowercase()).cloned();
            pr
        })
        .collect();
    prs.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    PullRequests { state: "ok", prs, login: Some(login), error: None }
}

/// Runs futures at once and collects their outputs in order.
async fn futures_join_all<F: std::future::Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
    let futures: Vec<_> = futures.map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    let mut pending: Vec<_> = futures.into_iter().enumerate().collect();
    std::future::poll_fn(|cx| {
        pending.retain_mut(|(at, future)| match future.as_mut().poll(cx) {
            std::task::Poll::Ready(output) => {
                outputs[*at] = Some(output);
                false
            }
            std::task::Poll::Pending => true,
        });
        if pending.is_empty() { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
    })
    .await;
    outputs.into_iter().map(|o| o.expect("every future finished")).collect()
}

fn pull_request_name(repo: &str) -> Option<(String, String)> {
    static NAME: OnceLock<Regex> = OnceLock::new();
    let found = NAME.get_or_init(|| Regex::new(r"^([\w.-]+)/([\w.-]+)$").expect("pattern")).captures(repo)?;
    Some((found[1].to_owned(), found[2].to_owned()))
}

/// Checks a pull request out in a folder; None when it worked, else why not.
pub async fn checkout_pull_request(tools: &dyn Toolbox, cwd: &Path, repo: &str, number: f64) -> Option<String> {
    let Some(gh) = tools.locate("gh").await else { return Some(s("The GitHub CLI isn’t installed.")) };
    if pull_request_name(repo).is_none() || number.fract() != 0.0 || number <= 0.0 {
        return Some(s("That isn’t a pull request."));
    }
    let count = std::env::var("GIT_CONFIG_COUNT").ok();
    let options = RunOptions::timeout(60_000)
        .cwd(cwd)
        // gh runs git in the folder: neither its fsmonitor nor its hooks run on the checkout.
        .env(git_guard_environment(count.as_deref()));
    let args = vec![s("pr"), s("checkout"), format!("{}", number as u64), s("--repo"), repo.to_owned()];
    let done = tools.run(&gh, &args, options).await;
    if done.code == Some(0) {
        return None;
    }
    let said = last_line(if done.stderr.is_empty() { &done.stdout } else { &done.stderr });
    Some(if said.is_empty() { s("gh couldn’t check it out.") } else { said })
}

const DETAIL: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      url body createdAt changedFiles mergeable
      commitCount: commits { totalCount }
      comments { totalCount }
      labels(first: 12) { nodes { name } }
      files(first: 100) { nodes { path additions deletions changeType } }
      latestReviews(first: 20) { nodes { state author { login avatarUrl(size: 40) } } }
      reviewRequests(first: 20) {
        nodes { requestedReviewer { __typename ... on User { login avatarUrl(size: 40) } ... on Team { name } } }
      }
      last: commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 60) { nodes {
        __typename
        ... on CheckRun { name status conclusion detailsUrl startedAt completedAt
          checkSuite { workflowRun { workflow { name } } } }
        ... on StatusContext { context state targetUrl }
      } } } } } }
    }
  }
}";

fn body_of(raw: &str) -> String {
    static PATTERNS: OnceLock<[Regex; 6]> = OnceLock::new();
    let [comments, breaks, images, tags, blank, _] = PATTERNS.get_or_init(|| {
        [
            Regex::new(r"<!--[\s\S]*?-->").expect("pattern"),
            Regex::new(r"(?i)<br\s*/?>").expect("pattern"),
            Regex::new(r"(?i)<img\b[^>]*>").expect("pattern"),
            Regex::new(r"(?i)</?(?:details|summary|sub|sup|p|div|span|b|i|em|strong|kbd|picture|source|a|h[1-6]|ul|ol|li|code|pre|table|thead|tbody|tr|td|th|hr|blockquote|center|video)\b[^>]*>").expect("pattern"),
            Regex::new(r"\n{3,}").expect("pattern"),
            Regex::new("").expect("pattern"),
        ]
    });
    let text = raw.replace("\r\n", "\n");
    let text = comments.replace_all(&text, "");
    let text = breaks.replace_all(&text, "\n");
    let text = images.replace_all(&text, "");
    let text = tags.replace_all(&text, "");
    let text = blank.replace_all(&text, "\n\n");
    crate::cut(text.trim(), 20_000)
}

/// One check of a pull request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestCheck {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub took: Option<f64>,
}

fn check_order(state: &str) -> u8 {
    match state {
        "failing" => 0,
        "pending" => 1,
        "passing" => 2,
        _ => 3,
    }
}

fn check_of(raw: &Value) -> Option<PullRequestCheck> {
    let node = fields(Some(raw));
    let https = |value: Option<&Value>| {
        let url = str_of(value);
        url.starts_with("https://").then(|| url.to_owned())
    };
    match str_of(node.get("__typename")) {
        "CheckRun" => {
            let name = str_of(node.get("name"));
            if name.is_empty() {
                return None;
            }
            let status = str_of(node.get("status"));
            let conclusion = str_of(node.get("conclusion"));
            // A cancelled job fails the pull request's checks on GitHub, and the server's summary
            // says so (foldChecks): listed as skipped here, the Changes foot read "Checks
            // failing" with no job to name and no Fix CI.
            let state = if status != "COMPLETED" {
                "pending"
            } else if conclusion == "SUCCESS" {
                "passing"
            } else if ["SKIPPED", "NEUTRAL", "STALE"].contains(&conclusion) {
                "skipped"
            } else {
                "failing"
            };
            let workflow = str_of(fields(fields(fields(node.get("checkSuite")).get("workflowRun")).get("workflow")).get("name"));
            let took = match (parse_time(str_of(node.get("completedAt"))), parse_time(str_of(node.get("startedAt")))) {
                (Some(end), Some(start)) if status == "COMPLETED" && end - start >= 0.0 => Some(end - start),
                _ => None,
            };
            Some(PullRequestCheck {
                name: name.to_owned(),
                workflow: (!workflow.is_empty()).then(|| workflow.to_owned()),
                state,
                url: https(node.get("detailsUrl")),
                took,
            })
        }
        "StatusContext" => {
            let name = str_of(node.get("context"));
            if name.is_empty() {
                return None;
            }
            let state = match str_of(node.get("state")) {
                "SUCCESS" => "passing",
                "PENDING" | "EXPECTED" => "pending",
                _ => "failing",
            };
            Some(PullRequestCheck { name: name.to_owned(), workflow: None, state, url: https(node.get("targetUrl")), took: None })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestFile {
    pub path: String,
    pub added: u64,
    pub removed: u64,
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestReview {
    pub who: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub state: &'static str,
}

/// A pull request's detail (`prs.detail`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestDetail {
    pub url: String,
    pub body: String,
    pub created: f64,
    pub commits: u64,
    pub comments: u64,
    pub changed: u64,
    pub files: Vec<PullRequestFile>,
    pub labels: Vec<String>,
    pub mergeable: &'static str,
    pub checks: Vec<PullRequestCheck>,
    pub reviews: Vec<PullRequestReview>,
}

/// The answer to `prs.detail`.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct DetailAnswer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<PullRequestDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn detail_error(error: impl Into<String>) -> DetailAnswer {
    DetailAnswer { detail: None, error: Some(error.into()) }
}

pub async fn pull_request_detail(tools: &dyn Toolbox, repo: &str, number: f64) -> DetailAnswer {
    let Some(gh) = tools.locate("gh").await else { return detail_error("The GitHub CLI isn’t installed.") };
    let Some((owner, name)) = pull_request_name(repo) else { return detail_error("That isn’t a pull request.") };
    if number.fract() != 0.0 || number <= 0.0 {
        return detail_error("That isn’t a pull request.");
    }
    let args = vec![
        s("api"),
        s("graphql"),
        s("-f"),
        format!("query={DETAIL}"),
        s("-f"),
        format!("owner={owner}"),
        s("-f"),
        format!("name={name}"),
        s("-F"),
        format!("number={}", number as u64),
    ];
    let done = tools.run(&gh, &args, RunOptions::timeout(25_000)).await;
    if done.code != Some(0) {
        let said = last_line(&done.stderr);
        return detail_error(if said.is_empty() { s("GitHub didn’t answer.") } else { said });
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&done.stdout) else {
        return detail_error("GitHub’s answer couldn’t be read.");
    };
    let node = fields(fields(fields(fields(Some(&parsed)).get("data")).get("repository")).get("pullRequest"));
    let url = str_of(node.get("url"));
    if !url.starts_with("https://") {
        return detail_error("GitHub didn’t find it.");
    }
    let mut reviews: Vec<PullRequestReview> = Vec::new();
    for raw in nodes(node.get("latestReviews")) {
        let review = fields(Some(raw));
        let author = fields(review.get("author"));
        let who = str_of(author.get("login"));
        let state = match str_of(review.get("state")) {
            "APPROVED" => "approved",
            "CHANGES_REQUESTED" => "changes",
            "COMMENTED" => "commented",
            "DISMISSED" => "dismissed",
            _ => continue,
        };
        if who.is_empty() {
            continue;
        }
        reviews.push(PullRequestReview { who: who.to_owned(), avatar: avatar_of(author.get("avatarUrl")), state });
    }
    for raw in nodes(node.get("reviewRequests")) {
        let asked = fields(fields(Some(raw)).get("requestedReviewer"));
        let login = str_of(asked.get("login"));
        let who = if login.is_empty() { str_of(asked.get("name")) } else { login };
        if who.is_empty() || reviews.iter().any(|one| one.who == who) {
            continue;
        }
        reviews.push(PullRequestReview { who: who.to_owned(), avatar: avatar_of(asked.get("avatarUrl")), state: "requested" });
    }
    let last = nodes(node.get("last")).first();
    let rollup = fields(fields(fields(last).get("commit")).get("statusCheckRollup"));
    let mut checks: Vec<PullRequestCheck> = nodes(rollup.get("contexts")).iter().filter_map(check_of).collect();
    checks.sort_by_key(|check| check_order(check.state));
    let files = nodes(node.get("files"))
        .iter()
        .filter_map(|raw| {
            let file = fields(Some(raw));
            let path = str_of(file.get("path"));
            (!path.is_empty()).then(|| PullRequestFile {
                path: path.to_owned(),
                added: count(file.get("additions")),
                removed: count(file.get("deletions")),
                kind: match str_of(file.get("changeType")) {
                    "ADDED" => "added",
                    "DELETED" => "removed",
                    "RENAMED" => "renamed",
                    _ => "changed",
                },
            })
        })
        .collect();
    let labels = nodes(node.get("labels"))
        .iter()
        .map(|raw| str_of(fields(Some(raw)).get("name")).to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    DetailAnswer {
        detail: Some(PullRequestDetail {
            url: url.to_owned(),
            body: body_of(str_of(node.get("body"))),
            created: parse_time(str_of(node.get("createdAt"))).unwrap_or(0.0),
            commits: count(fields(node.get("commitCount")).get("totalCount")),
            comments: count(fields(node.get("comments")).get("totalCount")),
            changed: count(node.get("changedFiles")),
            files,
            labels,
            mergeable: match str_of(node.get("mergeable")) {
                "MERGEABLE" => "yes",
                "CONFLICTING" => "conflicts",
                _ => "unknown",
            },
            checks,
            reviews,
        }),
        error: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitHubAccount {
    pub login: String,
    pub active: bool,
    pub ok: bool,
}

/// The `github.status` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitHubStatus {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub accounts: Vec<GitHubAccount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub async fn github_status(tools: &dyn Toolbox) -> GitHubStatus {
    let mut status =
        GitHubStatus { state: "no-gh", version: None, accounts: Vec::new(), name: None, avatar: None, error: None };
    let Some(gh) = tools.locate("gh").await else { return status };
    let version_args = [s("--version")];
    let auth_args = [s("auth"), s("status"), s("--json"), s("hosts"), s("--hostname"), s("github.com")];
    let (said, auth) = tokio::join!(
        tools.run(&gh, &version_args, RunOptions::timeout(8000)),
        tools.run(&gh, &auth_args, RunOptions::timeout(15_000)),
    );
    status.version = Regex::new(r"gh version (\S+)").expect("pattern").captures(&said.stdout).map(|c| c[1].to_owned());
    match serde_json::from_str::<Value>(&auth.stdout) {
        Ok(parsed) => {
            let hosts = fields(fields(Some(&parsed)).get("hosts"));
            status.accounts = hosts
                .get("github.com")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|raw| {
                    let one = fields(Some(raw));
                    let login = str_of(one.get("login"));
                    (!login.is_empty()).then(|| GitHubAccount {
                        login: login.to_owned(),
                        active: one.get("active") == Some(&Value::Bool(true)),
                        ok: str_of(one.get("state")) == "success",
                    })
                })
                .collect();
        }
        Err(_) => {
            let why = format!("{}{}", auth.stderr, auth.stdout);
            if why.to_lowercase().contains("unknown flag") {
                let who = tools.run(&gh, &[s("api"), s("user"), s("--jq"), s(".login")], RunOptions::timeout(15_000)).await;
                let login = who.stdout.trim();
                if who.code == Some(0) && !login.is_empty() {
                    status.accounts = vec![GitHubAccount { login: login.to_owned(), active: true, ok: true }];
                } else if !signed_out(&format!("{}{}", who.stderr, who.stdout)) {
                    return GitHubStatus { state: "failed", error: Some(last_line(&who.stderr)), ..status };
                }
            } else if !signed_out(&why) && auth.code != Some(0) {
                return GitHubStatus { state: "failed", error: Some(last_line(&why)), ..status };
            }
        }
    }
    if !status.accounts.iter().find(|one| one.active).is_some_and(|one| one.ok) {
        return GitHubStatus { state: "signed-out", ..status };
    }
    let user = tools.run(&gh, &[s("api"), s("user")], RunOptions::timeout(15_000)).await;
    if let Ok(me) = serde_json::from_str::<Value>(&user.stdout) {
        let me = fields(Some(&me));
        let name = str_of(me.get("name"));
        status.name = (!name.is_empty()).then(|| name.to_owned());
        status.avatar = avatar_of(me.get("avatar_url"));
    }
    GitHubStatus { state: "ok", ..status }
}

/// Switches the active GitHub account; None when it worked.
pub async fn switch_github(tools: &dyn Toolbox, login: &str) -> Option<String> {
    let Some(gh) = tools.locate("gh").await else { return Some(s("The GitHub CLI isn’t installed.")) };
    if !Regex::new(r"^[A-Za-z0-9-]{1,39}$").expect("pattern").is_match(login) {
        return Some(s("That isn’t a GitHub account."));
    }
    let args = [s("auth"), s("switch"), s("--hostname"), s("github.com"), s("--user"), login.to_owned()];
    let done = tools.run(&gh, &args, RunOptions::timeout(15_000)).await;
    if done.code == Some(0) {
        return None;
    }
    let said = last_line(if done.stderr.is_empty() { &done.stdout } else { &done.stderr });
    Some(if said.is_empty() { s("gh couldn’t switch.") } else { said })
}

/// One step of signing in (`github.signin`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SignInStep {
    pub step: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SignInStep {
    fn step(step: &'static str) -> Self {
        SignInStep { step, code: None, url: None, error: None }
    }
    fn failed(error: impl Into<String>) -> Self {
        SignInStep { error: Some(error.into()), ..SignInStep::step("failed") }
    }
}

/// Signing in, at most one at a time host-wide: a new one stops the one before.
#[derive(Default)]
pub struct SignIns {
    current: StdMutex<Option<(u64, oneshot::Sender<()>)>>,
    serial: std::sync::atomic::AtomicU64,
}

/// Stops a sign-in (dropping it does not).
pub struct SignInStop {
    sign_ins: Arc<SignIns>,
    id: u64,
}

impl SignInStop {
    pub fn stop(self) {
        let mut current = self.sign_ins.current.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().is_some_and(|(id, _)| *id == self.id)
            && let Some((_, stop)) = current.take() {
                let _ = stop.send(());
            }
    }
}

/// How long a device code lasts.
const CODE_LIFETIME: Duration = Duration::from_secs(16 * 60);

impl SignIns {
    pub fn new() -> Arc<Self> {
        Arc::new(SignIns::default())
    }

    /// Starts `gh auth login --web`; each step goes to `tell`.
    pub fn start(
        self: &Arc<Self>,
        tools: Arc<dyn Toolbox>,
        tell: impl Fn(SignInStep) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync + 'static,
    ) -> SignInStop {
        let id = self.serial.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let (stop, mut stopped) = oneshot::channel();
        if let Some((_, before)) = self.current.lock().unwrap_or_else(|e| e.into_inner()).replace((id, stop)) {
            let _ = before.send(());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let finish = |me: &Arc<SignIns>| {
                let mut current = me.current.lock().unwrap_or_else(|e| e.into_inner());
                if current.as_ref().is_some_and(|(at, _)| *at == id) {
                    current.take();
                }
            };
            tell(SignInStep::step("starting")).await;
            let gh = tokio::select! {
                _ = &mut stopped => return,
                gh = tools.locate("gh") => gh,
            };
            let Some(gh) = gh else {
                finish(&me);
                tell(SignInStep::failed("The GitHub CLI isn’t installed.")).await;
                return;
            };
            let env = [("GH_PROMPT_DISABLED", "1"), ("GH_NO_UPDATE_NOTIFIER", "1"), ("NO_COLOR", "1")]
                .map(|(k, v)| (k.to_owned(), v.to_owned()));
            let args = [s("auth"), s("login"), s("--web"), s("--hostname"), s("github.com")];
            let Ok(mut child) = start_tool(&gh, &args, &env) else {
                finish(&me);
                tell(SignInStep::failed("gh couldn’t start.")).await;
                return;
            };
            child.stdin.take();
            let step = sign_in(&mut child, &mut stopped, &tell).await;
            finish(&me);
            match step {
                Some(step) => tell(step).await,
                None => child.stop().await,
            }
        });
        SignInStop { sign_ins: self.clone(), id }
    }
}

/// Reads gh's device code and waits for it to finish: the last step, or None when stopped.
async fn sign_in(
    child: &mut crate::spawn::Started,
    stopped: &mut oneshot::Receiver<()>,
    tell: &(impl Fn(SignInStep) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync),
) -> Option<SignInStep> {
    let code_pattern = Regex::new(r"(?i)one-time code:\s*([A-Z0-9]{4}-[A-Z0-9]{4})").expect("pattern");
    let page_pattern = Regex::new(r"(https://github\.com/login/device\S*)").expect("pattern");
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut said = String::new();
    let mut told = false;
    let mut exit = child.exit.clone();
    let deadline = tokio::time::sleep(CODE_LIFETIME);
    tokio::pin!(deadline);
    let mut a = [0u8; 4096];
    let mut b = [0u8; 4096];
    loop {
        let chunk: Option<Vec<u8>> = tokio::select! {
            _ = &mut *stopped => return None,
            _ = &mut deadline => {
                child.stop().await;
                return Some(SignInStep::failed("The code ran out. Start again for a new one."));
            }
            read = async { stdout.as_mut().unwrap().read(&mut a).await }, if stdout.is_some() => match read {
                Ok(0) | Err(_) => { stdout = None; None }
                Ok(n) => Some(a[..n].to_vec()),
            },
            read = async { stderr.as_mut().unwrap().read(&mut b).await }, if stderr.is_some() => match read {
                Ok(0) | Err(_) => { stderr = None; None }
                Ok(n) => Some(b[..n].to_vec()),
            },
            code = async { exit.wait_for(Option::is_some).await.ok().and_then(|r| *r) }, if stdout.is_none() && stderr.is_none() => {
                return Some(if code == Some(Some(0)) {
                    SignInStep::step("done")
                } else {
                    let line = last_line(&said);
                    SignInStep::failed(if line.is_empty() { s("The sign-in didn’t finish.") } else { line })
                });
            }
        };
        let Some(chunk) = chunk else { continue };
        said.push_str(&String::from_utf8_lossy(&chunk));
        if said.len() > 8000 {
            let mut at = said.len() - 8000;
            while !said.is_char_boundary(at) {
                at += 1;
            }
            said.drain(..at);
        }
        if told {
            continue;
        }
        if let Some(code) = code_pattern.captures(&said).map(|c| c[1].to_uppercase()) {
            told = true;
            let url = page_pattern.captures(&said).map_or_else(|| s("https://github.com/login/device"), |c| c[1].to_owned());
            tell(SignInStep { code: Some(code), url: Some(url), ..SignInStep::step("code") }).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fake::{FakeTools, ok};
    use serde_json::json;

    fn run(name: &str, conclusion: Option<&str>, status: &str) -> Value {
        json!({
            "__typename": "CheckRun",
            "name": name,
            "status": status,
            "conclusion": conclusion,
            "detailsUrl": format!("https://github.com/o/r/actions/runs/1/job/{name}"),
        })
    }

    fn answer(contexts: Vec<Value>) -> String {
        let pull_request = json!({
            "url": "https://github.com/o/r/pull/7",
            "body": "",
            "createdAt": "2026-12-13T00:00:00Z",
            "changedFiles": 1,
            "mergeable": "MERGEABLE",
            "commitCount": { "totalCount": 1 },
            "comments": { "totalCount": 0 },
            "labels": { "nodes": [] },
            "files": { "nodes": [] },
            "latestReviews": { "nodes": [] },
            "reviewRequests": { "nodes": [] },
            "last": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "nodes": contexts } } } }] },
        });
        json!({ "data": { "repository": { "pullRequest": pull_request } } }).to_string()
    }

    #[tokio::test]
    async fn counts_a_cancelled_job_as_failing() {
        let body = answer(vec![run("build", Some("SUCCESS"), "COMPLETED"), run("test", Some("CANCELLED"), "COMPLETED")]);
        let tools = FakeTools::new(move |_, _| ok(body.clone()));
        let detail = pull_request_detail(&tools, "o/r", 7.0).await.detail.unwrap();
        let states: Vec<_> = detail.checks.iter().map(|c| (c.name.as_str(), c.state)).collect();
        assert_eq!(states, vec![("test", "failing"), ("build", "passing")]);
        assert_eq!(detail.checks[0].url.as_deref(), Some("https://github.com/o/r/actions/runs/1/job/test"));
        assert_eq!(detail.created, 1_797_120_000_000.0);
    }

    #[tokio::test]
    async fn reads_every_finished_conclusion_the_way_the_server_summary_folds_it() {
        let body = answer(vec![
            run("ok", Some("SUCCESS"), "COMPLETED"),
            run("skip", Some("SKIPPED"), "COMPLETED"),
            run("neutral", Some("NEUTRAL"), "COMPLETED"),
            run("stale", Some("STALE"), "COMPLETED"),
            run("fail", Some("FAILURE"), "COMPLETED"),
            run("timeout", Some("TIMED_OUT"), "COMPLETED"),
            run("action", Some("ACTION_REQUIRED"), "COMPLETED"),
            run("startup", Some("STARTUP_FAILURE"), "COMPLETED"),
            run("cancel", Some("CANCELLED"), "COMPLETED"),
            run("queued", None, "QUEUED"),
            json!({ "__typename": "StatusContext", "context": "ci/error", "state": "ERROR" }),
            json!({ "__typename": "StatusContext", "context": "ci/wait", "state": "EXPECTED" }),
        ]);
        let tools = FakeTools::new(move |_, _| ok(body.clone()));
        let detail = pull_request_detail(&tools, "o/r", 7.0).await.detail.unwrap();
        let state: HashMap<&str, &str> = detail.checks.iter().map(|c| (c.name.as_str(), c.state)).collect();
        let expect: HashMap<&str, &str> = [
            ("ok", "passing"),
            ("skip", "skipped"),
            ("neutral", "skipped"),
            ("stale", "skipped"),
            ("fail", "failing"),
            ("timeout", "failing"),
            ("action", "failing"),
            ("startup", "failing"),
            ("cancel", "failing"),
            ("queued", "pending"),
            ("ci/error", "failing"),
            ("ci/wait", "pending"),
        ]
        .into_iter()
        .collect();
        assert_eq!(state, expect);
    }

    #[tokio::test]
    async fn hands_gh_the_git_guards_for_the_checkout() {
        let tools = FakeTools::new(|_, _| ok(""));
        let project = std::env::temp_dir();
        assert_eq!(checkout_pull_request(&tools, &project, "owner/repo", 7.0).await, None);
        let (args, options) = tools.calls().remove(0);
        assert_eq!(args, vec!["pr", "checkout", "7", "--repo", "owner/repo"]);
        assert_eq!(options.cwd.as_deref(), Some(project.as_path()));
        let env: HashMap<String, String> = options.env.into_iter().collect();
        assert_eq!(env["GIT_CONFIG_KEY_0"], "core.fsmonitor");
        assert_eq!(env["GIT_CONFIG_VALUE_0"], "false");
        assert_eq!(env["GIT_CONFIG_KEY_1"], "core.hooksPath");
        assert_eq!(checkout_pull_request(&tools, &project, "not a repo", 7.0).await.as_deref(), Some("That isn’t a pull request."));
        assert_eq!(checkout_pull_request(&tools, &project, "o/r", 1.5).await.as_deref(), Some("That isn’t a pull request."));
    }

    #[test]
    fn reads_github_remotes() {
        assert_eq!(repo_of("git@github.com:Owner/Repo.git\n").as_deref(), Some("owner/repo"));
        assert_eq!(repo_of("https://github.com/o/r").as_deref(), Some("o/r"));
        assert_eq!(repo_of("https://gitlab.com/o/r.git"), None);
    }

    #[test]
    fn tidies_a_pull_request_body() {
        let body = "Hi<!-- hidden -->\r\n<details><summary>More</summary>x<br/>y</details>\n\n\n\n<img src=a>end";
        assert_eq!(body_of(body), "Hi\nMorex\ny\n\nend");
    }

    #[test]
    fn parses_iso_times_as_date_parse_does() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_time("2026-12-13T00:00:00.5Z"), Some(1_797_120_000_500.0));
        assert_eq!(parse_time("2026-12-13T01:00:00+01:00"), Some(1_797_120_000_000.0));
        assert_eq!(parse_time(""), None);
    }

    #[tokio::test]
    async fn lists_pull_requests_mine_and_reviewing_with_their_folders() {
        let pr = |url: &str, updated: &str| {
            json!({
                "url": url, "number": 1, "title": "t", "state": "OPEN", "isDraft": false,
                "updatedAt": updated, "repository": { "nameWithOwner": "O/R" },
                "author": { "login": "me", "avatarUrl": "https://evil.example/a.png" },
                "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "FAILURE" } } }] },
            })
        };
        let mine = json!({ "data": { "search": { "nodes": [pr("https://github.com/O/R/pull/1", "2026-01-01T00:00:00Z")] } } }).to_string();
        let reviewing = json!({ "data": { "search": { "nodes": [
            pr("https://github.com/O/R/pull/1", "2026-01-01T00:00:00Z"),
            pr("https://github.com/O/R/pull/2", "2026-02-01T00:00:00Z"),
        ] } } })
        .to_string();
        let none = json!({ "data": { "search": { "nodes": [] } } }).to_string();
        let tools = FakeTools::new(move |args, _| {
            let query = args.iter().find(|a| a.starts_with("q=")).cloned().unwrap_or_default();
            if args.contains(&s(".login")) {
                ok("me\n")
            } else if query.contains("review-requested") {
                ok(reviewing.clone())
            } else if query.contains("is:closed") {
                ok(none.clone())
            } else {
                ok(mine.clone())
            }
        });
        let list = list_pull_requests(&tools, &crate::git::Git::with_locator(|| None), &[]).await;
        assert_eq!(list.state, "ok");
        assert_eq!(list.login.as_deref(), Some("me"));
        let shape: Vec<_> = list.prs.iter().map(|p| (p.url.as_str(), p.mine, p.reviewing, p.checks)).collect();
        assert_eq!(
            shape,
            vec![
                ("https://github.com/O/R/pull/2", false, true, "failing"),
                ("https://github.com/O/R/pull/1", true, true, "failing"),
            ]
        );
        assert_eq!(list.prs[0].avatar, None);
    }

    #[tokio::test]
    async fn says_signed_out_and_missing() {
        let tools = FakeTools::new(|_, _| ToolRunOut::signed_out());
        assert_eq!(list_pull_requests(&tools, &crate::git::Git::with_locator(|| None), &[]).await.state, "signed-out");
        let missing = FakeTools::missing();
        assert_eq!(list_pull_requests(&missing, &crate::git::Git::with_locator(|| None), &[]).await.state, "no-gh");
        assert_eq!(github_status(&missing).await.state, "no-gh");
    }

    struct ToolRunOut;
    impl ToolRunOut {
        fn signed_out() -> crate::tools::ToolRun {
            crate::tools::ToolRun { code: Some(4), stdout: String::new(), stderr: "To get started, run: gh auth login".into() }
        }
    }

    #[tokio::test]
    async fn reads_accounts_from_auth_status() {
        let tools = FakeTools::new(|args, _| {
            if args == [s("--version")] {
                ok("gh version 2.60.0 (2024-10-01)\n")
            } else if args.first().map(String::as_str) == Some("auth") {
                ok(json!({ "hosts": { "github.com": [
                    { "login": "me", "active": true, "state": "success" },
                    { "login": "work", "active": false, "state": "success" },
                ] } })
                .to_string())
            } else {
                ok(json!({ "name": "Me", "avatar_url": "https://avatars.githubusercontent.com/u/1" }).to_string())
            }
        });
        let status = github_status(&tools).await;
        assert_eq!(status.state, "ok");
        assert_eq!(status.version.as_deref(), Some("2.60.0"));
        assert_eq!(status.accounts.len(), 2);
        assert_eq!(status.name.as_deref(), Some("Me"));
        assert_eq!(status.avatar.as_deref(), Some("https://avatars.githubusercontent.com/u/1"));
    }
}
