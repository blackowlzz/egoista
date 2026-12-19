//! The side panel's files and changes: folder listings, the file viewer, edits, and git's
//! view of a folder (branch, changes, patches).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::collate;
use crate::git::{Git, GitOptions};

const GIT_TIMEOUT: Duration = Duration::from_millis(6000);
/// `git.read`'s budget (index.ts).
const GIT_READ_TIMEOUT: Duration = Duration::from_millis(4000);
const HIDDEN: [&str; 4] = [".git", ".DS_Store", "Thumbs.db", "desktop.ini"];
const TEXT_CAP: usize = 400_000;
const IMAGE_CAP: u64 = 8_000_000;
const PATCH_CAP: usize = 600_000;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const FILES_CAP: usize = 20_000;
const SKIPPED: [&str; 10] = [
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    "coverage",
    "Pods",
    "DerivedData",
    "__pycache__",
    "venv",
];

fn image_mime(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// One entry of a folder listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub dir: bool,
    pub ignored: bool,
}

/// A folder's entries for `fs.entries`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Listing {
    pub entries: Vec<FileEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

async fn ignored_in(git: &Git, path: &Path, entries: &[(String, bool)]) -> HashSet<String> {
    if entries.is_empty() {
        return HashSet::new();
    }
    let mut args = vec!["check-ignore".to_owned(), "--".to_owned()];
    args.extend(entries.iter().map(|(name, dir)| if *dir { format!("{name}/") } else { name.clone() }));
    let out = git.output(&args, path, GIT_TIMEOUT).await;
    out.split('\n')
        .filter(|l| !l.is_empty())
        .map(|line| line.strip_suffix('/').unwrap_or(line).to_owned())
        .collect()
}

/// A folder's entries, folders first, with what git ignores marked.
pub async fn list_folder(git: &Git, path: &Path) -> Listing {
    let owned = path.to_owned();
    let found = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<(String, bool)>> {
        let mut shown = Vec::new();
        for entry in std::fs::read_dir(&owned)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if HIDDEN.contains(&name.as_str()) {
                continue;
            }
            let kind = entry.file_type()?;
            let dir = if kind.is_symlink() {
                std::fs::metadata(entry.path()).map(|m| m.is_dir()).unwrap_or(false)
            } else {
                kind.is_dir()
            };
            shown.push((name, dir));
        }
        Ok(shown)
    })
    .await;
    let shown = match found {
        Ok(Ok(shown)) => shown,
        Ok(Err(error)) => return Listing { entries: Vec::new(), error: Some(error.to_string()) },
        Err(error) => return Listing { entries: Vec::new(), error: Some(error.to_string()) },
    };
    let ignored = ignored_in(git, path, &shown).await;
    let mut entries: Vec<FileEntry> = shown
        .into_iter()
        .map(|(name, dir)| FileEntry { ignored: ignored.contains(&name), name, dir })
        .collect();
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| collate::natural(&a.name, &b.name)));
    Listing { entries, error: None }
}

/// Every file under a folder for `fs.all`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AllFiles {
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn capped_files(files: Vec<String>, more: bool) -> AllFiles {
    if more || files.len() > FILES_CAP {
        let mut files = files;
        files.truncate(FILES_CAP);
        AllFiles { files, truncated: true }
    } else {
        AllFiles { files, truncated: false }
    }
}

/// Every file of a folder: git's list (tracked and not ignored) in a repository, else a walk
/// that skips build output and hidden folders. At most 20,000.
pub async fn list_all_files(git: &Git, path: &Path) -> AllFiles {
    // One git call: `ls-files` fails outside a work tree, which is when the walk takes over.
    let options = GitOptions::new(path, GIT_TIMEOUT).max_buffer(32 * 1024 * 1024);
    let args = ["ls-files", "--cached", "--others", "--exclude-standard", "-z"];
    if let Ok(out) = git.run(&args, &options).await {
        let mut seen = HashSet::new();
        let files: Vec<String> = out
            .stdout
            .split('\0')
            .filter(|f| !f.is_empty() && seen.insert(*f))
            .map(str::to_owned)
            .collect();
        return capped_files(files, false);
    }
    let root = path.to_owned();
    tokio::task::spawn_blocking(move || walk_files(&root)).await.unwrap_or_default()
}

