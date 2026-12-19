//! Resumable, streaming parsing of append-only JSONL usage logs.
//!
//! A parse records where it stopped (just past its last complete line) with
//! hashes of the log's first bytes and of the bytes just before that point. A
//! later read with that checkpoint parses only the lines appended since, as
//! long as the log still starts and continues the way it did; a log that was
//! rewritten, truncated or rotated is read again from its start.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};

const READ_CHUNK_BYTES: usize = 1024 * 1024;
/// Small, contiguous records stay on the plain decode path.
const FILTER_INLINE_BYTES: usize = 64 * 1024;
/// How many bytes at the start of a log, and just before a checkpoint, must be unchanged to resume.
const FINGERPRINT_BYTES: u64 = 4096;

/// An ASCII marker a line must contain to matter to a parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineMarker {
    /// The bytes to look for.
    pub bytes: Vec<u8>,
    /// Lines longer than this cannot match this marker.
    pub max_bytes: Option<usize>,
}

/// Where a parse of an append-only log stopped, with the hashes that prove
/// the log has not changed before that point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLogPosition {
    /// Byte offset just past the last complete line.
    pub offset: u64,
    /// Base64 SHA-1 of the log's first (up to 4096) bytes.
    pub head: String,
    /// Base64 SHA-1 of the (up to 4096) bytes before `offset`.
    pub tail: String,
}

/// A parse that can continue where it stopped. `state` is the parser's own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageCheckpoint {
    /// Where the parse stopped.
    pub position: UsageLogPosition,
    /// The parser's saved state.
    pub state: Value,
}

impl UsageCheckpoint {
    /// A checkpoint from stored JSON, if it is well-formed (offset above zero).
    pub fn from_value(value: &Value) -> Option<Self> {
        if !is_usage_checkpoint(value) {
            return None;
        }
        serde_json::from_value(value.clone()).ok()
    }
}

/// Whether stored JSON is a well-formed checkpoint.
pub fn is_usage_checkpoint(value: &Value) -> bool {
    let Some(object) = value.as_object() else { return false };
    if !object.contains_key("state") {
        return false;
    }
    let Some(position) = object.get("position").and_then(Value::as_object) else { return false };
    let offset_ok = position
        .get("offset")
        .and_then(Value::as_u64)
        .is_some_and(|offset| offset > 0 && offset < (1u64 << 53));
    offset_ok
        && position.get("head").is_some_and(Value::is_string)
        && position.get("tail").is_some_and(Value::is_string)
}

/// The result of one read.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageLogRead<E> {
    /// The entries this read produced.
    pub entries: Vec<E>,
    /// True when `entries` hold only what the lines after the given checkpoint add.
    pub appended: bool,
    /// Absent when the next read has to start over (for example after an
    /// unterminated last line).
    pub checkpoint: Option<UsageCheckpoint>,
}

/// What [`UsageLogParser::finish`] made of the parsed lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Finished<E> {
    /// The entries the parsed lines add.
    pub entries: Vec<E>,
    /// State to save for the next read; `None` while later lines could still
    /// withdraw entries returned now (the next read then starts over).
    pub saved: Option<Value>,
}

/// An adapter's parser for one JSONL log.
pub trait UsageLogParser {
    /// What one usage record is.
    type Entry;
    /// The parser's running state.
    type State;

    /// A fresh state for reading `path` from its start.
    fn create(&self, path: &Path) -> Self::State;
    /// Restore a state `finish` saved; `None` when it is not one this parser can use.
    fn restore(&self, saved: &Value, path: &Path) -> Option<Self::State>;
    /// One candidate line, in file order, without its line break.
    fn line(&self, state: &mut Self::State, line: &str);
    /// A terminated line without any applicable marker cannot affect this
    /// parser; long such lines are skipped without being assembled.
    fn markers(&self) -> &[LineMarker] {
        &[]
    }
    /// The entries the lines added. After a restore, `None` means the new
    /// lines cannot be added to what was counted before, and the whole log is
    /// read again.
    fn finish(&self, state: Self::State) -> Option<Finished<Self::Entry>>;
}

