//! Bounded protocol framing: newline-delimited lines, NDJSON values and SSE events.
//!
//! Every reader here retains at most one frame, however many frames a chunk
//! holds, and fails once a single frame outgrows its limit instead of buffering
//! without end when a peer never sends the delimiter.

use std::collections::VecDeque;
use std::io;

use bytes::{Bytes, BytesMut};
use futures_util::Stream;
use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Large enough for image and tool payloads, but finite even without a delimiter.
pub const MAX_PROTOCOL_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// How much is read from a pipe at once.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// A single protocol frame outgrew its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Provider protocol frame exceeds the size limit")]
pub struct ProtocolFrameError;

/// Why a [`LineReader`] stopped.
#[derive(Debug, thiserror::Error)]
pub enum LineReadError {
    /// One line outgrew the frame limit.
    #[error(transparent)]
    Frame(#[from] ProtocolFrameError),
    /// The underlying stream failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Push-based line splitter that retains at most one bounded line.
///
/// Lines are handed out without their `\n`; a `\r` before it is kept (callers
/// that care strip it). A line that lies within one chunk is passed as a slice
/// of that chunk without copying.
#[derive(Debug)]
pub struct LineBuffer {
    tail: Vec<u8>,
    bytes: usize,
    max_bytes: usize,
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::new(MAX_PROTOCOL_FRAME_BYTES)
    }
}

impl LineBuffer {
    /// A buffer that fails once one line exceeds `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self { tail: Vec::new(), bytes: 0, max_bytes }
    }

    /// The frame limit in bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Bytes of the unfinished line held now.
    pub fn buffered_bytes(&self) -> usize {
        self.bytes
    }

    /// Feed a chunk; `on_line` runs once per completed line, in order.
    ///
    /// On overflow the buffer is cleared and the error returned. An error from
    /// `on_line` stops this chunk and is returned as is.
    pub fn write<E>(
        &mut self,
        chunk: &[u8],
        mut on_line: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<ProtocolFrameError>,
    {
        let mut start = 0;
        while start < chunk.len() {
            let end = memchr::memchr(b'\n', &chunk[start..]).map(|at| start + at);
            let part = &chunk[start..end.unwrap_or(chunk.len())];
            self.bytes += part.len();
            if self.bytes > self.max_bytes {
                self.clear();
                return Err(ProtocolFrameError.into());
            }
            let Some(end) = end else {
                self.tail.extend_from_slice(part);
                return Ok(());
            };
            if self.tail.is_empty() {
                self.bytes = 0;
                on_line(part)?;
            } else {
                self.tail.extend_from_slice(part);
                let line = std::mem::take(&mut self.tail);
                self.bytes = 0;
                let result = on_line(&line);
                // Keep the allocation for the next spanning line.
                self.tail = line;
                self.tail.clear();
                result?;
            }
            start = end + 1;
        }
        Ok(())
    }

    /// End of input: hand out the unterminated last line, if any.
    pub fn end<E>(&mut self, on_line: impl FnOnce(&[u8]) -> Result<(), E>) -> Result<(), E> {
        let line = std::mem::take(&mut self.tail);
        self.bytes = 0;
        if line.is_empty() { Ok(()) } else { on_line(&line) }
    }

    /// Drop whatever is buffered.
    pub fn clear(&mut self) {
        self.tail.clear();
        self.bytes = 0;
    }
}

/// Pull-based, bounded line reader over an async byte stream (a child's stdout).
///
/// Each line is a zero-copy [`Bytes`] slice of the read buffer, without its
/// `\n`. At end of stream an unterminated last line is still returned: a CLI
/// that exits right after its last write often leaves it so. `next_line` is
/// cancel-safe, so it may be used in `tokio::select!`.
#[derive(Debug)]
pub struct LineReader<R> {
    reader: R,
    buffer: BytesMut,
    scanned: usize,
    max_bytes: usize,
    eof: bool,
    failed: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    /// A reader that fails once one line exceeds `max_bytes`.
    pub fn new(reader: R, max_bytes: usize) -> Self {
        Self {
            reader,
            buffer: BytesMut::with_capacity(READ_CHUNK_BYTES),
            scanned: 0,
            max_bytes,
            eof: false,
            failed: false,
        }
    }