fn walk_files(root: &Path) -> AllFiles {
    let mut files = Vec::new();
    let mut queue: VecDeque<String> = VecDeque::from([String::new()]);
    while files.len() < FILES_CAP {
        let Some(folder) = queue.pop_front() else { break };
        let Ok(found) = std::fs::read_dir(if folder.is_empty() { root.to_owned() } else { root.join(&folder) })
        else {
            continue;
        };
        for entry in found.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if HIDDEN.contains(&name.as_str()) {
                continue;
            }
            let at = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if !SKIPPED.contains(&name.as_str()) && !name.starts_with('.') {
                    queue.push_back(at);
                }
            } else if kind.is_file() {
                files.push(at);
            }
        }
    }
    let more = !queue.is_empty() || files.len() >= FILES_CAP;
    capped_files(files, more)
}

/// A file as the viewer shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ViewedFile {
    Missing {
        size: u64,
    },
    Image {
        size: u64,
        #[serde(serialize_with = "as_bytes")]
        data: Vec<u8>,
        mime: String,
    },
    Binary {
        size: u64,
    },
    Text {
        size: u64,
        text: String,
        truncated: bool,
        mtime: f64,
    },
}

pub(crate) fn as_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    crate::bytes_value(bytes).serialize(serializer)
}

/// A file for the viewer: an image (up to 8 MB) as bytes, text (its first 400 KB), or just
/// that it's binary or missing.
pub async fn read_for_view(path: &Path) -> ViewedFile {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || read_for_view_now(&path))
        .await
        .unwrap_or(ViewedFile::Missing { size: 0 })
}

fn read_for_view_now(path: &Path) -> ViewedFile {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else { return ViewedFile::Missing { size: 0 } };
    let size = meta.len();
    let mtime = crate::mtime_ms(&meta);
    if let Some(mime) = image_mime(path)
        && size <= IMAGE_CAP {
            return match std::fs::read(path) {
                Ok(data) => ViewedFile::Image { size, data, mime: mime.to_owned() },
                Err(_) => ViewedFile::Missing { size: 0 },
            };
        }
    let Ok(file) = std::fs::File::open(path) else { return ViewedFile::Missing { size: 0 } };
    let mut buffer = Vec::with_capacity((size as usize).min(TEXT_CAP));
    if file.take(TEXT_CAP as u64).read_to_end(&mut buffer).is_err() {
        return ViewedFile::Missing { size: 0 };
    }
    if looks_binary(&buffer) {
        return ViewedFile::Binary { size };
    }
    ViewedFile::Text {
        size,
        text: String::from_utf8_lossy(&buffer).into_owned(),
        truncated: size > TEXT_CAP as u64,
        mtime,
    }
}

/// What an edit came to (`fs.done`).
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Done {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<f64>,
}

impl Done {
    pub fn ok() -> Self {
        Done { ok: true, ..Done::default() }
    }
    pub fn error(error: impl Into<String>) -> Self {
        Done { ok: false, error: Some(error.into()), mtime: None }
    }
    fn failed(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Done::error("exists")
        } else {
            Done::error(error.to_string())
        }
    }
}

async fn taken(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok()
}

/// Writes a file the viewer edited. With `mtime`, only when it hasn't changed on disk since
/// it was read (else `changed`).
pub async fn write_text(path: &Path, text: &str, mtime: Option<f64>) -> Done {
    if let Some(mtime) = mtime
        && let Ok(meta) = tokio::fs::metadata(path).await
            && (crate::mtime_ms(&meta) - mtime).abs() > 1.0 {
                return Done::error("changed");
            }
    if let Err(error) = tokio::fs::write(path, text).await {
        return Done::failed(error);
    }
    match tokio::fs::metadata(path).await {
        Ok(meta) => Done { ok: true, error: None, mtime: Some(crate::mtime_ms(&meta)) },
        Err(error) => Done::failed(error),
    }
}