/// Why a usage log could not be read.
#[derive(Debug, thiserror::Error)]
pub enum UsageLogError {
    /// The file could not be read.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The parser refused even a read from the start.
    #[error("A usage log parser rejected a read from the start of the log.")]
    Rejected,
}

/// Parse a JSONL log in one streaming pass (blocking I/O; see
/// [`read_usage_log`] for the async wrapper). With a valid checkpoint only the
/// appended lines are parsed.
pub fn read_usage_log_sync<P: UsageLogParser + ?Sized>(
    path: &Path,
    parser: &P,
    checkpoint: Option<&UsageCheckpoint>,
) -> Result<UsageLogRead<P::Entry>, UsageLogError> {
    let file = File::open(path)?;
    if let Some(checkpoint) = checkpoint.filter(|checkpoint| checkpoint.position.offset > 0)
        && let Some(resumed) = resume(&file, path, parser, checkpoint)? {
            return Ok(resumed);
        }
    let parsed = parse(&file, parser, parser.create(path), 0)?.ok_or(UsageLogError::Rejected)?;
    Ok(UsageLogRead { entries: parsed.0, appended: false, checkpoint: parsed.1 })
}

/// [`read_usage_log_sync`] on the blocking thread pool.
pub async fn read_usage_log<P>(
    path: PathBuf,
    parser: Arc<P>,
    checkpoint: Option<UsageCheckpoint>,
) -> Result<UsageLogRead<P::Entry>, UsageLogError>
where
    P: UsageLogParser + Send + Sync + 'static,
    P::Entry: Send + 'static,
{
    tokio::task::spawn_blocking(move || read_usage_log_sync(&path, &*parser, checkpoint.as_ref()))
        .await
        .map_err(|error| UsageLogError::Io(io::Error::other(error)))?
}

type Parsed<E> = (Vec<E>, Option<UsageCheckpoint>);

fn resume<P: UsageLogParser + ?Sized>(
    file: &File,
    path: &Path,
    parser: &P,
    checkpoint: &UsageCheckpoint,
) -> Result<Option<UsageLogRead<P::Entry>>, UsageLogError> {
    let offset = checkpoint.position.offset;
    let size = file.metadata()?.len();
    if size < offset {
        return Ok(None);
    }
    let current = position_at(file, offset)?;
    if current.head != checkpoint.position.head || current.tail != checkpoint.position.tail {
        return Ok(None);
    }
    let Some(state) = parser.restore(&checkpoint.state, path) else { return Ok(None) };
    if size == offset {
        return Ok(Some(UsageLogRead { entries: Vec::new(), appended: true, checkpoint: Some(checkpoint.clone()) }));
    }
    Ok(parse(file, parser, state, offset)?
        .map(|(entries, checkpoint)| UsageLogRead { entries, appended: true, checkpoint }))
}

fn parse<P: UsageLogParser + ?Sized>(
    file: &File,
    parser: &P,
    mut state: P::State,
    start: u64,
) -> Result<Option<Parsed<P::Entry>>, UsageLogError> {
    let (end, tail) = for_each_line(file, start, &mut |line| parser.line(&mut state, line), parser.markers())?;
    // A last line without its newline is usually still being written. Parsed
    // only once it is complete JSON; the checkpoint then cannot sit after it.
    let complete_tail = tail.as_deref().is_some_and(is_complete_json);
    if let (true, Some(tail)) = (complete_tail, tail.as_deref()) {
        parser.line(&mut state, tail);
    }
    let Some(finished) = parser.finish(state) else { return Ok(None) };
    let checkpoint = match finished.saved {
        Some(saved) if !complete_tail && end != 0 => {
            Some(UsageCheckpoint { position: position_at(file, end)?, state: saved })
        }
        _ => None,
    };
    Ok(Some((finished.entries, checkpoint)))
}

fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buffer, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
    }
}

/// Hands candidate newline-terminated lines from byte `start` to `on_line`,
/// without the line break (`\n` or `\r\n`). Returns the offset just past the
/// last line break and the text after it, if the file does not end with one.
fn for_each_line(
    file: &File,
    start: u64,
    on_line: &mut dyn FnMut(&str),
    markers: &[LineMarker],
) -> io::Result<(u64, Option<String>)> {
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    // Pieces of a line that spans chunks; copied, because `chunk` is reused.
    let mut carry: Vec<u8> = Vec::new();
    let mut filter = (!markers.is_empty()).then(|| MarkerScan::new(markers));
    let mut position = start;
    let mut end = start;
    loop {
        let read = read_at(file, &mut chunk, position)?;
        if read == 0 {
            break;
        }
        let view = &chunk[..read];
        let mut from = 0;
        for newline in memchr::memchr_iter(b'\n', view) {
            let bytes = &view[from..newline];
            if let (Some(scan), true) = (filter.as_mut(), end < position) {
                // A row that started in an earlier chunk: never assembled
                // unless a marker shows it matters.
                scan.observe(bytes);
                if scan.accepts((position + newline as u64 - end) as usize) {
                    on_line(&read_line_at(file, end, position + newline as u64)?);
                }
                scan.reset();
            } else if !carry.is_empty() {
                carry.extend_from_slice(bytes);
                on_line(&decode_line(&carry));
                carry.clear();
            } else if markers.is_empty()
                || bytes.len() < FILTER_INLINE_BYTES
                || markers.iter().any(|marker| {
                    marker.max_bytes.is_none_or(|max| bytes.len() <= max)
                        && memchr::memmem::find(bytes, &marker.bytes).is_some()
                })
            {
                on_line(&decode_line(bytes));
            }
            from = newline + 1;
            end = position + from as u64;
        }
        if from < read {
            match filter.as_mut() {
                Some(scan) => scan.observe(&view[from..]),
                None => carry.extend_from_slice(&view[from..]),
            }
        }
        position += read as u64;
    }
    let tail = if filter.is_some() && end < position {
        Some(read_line_at(file, end, position)?)
    } else if !carry.is_empty() {
        Some(decode_line(&carry))
    } else {
        None
    };
    Ok((end, tail))
}

/// A possible match, or the unterminated tail whose JSON validity controls the checkpoint.
fn read_line_at(file: &File, start: u64, end: u64) -> io::Result<String> {
    let mut bytes = vec![0u8; (end - start) as usize];
    let mut filled = 0;
    while filled < bytes.len() {
        let read = read_at(file, &mut bytes[filled..], start + filled as u64)?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(decode_line(&bytes[..filled]))
}

/// A spanning row retains at most one marker's worth of previous bytes.
struct MarkerScan<'a> {
    markers: &'a [LineMarker],
    found: Vec<bool>,
    overlap: usize,
    tail: Vec<u8>,
}

impl<'a> MarkerScan<'a> {
    fn new(markers: &'a [LineMarker]) -> Self {
        let overlap = markers.iter().map(|marker| marker.bytes.len().saturating_sub(1)).max().unwrap_or(0);
        Self { markers, found: vec![false; markers.len()], overlap, tail: Vec::new() }
    }

    fn observe(&mut self, bytes: &[u8]) {
        let seam = (!self.tail.is_empty()).then(|| {
            let mut seam = self.tail.clone();
            seam.extend_from_slice(&bytes[..self.overlap.min(bytes.len())]);
            seam
        });
        for (index, marker) in self.markers.iter().enumerate() {
            if !self.found[index]
                && (memchr::memmem::find(bytes, &marker.bytes).is_some()
                    || seam.as_ref().is_some_and(|seam| memchr::memmem::find(seam, &marker.bytes).is_some()))
            {
                self.found[index] = true;
            }
        }
        let last: &[u8] = match &seam {
            Some(seam) if bytes.len() < self.overlap => seam,
            _ => bytes,
        };
        self.tail = last[last.len().saturating_sub(self.overlap)..].to_vec();
    }