    /// The next line, `Ok(None)` at end of stream.
    ///
    /// After an oversized line the reader is failed: the error is returned
    /// once and every later call returns `Ok(None)`, so the remainder of that
    /// frame is never handed out as if it were a line of its own.
    pub async fn next_line(&mut self) -> Result<Option<Bytes>, LineReadError> {
        loop {
            if self.failed {
                return Ok(None);
            }
            if let Some(at) = memchr::memchr(b'\n', &self.buffer[self.scanned..]) {
                let end = self.scanned + at;
                if end > self.max_bytes {
                    return Err(self.fail());
                }
                let mut line = self.buffer.split_to(end + 1).freeze();
                line.truncate(end);
                self.scanned = 0;
                return Ok(Some(line));
            }
            if self.buffer.len() > self.max_bytes {
                return Err(self.fail());
            }
            self.scanned = self.buffer.len();
            if self.eof {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                self.scanned = 0;
                return Ok(Some(self.buffer.split().freeze()));
            }
            self.buffer.reserve(READ_CHUNK_BYTES);
            if self.reader.read_buf(&mut self.buffer).await? == 0 {
                self.eof = true;
            }
        }
    }

    /// Give the underlying reader back, with whatever was not consumed.
    pub fn into_inner(self) -> R {
        self.reader
    }

    fn fail(&mut self) -> LineReadError {
        self.failed = true;
        self.buffer = BytesMut::new();
        self.scanned = 0;
        LineReadError::Frame(ProtocolFrameError)
    }
}

/// One non-empty NDJSON line.
#[derive(Debug, Clone, PartialEq)]
pub enum NdjsonItem {
    /// A line that parsed as JSON.
    Value(Value),
    /// A line that is not JSON: usually a CLI printing an error to stdout.
    Unparsable(String),
}

/// Reads newline-delimited JSON from a stream, one bounded line at a time.
///
/// Lines are trimmed and blank lines skipped. Adapters that parse straight
/// into typed frames should use [`LineReader`] and `serde_json::from_slice`
/// instead, which avoids building an intermediate [`Value`].
#[derive(Debug)]
pub struct NdjsonReader<R> {
    lines: LineReader<R>,
}

impl<R: AsyncRead + Unpin> NdjsonReader<R> {
    /// An NDJSON reader with the given per-line limit.
    pub fn new(reader: R, max_frame_bytes: usize) -> Self {
        Self { lines: LineReader::new(reader, max_frame_bytes) }
    }

    /// The next item, `Ok(None)` at end of stream (or after a frame error).
    pub async fn next(&mut self) -> Result<Option<NdjsonItem>, LineReadError> {
        while let Some(line) = self.lines.next_line().await? {
            let line = trim_ascii(&line);
            if line.is_empty() {
                continue;
            }
            return Ok(Some(match serde_json::from_slice::<Value>(line) {
                Ok(value) => NdjsonItem::Value(value),
                Err(_) => NdjsonItem::Unparsable(String::from_utf8_lossy(line).into_owned()),
            }));
        }
        Ok(None)
    }
}

pub(crate) fn trim_ascii(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}

/// Incremental Server-Sent Events decoder: yields each event's joined `data:`
/// lines. Handles CRLF split across chunks, multi-line data and a bounded
/// event size (the whole event, including many small lines, counts).
#[derive(Debug)]
pub struct SseDecoder {
    lines: LineBuffer,
    frame_bytes: usize,
    data: Vec<String>,
    max_bytes: usize,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new(MAX_PROTOCOL_FRAME_BYTES)
    }
}