/// Makes a new file or folder, and the folders above it.
pub async fn create_entry(path: &Path, dir: bool) -> Done {
    if taken(path).await {
        return Done::error("exists");
    }
    let folder = if dir { path } else { path.parent().unwrap_or(path) };
    if let Err(error) = tokio::fs::create_dir_all(folder).await {
        return Done::failed(error);
    }
    if !dir
        && let Err(error) = tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await {
            return Done::failed(error);
        }
    Done::ok()
}

/// Renames or moves an entry; a rename that only changes case is allowed onto itself.
pub async fn rename_entry(from: &Path, to: &Path) -> Done {
    let same = from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
    if !same && taken(to).await {
        return Done::error("exists");
    }
    if let Some(parent) = to.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await {
            return Done::failed(error);
        }
    match tokio::fs::rename(from, to).await {
        Ok(()) => Done::ok(),
        Err(error) => Done::failed(error),
    }
}

/// Copies a file or a folder with all it holds, never onto something that's there.
pub async fn copy_entry(from: &Path, to: &Path) -> Done {
    if taken(to).await {
        return Done::error("exists");
    }
    let (from, to) = (from.to_owned(), to.to_owned());
    match tokio::task::spawn_blocking(move || copy_tree(&from, &to)).await {
        Ok(Ok(())) => Done::ok(),
        Ok(Err(error)) => Done::failed(error),
        Err(error) => Done::error(error.to_string()),
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    if meta.file_type().is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(from)?, to);
    }
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.set_permissions(meta.permissions())?;
    Ok(())
}

/// How a file changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

/// One changed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub status: ChangeStatus,
    pub added: u64,
    pub removed: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
}

/// A folder's changes (`git.changes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changes {
    pub repo: bool,
    pub root: String,
    pub branch: Option<String>,
    pub files: Vec<Change>,
    /// `missing`: git couldn't be found, so `repo: false` says nothing about the folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<&'static str>,
}

fn lines_in(path: &Path) -> Option<u64> {
    let Ok(bytes) = std::fs::read(path) else { return Some(0) };
    if looks_binary(&bytes) {
        return None;
    }
    if bytes.is_empty() {
        return Some(0);
    }
    let lines = bytes.iter().filter(|b| **b == b'\n').count() as u64;
    Some(if bytes.last() == Some(&b'\n') { lines } else { lines + 1 })
}

async fn base_of(git: &Git, root: &Path) -> &'static str {
    let head = git.output(&["rev-parse", "--verify", "-q", "HEAD"], root, GIT_TIMEOUT).await;
    if head.trim().is_empty() { EMPTY_TREE } else { "HEAD" }
}

#[derive(Debug, Clone, Copy)]
struct Count {
    added: u64,
    removed: u64,
    binary: bool,
}

fn numstat_counts(numstat: &str) -> HashMap<String, Count> {
    let mut counts = HashMap::new();
    let stats: Vec<&str> = numstat.split('\0').collect();
    let mut i = 0;
    while i < stats.len() {
        let head = stats[i];
        if head.is_empty() {
            i += 1;
            continue;
        }
        let mut parts = head.split('\t');
        let added = parts.next().unwrap_or("0");
        let removed = parts.next().unwrap_or("0");
        let name = parts.next().unwrap_or("");
        let file = if name.is_empty() {
            // A rename: `added<TAB>removed<TAB>\0from\0to`.
            i += 2;
            stats.get(i).copied().unwrap_or("")
        } else {
            name
        };
        counts.insert(
            file.to_owned(),
            Count {
                added: added.parse().unwrap_or(0),
                removed: removed.parse().unwrap_or(0),
                binary: added == "-",
            },
        );
        i += 1;
    }
    counts
}