    fn accepts(&self, length: usize) -> bool {
        self.markers
            .iter()
            .zip(&self.found)
            .any(|(marker, found)| *found && marker.max_bytes.is_none_or(|max| length <= max))
    }

    fn reset(&mut self) {
        self.found.iter_mut().for_each(|found| *found = false);
        self.tail.clear();
    }
}

fn position_at(file: &File, offset: u64) -> io::Result<UsageLogPosition> {
    let tail_start = offset.saturating_sub(FINGERPRINT_BYTES);
    Ok(UsageLogPosition {
        offset,
        head: hash_bytes(file, 0, offset.min(FINGERPRINT_BYTES))?,
        tail: hash_bytes(file, tail_start, offset - tail_start)?,
    })
}

fn hash_bytes(file: &File, start: u64, length: u64) -> io::Result<String> {
    let mut bytes = vec![0u8; length as usize];
    let read = read_at(file, &mut bytes, start)?;
    let digest = Sha1::digest(&bytes[..read]);
    Ok(base64::engine::general_purpose::STANDARD.encode(digest))
}

fn decode_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_suffix('\r').unwrap_or(&text);
    text.to_string()
}

fn is_complete_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Collects every line it is handed.
    struct Lines;

    impl UsageLogParser for Lines {
        type Entry = String;
        type State = Vec<String>;
        fn create(&self, _: &Path) -> Vec<String> {
            Vec::new()
        }
        fn restore(&self, _: &Value, _: &Path) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn line(&self, state: &mut Vec<String>, line: &str) {
            state.push(line.to_string());
        }
        fn finish(&self, state: Vec<String>) -> Option<Finished<String>> {
            Some(Finished { entries: state, saved: Some(Value::from("lines")) })
        }
    }

    /// Lines containing a marker only; optionally declaring it.
    struct Needle {
        markers: Vec<LineMarker>,
    }

    impl UsageLogParser for Needle {
        type Entry = String;
        type State = Vec<String>;
        fn create(&self, _: &Path) -> Vec<String> {
            Vec::new()
        }
        fn restore(&self, _: &Value, _: &Path) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn line(&self, state: &mut Vec<String>, line: &str) {
            if line.contains("\"needle\"") {
                state.push(line.to_string());
            }
        }
        fn markers(&self) -> &[LineMarker] {
            &self.markers
        }
        fn finish(&self, state: Vec<String>) -> Option<Finished<String>> {
            Some(Finished { entries: state, saved: Some(Value::from("lines")) })
        }
    }

    type RestoreFn = fn(&Value) -> Option<Vec<i64>>;
    type FinishFn = fn(Vec<i64>) -> Option<Finished<i64>>;

    /// Returns the `n` of every line parsed since its state was created or restored.
    struct Counter {
        restore: RestoreFn,
        finish: FinishFn,
    }

    impl Default for Counter {
        fn default() -> Self {
            Self {
                restore: |saved| (saved == "counter").then(Vec::new),
                finish: |numbers| Some(Finished { entries: numbers, saved: Some(Value::from("counter")) }),
            }
        }
    }

    impl UsageLogParser for Counter {
        type Entry = i64;
        type State = Vec<i64>;
        fn create(&self, _: &Path) -> Vec<i64> {
            Vec::new()
        }
        fn restore(&self, saved: &Value, _: &Path) -> Option<Vec<i64>> {
            (self.restore)(saved)
        }
        fn line(&self, state: &mut Vec<i64>, line: &str) {
            if let Some(n) = serde_json::from_str::<Value>(line).ok().and_then(|v| v["n"].as_i64()) {
                state.push(n);
            }
        }
        fn finish(&self, state: Vec<i64>) -> Option<Finished<i64>> {
            (self.finish)(state)
        }
    }

    fn records(numbers: &[i64]) -> String {
        numbers.iter().map(|n| format!("{{\"n\":{n}}}\n")).collect()
    }

    fn log_file(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, content).unwrap();
        (dir, path)
    }

    fn append(path: &Path, content: &str) {
        std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(content.as_bytes()).unwrap();
    }

    fn read<P: UsageLogParser>(path: &Path, parser: &P, checkpoint: Option<&UsageCheckpoint>) -> UsageLogRead<P::Entry> {
        read_usage_log_sync(path, parser, checkpoint).unwrap()
    }

    /// readline's split: on `\n`, without a trailing `\r`, no empty last segment.
    fn readline_lines(content: &str) -> Vec<String> {
        let mut lines: Vec<String> =
            content.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line).to_string()).collect();
        if lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines
    }

    #[test]
    fn hands_over_the_same_lines_as_readline_except_an_incomplete_last_line() {
        let long_line = serde_json::json!({ "text": "ä€😀".repeat(400_000) }).to_string();
        let cases = [
            String::new(),
            "{\"a\":1}\n{\"b\":2}\n".to_string(),
            "{\"a\":1}\n{\"b\":2}".to_string(),
            "{\"a\":1}\r\n{\"b\":2}\r\n".to_string(),
            "\n{\"a\":1}\n\n\n{\"b\":2}\n".to_string(),
            // Over two read chunks, with multi-byte characters across the boundaries.
            format!("{long_line}\n{{\"after\":true}}\n{long_line}"),
        ];
        for content in cases {
            let (_dir, path) = log_file(&content);
            assert_eq!(read(&path, &Lines, None).entries, readline_lines(&content));
        }
        let (_dir, partial) = log_file("{\"a\":1}\n{\"b\":");
        assert_eq!(read(&partial, &Lines, None).entries, ["{\"a\":1}"]);
    }

    #[test]
    fn skips_rejected_rows_and_preserves_every_split_of_a_late_marker() {
        let marker = "\"needle\"";
        let unfiltered = Needle { markers: Vec::new() };
        let filtered = Needle { markers: vec![LineMarker { bytes: marker.as_bytes().to_vec(), max_bytes: None }] };
        let block = READ_CHUNK_BYTES;
        let ignored = serde_json::to_string(&"x".repeat(8 * block - 2)).unwrap();
        let (_dir, path) = log_file(&format!("{ignored}\n{{\"needle\":1}}\r\n"));
        assert_eq!(read(&path, &filtered, None), read(&path, &unfiltered, None));
        for split in 0..=marker.len() {
            let row = format!("{{\"padding\":\"{}\",{marker}:1}}", "x".repeat(block - split - 14));
            assert_eq!(row.find(marker), Some(block - split));
            std::fs::write(&path, format!("{row}\r\n\"unterminated")).unwrap();
            let first = read(&path, &filtered, None);
            assert_eq!(first, read(&path, &unfiltered, None));
            append(&path, "\"");
            assert_eq!(
                read(&path, &filtered, first.checkpoint.as_ref()),
                read(&path, &unfiltered, first.checkpoint.as_ref())
            );
        }
    }

    #[test]
    fn gives_the_parser_the_file_path_and_returns_what_finish_makes_of_it() {
        struct Sum;
        impl UsageLogParser for Sum {
            type Entry = (PathBuf, i64);
            type State = (PathBuf, i64);
            fn create(&self, path: &Path) -> (PathBuf, i64) {
                (path.to_path_buf(), 0)
            }
            fn restore(&self, _: &Value, _: &Path) -> Option<(PathBuf, i64)> {
                None
            }
            fn line(&self, state: &mut (PathBuf, i64), line: &str) {
                if let Some(tokens) = serde_json::from_str::<Value>(line).ok().and_then(|v| v["tokens"].as_i64()) {
                    state.1 += tokens;
                }
            }
            fn finish(&self, state: (PathBuf, i64)) -> Option<Finished<(PathBuf, i64)>> {
                Some(Finished { entries: vec![state], saved: None })
            }
        }
        let (_dir, path) = log_file("{\"tokens\":3}\nnot json\n{\"tokens\":4}\n");
        assert_eq!(read(&path, &Sum, None), UsageLogRead { entries: vec![(path.clone(), 7)], appended: false, checkpoint: None });
    }

    #[test]
    fn reads_only_the_lines_appended_after_a_checkpoint() {
        let (_dir, path) = log_file(&records(&[1, 2, 3]));
        let first = read(&path, &Counter::default(), None);
        assert_eq!((first.entries.as_slice(), first.appended), ([1, 2, 3].as_slice(), false));
        let checkpoint = first.checkpoint.unwrap();
        assert_eq!(checkpoint.position.offset, std::fs::metadata(&path).unwrap().len());
        assert_eq!(checkpoint.state, "counter");

        append(&path, &records(&[4, 5]));
        let second = read(&path, &Counter::default(), Some(&checkpoint));
        assert_eq!((second.entries.as_slice(), second.appended), ([4, 5].as_slice(), true));
        assert_eq!(second.checkpoint.as_ref().unwrap().position.offset, std::fs::metadata(&path).unwrap().len());

        append(&path, &records(&[6]));
        let third = read(&path, &Counter::default(), second.checkpoint.as_ref());
        assert_eq!((third.entries.as_slice(), third.appended), ([6].as_slice(), true));
    }

    #[test]
    fn leaves_a_half_written_last_line_to_the_next_read() {
        let (_dir, path) = log_file(&format!("{}{{\"n\":", records(&[1, 2])));
        let first = read(&path, &Counter::default(), None);
        assert_eq!(first.entries, [1, 2]);
        assert_eq!(first.checkpoint.as_ref().unwrap().position.offset, records(&[1, 2]).len() as u64);
        append(&path, &format!("3}}\n{}", records(&[4])));
        let next = read(&path, &Counter::default(), first.checkpoint.as_ref());
        assert_eq!((next.entries.as_slice(), next.appended), ([3, 4].as_slice(), true));
    }

    #[test]
    fn parses_a_complete_last_line_without_its_newline_but_cannot_continue_after_it() {
        let (_dir, path) = log_file(&format!("{}{{\"n\":2}}", records(&[1])));
        let result = read(&path, &Counter::default(), None);
        assert_eq!(result.entries, [1, 2]);
        assert_eq!(result.checkpoint, None);
    }

    #[test]
    fn returns_nothing_new_when_the_log_did_not_grow() {
        let (_dir, path) = log_file(&records(&[1, 2]));
        let first = read(&path, &Counter::default(), None);
        let again = read(&path, &Counter::default(), first.checkpoint.as_ref());
        assert_eq!(again, UsageLogRead { entries: vec![], appended: true, checkpoint: first.checkpoint });
    }

    #[test]
    fn reads_a_truncated_rewritten_or_rotated_log_again_from_its_start() {
        let filler = |from: i64| records(&(from..from + 1000).collect::<Vec<_>>());
        let original = format!("{}{}", filler(0), records(&[-1]));
        assert!(original.len() > 8 * 1024);
        let (_dir, path) = log_file(&original);
        let checkpoint = read(&path, &Counter::default(), None).checkpoint;

        std::fs::write(&path, records(&[7, 8])).unwrap();
        let shorter = read(&path, &Counter::default(), checkpoint.as_ref());
        assert_eq!((shorter.entries.as_slice(), shorter.appended), ([7, 8].as_slice(), false));

        std::fs::write(&path, format!("{}{original}{}", records(&[9]), records(&[10]))).unwrap();
        let rotated = read(&path, &Counter::default(), checkpoint.as_ref());
        assert!(!rotated.appended);
        assert_eq!(rotated.entries[0], 9);

        std::fs::write(&path, format!("{}{}{}", filler(0), records(&[-2]), records(&[11]))).unwrap();
        let rewritten = read(&path, &Counter::default(), checkpoint.as_ref());
        assert!(!rewritten.appended);
        assert_eq!(&rewritten.entries[rewritten.entries.len() - 2..], [-2, 11]);
    }

    #[test]
    fn starts_over_when_the_parser_cannot_use_or_continue_its_saved_state() {
        let (_dir, path) = log_file(&records(&[1]));
        let checkpoint = read(&path, &Counter::default(), None).checkpoint;
        append(&path, &records(&[2]));

        let unusable = Counter { restore: |_| None, ..Default::default() };
        let result = read(&path, &unusable, checkpoint.as_ref());
        assert_eq!((result.entries.as_slice(), result.appended), ([1, 2].as_slice(), false));

        // A parser that cannot add the new lines to what it counted before.
        struct Withdrawing;
        impl UsageLogParser for Withdrawing {
            type Entry = i64;
            type State = (Vec<i64>, bool);
            fn create(&self, _: &Path) -> (Vec<i64>, bool) {
                (Vec::new(), false)
            }
            fn restore(&self, _: &Value, _: &Path) -> Option<(Vec<i64>, bool)> {
                Some((Vec::new(), true))
            }
            fn line(&self, state: &mut (Vec<i64>, bool), line: &str) {
                state.0.push(serde_json::from_str::<Value>(line).unwrap()["n"].as_i64().unwrap());
            }
            fn finish(&self, state: (Vec<i64>, bool)) -> Option<Finished<i64>> {
                (!state.1).then(|| Finished { entries: state.0, saved: Some(Value::from("counter")) })
            }
        }
        let result = read(&path, &Withdrawing, checkpoint.as_ref());
        assert_eq!((result.entries.as_slice(), result.appended), ([1, 2].as_slice(), false));
        assert_eq!(result.checkpoint.unwrap().state, "counter");

        // Entries a later line could still withdraw leave no checkpoint.
        let provisional = Counter { finish: |numbers| Some(Finished { entries: numbers, saved: None }), ..Default::default() };
        assert_eq!(read(&path, &provisional, None).checkpoint, None);
    }

    #[test]
    fn accepts_only_well_formed_checkpoints() {
        let (_dir, path) = log_file(&records(&[1]));
        let checkpoint = read(&path, &Counter::default(), None).checkpoint.unwrap();
        let stored = serde_json::to_value(&checkpoint).unwrap();
        assert!(is_usage_checkpoint(&stored));
        assert_eq!(UsageCheckpoint::from_value(&stored), Some(checkpoint.clone()));
        let position = serde_json::to_value(&checkpoint.position).unwrap();
        let mut negative = position.clone();
        negative["offset"] = Value::from(-1);
        let mut numeric_head = position.clone();
        numeric_head["head"] = Value::from(1);
        for damaged in [
            Value::Null,
            Value::from("checkpoint"),
            serde_json::json!({ "position": position }),
            serde_json::json!({ "state": "counter", "position": negative }),
            serde_json::json!({ "state": "counter", "position": numeric_head }),
        ] {
            assert!(!is_usage_checkpoint(&damaged));
            assert_eq!(UsageCheckpoint::from_value(&damaged), None);
        }
        // A zero offset is ignored: the log is read from its start.
        append(&path, &records(&[2]));
        let zero = UsageCheckpoint {
            position: UsageLogPosition { offset: 0, head: String::new(), tail: String::new() },
            state: Value::from("counter"),
        };
        let result = read(&path, &Counter::default(), Some(&zero));
        assert_eq!((result.entries.as_slice(), result.appended), ([1, 2].as_slice(), false));
    }

    #[tokio::test]
    async fn rejects_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.jsonl");
        assert!(read_usage_log(missing, Arc::new(Lines), None).await.is_err());
    }
}