impl SseDecoder {
    /// A decoder that fails once one event exceeds `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self { lines: LineBuffer::new(max_bytes), frame_bytes: 0, data: Vec::new(), max_bytes }
    }

    /// Feed bytes; completed events are pushed to `events`.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        events: &mut VecDeque<String>,
    ) -> Result<(), ProtocolFrameError> {
        let Self { lines, frame_bytes, data, max_bytes } = self;
        lines.write(chunk, |raw| Self::line(raw, frame_bytes, data, *max_bytes, events))?;
        if *frame_bytes + lines.buffered_bytes() > *max_bytes {
            return Err(ProtocolFrameError);
        }
        Ok(())
    }

    /// End of stream: the unterminated last line and a final event without its
    /// blank line still count.
    pub fn finish(&mut self, events: &mut VecDeque<String>) -> Result<(), ProtocolFrameError> {
        let Self { lines, frame_bytes, data, max_bytes } = self;
        lines.end(|raw| Self::line(raw, frame_bytes, data, *max_bytes, events))?;
        Self::line(b"", frame_bytes, data, *max_bytes, events)
    }

    fn line(
        raw: &[u8],
        frame_bytes: &mut usize,
        data: &mut Vec<String>,
        max_bytes: usize,
        events: &mut VecDeque<String>,
    ) -> Result<(), ProtocolFrameError> {
        let value = raw.strip_suffix(b"\r").unwrap_or(raw);
        if value.is_empty() {
            if !data.is_empty() {
                events.push_back(data.join("\n"));
                data.clear();
            }
            *frame_bytes = 0;
            return Ok(());
        }
        *frame_bytes += raw.len() + 1;
        if *frame_bytes > max_bytes {
            return Err(ProtocolFrameError);
        }
        if let Some(rest) = value.strip_prefix(b"data:") {
            let text = String::from_utf8_lossy(rest);
            data.push(text.trim_start_matches(crate::platform::is_js_space).to_string());
        }
        Ok(())
    }
}

/// Why [`read_sse_data`] stopped.
#[derive(Debug, thiserror::Error)]
pub enum SseError<E> {
    /// One event outgrew the limit.
    #[error(transparent)]
    Frame(#[from] ProtocolFrameError),
    /// The body stream failed.
    #[error("SSE body failed: {0}")]
    Body(E),
}

/// The `data` of each SSE event in `body`, as a stream.
///
/// A single upstream chunk can hold arbitrarily many events; it is fed in
/// small parts so the queue of ready events stays bounded. Dropping the
/// returned stream drops `body`, which cancels the request. The stream is not
/// `Unpin`: pin it (`std::pin::pin!` or `Box::pin`) before calling `next`.
pub fn read_sse_data<S, B, E>(
    body: S,
    max_bytes: usize,
) -> impl Stream<Item = Result<String, SseError<E>>>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    struct State<S, B> {
        body: S,
        decoder: SseDecoder,
        ready: VecDeque<String>,
        chunk: Option<B>,
        offset: usize,
        done: bool,
    }
    let state: State<S, B> = State {
        body,
        decoder: SseDecoder::new(max_bytes),
        ready: VecDeque::new(),
        chunk: None,
        offset: 0,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.ready.pop_front() {
                return Some((Ok(event), state));
            }
            if state.done {
                return None;
            }
            if let Some(chunk) = state.chunk.as_ref() {
                let bytes = chunk.as_ref();
                let end = (state.offset + READ_CHUNK_BYTES).min(bytes.len());
                let fed = state.decoder.feed(&bytes[state.offset..end], &mut state.ready);
                state.offset = end;
                if end >= bytes.len() {
                    state.chunk = None;
                    state.offset = 0;
                }
                if let Err(error) = fed {
                    state.done = true;
                    state.ready.clear();
                    return Some((Err(SseError::Frame(error)), state));
                }
                continue;
            }
            match state.body.next().await {
                Some(Ok(chunk)) => state.chunk = Some(chunk),
                Some(Err(error)) => {
                    state.done = true;
                    return Some((Err(SseError::Body(error)), state));
                }
                None => {
                    state.done = true;
                    if let Err(error) = state.decoder.finish(&mut state.ready) {
                        state.ready.clear();
                        return Some((Err(SseError::Frame(error)), state));
                    }
                }
            }
        }
    })
}

/// Decodes UTF-8 across chunk boundaries, replacing invalid bytes.
#[derive(Debug, Default)]
pub(crate) struct Utf8ChunkDecoder {
    pending: Vec<u8>,
}