/// Status entries from `git status --porcelain=v2 --branch -z`: the branch, whether HEAD has a
/// commit, and each changed path as (X, Y, file, from).
struct Status {
    branch: Option<String>,
    born: bool,
    entries: Vec<(char, char, String, Option<String>)>,
}

fn parse_status(out: &str) -> Status {
    let mut status = Status { branch: None, born: true, entries: Vec::new() };
    let items: Vec<&str> = out.split('\0').collect();
    let mut i = 0;
    while i < items.len() {
        let item = items[i];
        i += 1;
        if let Some(rest) = item.strip_prefix("# branch.oid ") {
            status.born = rest.trim() != "(initial)";
            continue;
        }
        if let Some(rest) = item.strip_prefix("# branch.head ") {
            let head = rest.trim();
            status.branch = (head != "(detached)" && !head.is_empty()).then(|| head.to_owned());
            continue;
        }
        let mut chars = item.chars();
        let (Some(kind), Some(' ')) = (chars.next(), chars.next()) else { continue };
        match kind {
            '?' => status.entries.push(('?', '?', item[2..].to_owned(), None)),
            '1' | '2' | 'u' => {
                let fields = match kind {
                    '1' => 8,
                    '2' => 9,
                    _ => 10,
                };
                let parts: Vec<&str> = item.splitn(fields + 1, ' ').collect();
                let Some(file) = parts.get(fields) else { continue };
                let xy: Vec<char> = parts.get(1).map(|s| s.chars().collect()).unwrap_or_default();
                let (x, y) = (xy.first().copied().unwrap_or('.'), xy.get(1).copied().unwrap_or('.'));
                let from = if kind == '2' {
                    let from = items.get(i).map(|s| (*s).to_owned());
                    i += 1;
                    from
                } else {
                    None
                };
                status.entries.push((x, y, (*file).to_owned(), from));
            }
            _ => {}
        }
    }
    status
}

fn kind_of(x: char, y: char) -> ChangeStatus {
    if x == '?' {
        ChangeStatus::Untracked
    } else if x == 'D' || y == 'D' {
        ChangeStatus::Deleted
    } else if x == 'R' {
        ChangeStatus::Renamed
    } else if x == 'A' || x == 'C' {
        ChangeStatus::Added
    } else {
        ChangeStatus::Modified
    }
}

/// A folder's changes against its last commit, with lines added and removed.
///
/// Three git calls: the repository's root, then status (with the branch and whether HEAD has a
/// commit, so no separate `symbolic-ref` or `rev-parse HEAD`) and the line counts together.
pub async fn read_changes(git: &Git, path: &Path) -> Changes {
    let root = git.output(&["rev-parse", "--show-toplevel"], path, GIT_TIMEOUT).await;
    let root = root.trim();
    if root.is_empty() {
        // Without git every folder reads as no repository; say which it is.
        let missing = git.file().is_none();
        return Changes {
            repo: false,
            root: path.to_string_lossy().into_owned(),
            branch: None,
            files: Vec::new(),
            git: missing.then_some("missing"),
        };
    }
    let root_path = PathBuf::from(root);
    let status_args = ["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"];
    let numstat_args = ["diff", "--numstat", "-z", "HEAD"];
    let (status, numstat) = tokio::join!(
        git.output(&status_args, &root_path, GIT_TIMEOUT),
        git.output(&numstat_args, &root_path, GIT_TIMEOUT),
    );
    let status = parse_status(&status);
    let numstat = if status.born {
        numstat
    } else {
        git.output(&["diff", "--numstat", "-z", EMPTY_TREE], &root_path, GIT_TIMEOUT).await
    };
    let counts = numstat_counts(&numstat);
    let mut files = Vec::new();
    let mut untracked = Vec::new();
    for (x, y, file, from) in status.entries {
        if x == '!' {
            continue;
        }
        let status = kind_of(x, y);
        let from = if x == 'R' || x == 'C' { from } else { None };
        let mut change = Change { file, from, status, added: 0, removed: 0, binary: false };
        if let Some(count) = counts.get(&change.file) {
            change.added = count.added;
            change.removed = count.removed;
            change.binary = count.binary;
        } else if status == ChangeStatus::Untracked {
            untracked.push(files.len());
        }
        files.push(change);
    }
    if !untracked.is_empty() {
        let paths: Vec<PathBuf> = untracked.iter().map(|at| root_path.join(&files[*at].file)).collect();
        let lines = tokio::task::spawn_blocking(move || paths.iter().map(|p| lines_in(p)).collect::<Vec<_>>())
            .await
            .unwrap_or_default();
        for (at, lines) in untracked.into_iter().zip(lines) {
            match lines {
                None => files[at].binary = true,
                Some(lines) => files[at].added = lines,
            }
        }
    }
    files.sort_by(|a, b| collate::natural(&a.file, &b.file));
    Changes { repo: true, root: root.to_owned(), branch: status.branch, files, git: None }
}

/// Starts a repository on branch main in a folder that is in none ("Start a repository
/// here"). A git older than 2.28 has no `-b`: it starts on its own default branch.
pub async fn start_repository(git: &Git, path: &Path) -> Done {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Done::error("That isn’t a folder."),
        Err(_) => return Done::error("That folder isn’t there any more."),
    }
    if git.file().is_none() {
        return Done::error("Git isn’t installed.");
    }
    if !git.output(&["rev-parse", "--show-toplevel"], path, GIT_TIMEOUT).await.trim().is_empty() {
        return Done::error("This folder is already in a repository.");
    }
    let options = GitOptions::new(path, GIT_TIMEOUT);
    if git.run(&["init", "-b", "main"], &options).await.is_ok() {
        return Done::ok();
    }
    match git.run(&["init"], &options).await {
        Ok(_) => Done::ok(),
        Err(error) => {
            let said = error.stderr().trim();
            Done::error(if said.is_empty() { "git couldn’t start a repository here." } else { said })
        }
    }
}

/// A change's patch (`git.patch`): None for a binary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Patch {
    pub patch: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn capped(patch: String) -> Patch {
    if patch.len() <= PATCH_CAP {
        return Patch { patch: Some(patch), truncated: false };
    }
    let mut end = PATCH_CAP;
    while !patch.is_char_boundary(end) {
        end -= 1;
    }
    let cut = patch[..end].rfind('\n').unwrap_or(0);
    Patch { patch: Some(patch[..cut].to_owned()), truncated: true }
}

/// The patch of one change: an untracked file as all added, else git's diff against the last
/// commit (from the first hunk on).
pub async fn read_patch(git: &Git, root: &Path, change: &Change) -> Patch {
    if change.status == ChangeStatus::Untracked {
        let Ok(bytes) = tokio::fs::read(root.join(&change.file)).await else {
            return Patch { patch: Some(String::new()), truncated: false };
        };
        if looks_binary(&bytes) {
            return Patch { patch: None, truncated: false };
        }
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let lines: Vec<&str> = if text.is_empty() { Vec::new() } else { text.split('\n').collect() };
        let body: Vec<String> = lines.iter().map(|line| format!("+{line}")).collect();
        return capped(format!("@@ -0,0 +1,{} @@\n{}", lines.len(), body.join("\n")));
    }
    let mut args = vec!["diff".to_owned(), "-M".to_owned(), "HEAD".to_owned(), "--".to_owned()];
    if let Some(from) = &change.from {
        args.push(from.clone());
    }
    args.push(change.file.clone());
    let options = GitOptions::new(root, GIT_TIMEOUT).max_buffer(32 * 1024 * 1024);
    // Most repositories have a commit: diff against HEAD first, and look at the base only when
    // that fails.
    let out = match git.run(&args, &options).await {
        Ok(out) => out.stdout,
        Err(error) => {
            if base_of(git, root).await == EMPTY_TREE {
                args[2] = EMPTY_TREE.to_owned();
                git.output(&args, root, GIT_TIMEOUT).await
            } else {
                error.stdout().to_owned()
            }
        }
    };
    if out.starts_with("Binary files ") || out.contains("\nBinary files ") {
        return Patch { patch: None, truncated: false };
    }
    match out.find("\n@@") {
        Some(start) => capped(out[start + 1..].to_owned()),
        None => capped(String::new()),
    }
}