impl Utf8ChunkDecoder {
    pub(crate) fn decode(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => self.pending.len(),
        };
        let rest = self.pending.split_off(valid);
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending = rest;
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn accepts_large_payloads_and_limits_each_frame_not_the_chunk() {
        let mut lines = LineBuffer::new(2 * 1024 * 1024);
        let payload = format!("{{\"value\":\"{}\"}}", "x".repeat(1024 * 1024));
        let mut values = Vec::new();
        lines
            .write::<ProtocolFrameError>(format!("{payload}\n{payload}\n{payload}\n").as_bytes(), |line| {
                values.push(line.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(values.len(), 3);
        assert!(values.iter().all(|value| value == payload.as_bytes()));
    }

    #[test]
    fn line_buffer_joins_lines_split_across_chunks() {
        let mut lines = LineBuffer::new(64);
        let mut out = Vec::new();
        let mut push = |line: &[u8]| -> Result<(), ProtocolFrameError> {
            out.push(String::from_utf8(line.to_vec()).unwrap());
            Ok(())
        };
        lines.write(b"{\"a\":", &mut push).unwrap();
        lines.write(b"1}\n{\"b\"", &mut push).unwrap();
        lines.end(&mut push).unwrap();
        assert_eq!(out, ["{\"a\":1}", "{\"b\""]);
    }

    #[tokio::test]
    async fn ndjson_rejects_an_unfinished_line_once_and_never_dispatches_its_remainder() {
        let (mut tx, rx) = tokio::io::duplex(1024);
        let mut reader = NdjsonReader::new(rx, 16);
        tx.write_all(b"{\"data\":\"").await.unwrap();
        tx.write_all("x".repeat(16).as_bytes()).await.unwrap();
        tx.write_all(b"\"}\n{\"valid\":true}\n").await.unwrap();
        drop(tx);
        let error = reader.next().await.unwrap_err();
        assert!(error.to_string().contains("frame exceeds"));
        assert_eq!(reader.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn ndjson_parses_a_final_line_without_trailing_newline() {
        let (mut tx, rx) = tokio::io::duplex(1024);
        let mut reader = NdjsonReader::new(rx, MAX_PROTOCOL_FRAME_BYTES);
        tx.write_all(b"{\"first\":1}\n{\"seco").await.unwrap();
        tx.write_all(b"nd\":2}").await.unwrap();
        drop(tx);
        assert_eq!(
            reader.next().await.unwrap(),
            Some(NdjsonItem::Value(serde_json::json!({"first": 1})))
        );
        assert_eq!(
            reader.next().await.unwrap(),
            Some(NdjsonItem::Value(serde_json::json!({"second": 2})))
        );
        assert_eq!(reader.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn ndjson_reports_non_json_and_keeps_reading() {
        let reader: &[u8] = b"oops\n\n  {\"x\":1}  \n";
        let mut reader = NdjsonReader::new(reader, 1024);
        assert_eq!(reader.next().await.unwrap(), Some(NdjsonItem::Unparsable("oops".into())));
        assert_eq!(
            reader.next().await.unwrap(),
            Some(NdjsonItem::Value(serde_json::json!({"x": 1})))
        );
    }

    fn body(chunks: Vec<&'static str>) -> impl Stream<Item = Result<Bytes, io::Error>> + Unpin {
        stream::iter(chunks.into_iter().map(|chunk| Ok(Bytes::from_static(chunk.as_bytes()))))
    }

    #[tokio::test]
    async fn limits_the_combined_sse_event_including_endless_small_lines() {
        let endless = stream::repeat_with(|| Ok::<_, io::Error>(Bytes::from_static(b"data: x\n")));
        let result: Vec<_> = read_sse_data(endless, 32).take(1).collect().await;
        assert!(result[0].as_ref().unwrap_err().to_string().contains("frame exceeds"));
    }

    #[tokio::test]
    async fn rejects_an_unfinished_sse_tail_after_complete_lines_reach_the_cap() {
        let mut events = std::pin::pin!(read_sse_data(body(vec!["data: 12345678\ndata: 12345678"]), 24));
        assert!(matches!(events.next().await, Some(Err(SseError::Frame(_)))));
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn parses_an_unterminated_final_sse_event_and_split_crlf() {
        let events: Vec<_> = read_sse_data(
            body(vec![": hi\r\ndata: one\r", "\n\r\ndata: a\ndata:  b\n\n", "data: last"]),
            MAX_PROTOCOL_FRAME_BYTES,
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(events, ["one", "a\nb", "last"]);
    }

    #[test]
    fn utf8_decoder_keeps_split_characters() {
        let mut decoder = Utf8ChunkDecoder::default();
        let euro = "€".as_bytes();
        assert_eq!(decoder.decode(&euro[..1]), "");
        assert_eq!(decoder.decode(&euro[1..]), "€");
        assert_eq!(decoder.decode(b"ok"), "ok");
    }
}