/// A folder's branch and branches (`git.info`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GitInfo {
    pub branch: Option<String>,
    pub branches: Vec<String>,
}

/// The branch a folder is on and its other branches; both asked at once.
pub async fn read_git(git: &Git, path: &Path) -> GitInfo {
    let options = GitOptions::new(path, GIT_READ_TIMEOUT);
    let (listed, branch) = tokio::join!(
        git.run(&["branch", "--format=%(refname:short)"], &options),
        git.run(&["symbolic-ref", "--short", "-q", "HEAD"], &options),
    );
    let Ok(listed) = listed else { return GitInfo::default() };
    let listed = listed.stdout.trim();
    let mut branches: Vec<String> =
        if listed.is_empty() { Vec::new() } else { listed.split('\n').filter(|b| !b.is_empty()).map(str::to_owned).collect() };
    let branch = branch.map(|out| out.stdout.trim().to_owned()).unwrap_or_default();
    if !branch.is_empty() && !branches.contains(&branch) {
        branches.insert(0, branch.clone());
    }
    GitInfo { branch: (!branch.is_empty()).then_some(branch), branches }
}

/// A path as the window shows it: under home as `~/…`.
pub fn display(path: &str) -> String {
    let home = crate::home_dir();
    let home = home.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    if path == home || path.starts_with(&format!("{home}{sep}")) {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_owned()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testkit::{FakeGit, no_git};

    #[tokio::test]
    async fn degrades_the_panel_the_way_it_does_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let changes = read_changes(&no_git(), dir.path()).await;
        assert_eq!(
            changes,
            Changes {
                repo: false,
                root: dir.path().to_string_lossy().into_owned(),
                branch: None,
                files: vec![],
                git: Some("missing"),
            }
        );
        let all = list_all_files(&no_git(), &dir.path().join("missing")).await;
        assert_eq!(all, AllFiles::default());
    }

    #[tokio::test]
    async fn says_nothing_about_git_for_a_folder_outside_any_repository() {
        let fake = FakeGit::new("echo 'fatal: not a git repository' >&2; exit 128");
        let dir = tempfile::tempdir().unwrap();
        let changes = read_changes(&fake.git(), dir.path()).await;
        assert!(!changes.repo);
        assert_eq!(changes.git, None);
        let json = serde_json::to_value(&changes).unwrap();
        assert!(json.get("git").is_none());
    }

    #[tokio::test]
    async fn guards_every_git_command_the_changes_panel_runs_diffs_included() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let fake = FakeGit::new(&format!(
            "case \"$*\" in *--show-toplevel*) echo '{root}';; esac; exit 0"
        ));
        let git = fake.git();
        read_changes(&git, dir.path()).await;
        let change = Change {
            file: "a.ts".into(),
            from: None,
            status: ChangeStatus::Modified,
            added: 1,
            removed: 0,
            binary: false,
        };
        read_patch(&git, dir.path(), &change).await;
        let calls = fake.calls();
        assert!(calls.len() >= 3);
        for (_, args) in &calls {
            assert_eq!(&args[..4], &crate::git::tests::GUARD_ARGS);
        }
        let diffs: Vec<_> = calls.iter().filter(|(_, a)| a[4] == "diff").collect();
        assert_eq!(diffs.len(), 2);
        for (_, args) in diffs {
            assert_eq!(&args[5..7], &["--no-ext-diff", "--no-textconv"]);
        }
    }

    #[tokio::test]
    async fn starts_a_repository_on_main_guarded_by_full_path() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("case \"$*\" in *rev-parse*) exit 128;; esac; exit 0");
        assert_eq!(start_repository(&fake.git(), dir.path()).await, Done::ok());
        let calls = fake.calls();
        let (cwd, args) = calls.last().unwrap();
        assert_eq!(cwd, &crate::testkit::canonical(dir.path()));
        assert_eq!(&args[4..], &["init", "-b", "main"]);
    }

    #[tokio::test]
    async fn falls_back_to_a_plain_init_on_a_git_without_b() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("case \"$*\" in *rev-parse*|*' -b '*) echo unknown >&2; exit 128;; esac; exit 0");
        assert_eq!(start_repository(&fake.git(), dir.path()).await, Done::ok());
        assert_eq!(fake.commands().last().unwrap(), &vec!["init".to_owned()]);
    }

    #[tokio::test]
    async fn starts_nothing_inside_a_repository_without_git_or_in_a_folder_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeGit::new(&format!("echo '{}'", dir.path().display()));
        assert!(!start_repository(&fake.git(), dir.path()).await.ok);
        assert!(!fake.commands().iter().any(|c| c.contains(&"init".to_owned())));
        assert_eq!(start_repository(&no_git(), dir.path()).await, Done::error("Git isn’t installed."));
        assert!(!start_repository(&fake.git(), &dir.path().join("gone")).await.ok);
    }

    fn git_available() -> Option<Git> {
        let git = Git::system();
        git.file().map(|_| git)
    }

    async fn real_repo(git: &Git) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let options = GitOptions::new(dir.path(), Duration::from_secs(10));
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
        ] {
            git.run(&args, &options).await.unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn reads_real_changes() {
        let Some(git) = git_available() else { return };
        let dir = real_repo(&git).await;
        let options = GitOptions::new(dir.path(), Duration::from_secs(10));
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        // Before the first commit: everything is untracked, against the empty tree.
        let before = read_changes(&git, dir.path()).await;
        assert_eq!(before.branch.as_deref(), Some("main"));
        assert_eq!(before.files[0].status, ChangeStatus::Untracked);
        assert_eq!(before.files[0].added, 2);

        git.run(&["add", "."], &options).await.unwrap();
        git.run(&["commit", "-q", "-m", "one"], &options).await.unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\nthree\nfour\n").unwrap();
        std::fs::write(dir.path().join("file10.txt"), "x").unwrap();
        std::fs::write(dir.path().join("file2.bin"), b"\0\x01").unwrap();
        git.run(&["mv", "a.txt", "b.txt"], &options).await.unwrap();
        let changes = read_changes(&git, dir.path()).await;
        assert!(changes.repo);
        let names: Vec<_> = changes.files.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(names, vec!["b.txt", "file2.bin", "file10.txt"]);
        let renamed = &changes.files[0];
        assert_eq!(renamed.status, ChangeStatus::Renamed);
        assert_eq!(renamed.from.as_deref(), Some("a.txt"));
        assert!(changes.files[1].binary);
        assert_eq!(changes.files[2].added, 1);

        let patch = read_patch(&git, dir.path(), renamed).await;
        let text = patch.patch.unwrap();
        assert!(text.starts_with("@@"), "{text}");
        assert!(text.contains("+three"));
        let untracked = read_patch(&git, dir.path(), &changes.files[2]).await;
        assert_eq!(untracked.patch.as_deref(), Some("@@ -0,0 +1,1 @@\n+x"));
        assert_eq!(read_patch(&git, dir.path(), &changes.files[1]).await.patch, None);

        let info = read_git(&git, dir.path()).await;
        assert_eq!(info, GitInfo { branch: Some("main".into()), branches: vec!["main".into()] });
        let listed = list_all_files(&git, dir.path()).await;
        assert!(listed.files.contains(&"b.txt".to_owned()));
    }

    #[tokio::test]
    async fn lists_a_folder_folders_first_and_marks_what_git_ignores() {
        let Some(git) = git_available() else { return };
        let dir = real_repo(&git).await;
        std::fs::write(dir.path().join(".gitignore"), "skip.log\n").unwrap();
        std::fs::write(dir.path().join("skip.log"), "").unwrap();
        std::fs::write(dir.path().join("b10"), "").unwrap();
        std::fs::write(dir.path().join("b9"), "").unwrap();
        std::fs::create_dir(dir.path().join("zdir")).unwrap();
        let listing = list_folder(&git, dir.path()).await;
        let names: Vec<_> = listing.entries.iter().map(|e| (e.name.as_str(), e.dir, e.ignored)).collect();
        assert_eq!(
            names,
            vec![
                ("zdir", true, false),
                (".gitignore", false, false),
                ("b9", false, false),
                ("b10", false, false),
                ("skip.log", false, true)
            ]
        );
    }

    #[tokio::test]
    async fn walks_a_plain_folder_skipping_build_output() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/x")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::write(dir.path().join("src/deep/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("node_modules/x/i.js"), "").unwrap();
        std::fs::write(dir.path().join(".hidden/h"), "").unwrap();
        std::fs::write(dir.path().join("top"), "").unwrap();
        let mut all = list_all_files(&no_git(), dir.path()).await;
        all.files.sort();
        assert_eq!(all.files, vec!["src/deep/a.rs", "top"]);
        assert!(!all.truncated);
    }

    #[tokio::test]
    async fn edits_files_and_refuses_what_changed_or_exists() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deep/new.txt");
        assert_eq!(create_entry(&file, false).await, Done::ok());
        assert_eq!(create_entry(&file, false).await, Done::error("exists"));
        let written = write_text(&file, "hello", None).await;
        assert!(written.ok);
        let mtime = written.mtime.unwrap();
        assert_eq!(write_text(&file, "again", Some(mtime - 5000.0)).await, Done::error("changed"));
        assert!(write_text(&file, "again", Some(mtime)).await.ok);
        match read_for_view(&file).await {
            ViewedFile::Text { text, truncated, size, .. } => {
                assert_eq!((text.as_str(), truncated, size), ("again", false, 5));
            }
            other => panic!("{other:?}"),
        }
        let copy = dir.path().join("copy");
        assert_eq!(copy_entry(&dir.path().join("deep"), &copy).await, Done::ok());
        assert_eq!(copy_entry(&dir.path().join("deep"), &copy).await, Done::error("exists"));
        assert_eq!(std::fs::read_to_string(copy.join("new.txt")).unwrap(), "again");
        assert_eq!(rename_entry(&copy, &dir.path().join("deep")).await, Done::error("exists"));
        assert_eq!(rename_entry(&copy, &dir.path().join("moved/here")).await, Done::ok());
        assert!(dir.path().join("moved/here/new.txt").exists());
        assert_eq!(read_for_view(&dir.path().join("nope")).await, ViewedFile::Missing { size: 0 });
        std::fs::write(dir.path().join("b.bin"), b"a\0b").unwrap();
        assert_eq!(read_for_view(&dir.path().join("b.bin")).await, ViewedFile::Binary { size: 3 });
        let json = serde_json::to_value(read_for_view(&dir.path().join("b.bin")).await).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "binary", "size": 3 }));
    }

    #[test]
    fn parses_status_v2() {
        let out = "# branch.oid (initial)\0# branch.head main\0\
                   1 .M N... 100644 100644 100644 abc abc a b.txt\0\
                   2 R. N... 100644 100644 100644 abc abc R100 new name.txt\0old.txt\0\
                   u UU N... 100644 100644 100644 100644 a b c conflict.txt\0\
                   ? untracked file\0";
        let status = parse_status(out);
        assert!(!status.born);
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(
            status.entries,
            vec![
                ('.', 'M', "a b.txt".to_owned(), None),
                ('R', '.', "new name.txt".to_owned(), Some("old.txt".to_owned())),
                ('U', 'U', "conflict.txt".to_owned(), None),
                ('?', '?', "untracked file".to_owned(), None),
            ]
        );
    }
}
