//! Newline-delimited JSON-RPC 2.0 over a child process's stdio.
//!
//! Bidirectional on purpose: agents initiate requests too (Codex asks for
//! command approval, ACP agents ask for permission and file reads), so this is
//! a peer, not a client. Method names and payloads belong in adapters.
//!
//! Wire shape matches the TypeScript transport exactly: outgoing requests are
//! `{"jsonrpc":"2.0","id":N,"method":..,"params":..}` with ids from 1,
//! notifications omit `id`, and every incoming request gets exactly one reply.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::frames::{LineReadError, LineReader, MAX_PROTOCOL_FRAME_BYTES, ProtocolFrameError, Utf8ChunkDecoder, trim_ascii};
use crate::kill::{ChildControl, KillError, OwnedChild};

/// A JSON-RPC id as the peer sent it (numbers are kept exactly).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    /// A numeric id.
    Number(Number),
    /// A string id.
    String(String),
}

impl fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(number) => write!(f, "{number}"),
            Self::String(string) => write!(f, "{string}"),
        }
    }
}

/// An error object the peer answered a request with.
#[derive(Clone, Debug, PartialEq, thiserror::Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct JsonRpcError {
    /// The error code (0 when the peer sent none).
    pub code: i64,
    /// The message (`unknown error` when the peer sent none).
    pub message: String,
    /// Extra data, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Why a call failed or the transport ended. Cloneable: one terminal failure
/// is handed to every pending and later call.
#[derive(Clone, Debug, thiserror::Error)]
pub enum RpcError {
    /// The peer answered with an error.
    #[error(transparent)]
    Remote(#[from] JsonRpcError),
    /// [`StdioJsonRpc::dispose`] was called.
    #[error("transport disposed")]
    Disposed,
    /// The process exited and its pipes closed.
    #[error("{label} exited (code {})", code.map_or_else(|| "null".to_string(), |c| c.to_string()))]
    Exited {
        /// The transport's label.
        label: Arc<str>,
        /// The exit code, if any.
        code: Option<i32>,
    },
    /// A new call was made after the process exited.
    #[error("{label} has exited")]
    HasExited {
        /// The transport's label.
        label: Arc<str>,
    },
    /// Writing to the peer's stdin failed.
    #[error("{0}")]
    Input(Arc<io::Error>),
    /// Reading the peer's stdout failed.
    #[error("{0}")]
    Output(Arc<io::Error>),
    /// One frame from the peer outgrew the limit.
    #[error(transparent)]
    Frame(#[from] ProtocolFrameError),
    /// No answer within the request's time limit.
    #[error("{label} request timed out: {method}")]
    Timeout {
        /// The transport's label.
        label: Arc<str>,
        /// The method that timed out.
        method: String,
    },
    /// The request parameters could not be serialized.
    #[error("could not encode request: {0}")]
    Encode(Arc<serde_json::Error>),
    /// The result did not have the expected shape.
    #[error("could not decode result: {0}")]
    Decode(Arc<serde_json::Error>),
}

/// The process behind a [`StdioJsonRpc`]: enough to refuse calls after exit,
/// notice the exit and stop the tree.
pub trait RpcProcess: Send + Sync + 'static {
    /// Whether the process has exited.
    fn has_exited(&self) -> bool;
    /// Resolves with the exit code once the process exited.
    fn wait_exit(&self) -> BoxFuture<'static, Option<i32>>;
    /// Stop the process tree.
    fn terminate(&self) -> BoxFuture<'static, Result<(), KillError>>;
}

impl RpcProcess for ChildControl {
    fn has_exited(&self) -> bool {
        ChildControl::has_exited(self)
    }
    fn wait_exit(&self) -> BoxFuture<'static, Option<i32>> {
        let control = self.clone();
        async move { control.wait().await.code }.boxed()
    }
    fn terminate(&self) -> BoxFuture<'static, Result<(), KillError>> {
        let control = self.clone();
        async move { control.kill_tree().await }.boxed()
    }
}

/// Receives what the peer sends. All methods run on the transport's reader
/// task and must not block; move long work (and the [`IncomingRequest`]) to a
/// task of your own. A panic in a handler is contained: it is logged through
/// [`on_stderr`](Self::on_stderr), and a request it was handling is answered
/// with an internal error (`-32603`).
pub trait JsonRpcHandler: Send + Sync + 'static {
    /// A notification from the peer. `params` is `Null` when absent.
    fn on_notification(&self, method: &str, params: Value) {
        let _ = (method, params);
    }

    /// A request from the peer. The default answers `null`. Dropping the
    /// request unanswered replies with an internal error, so the peer never
    /// waits forever.
    fn on_request(&self, request: IncomingRequest) {
        request.respond(Value::Null);
    }

    /// Text the peer wrote to stderr, and transport diagnostics (non-JSON
    /// lines on stdout, handler failures, input failures).
    fn on_stderr(&self, text: &str) {
        let _ = text;
    }

    /// Fires once for an unexpected terminal failure, never for `dispose`.
    fn on_failure(&self, error: &RpcError) {
        let _ = error;
    }

    /// An oversized frame broke the protocol (after `on_failure`).
    fn on_protocol_error(&self, error: &RpcError) {
        let _ = error;
    }
}

/// A handler that ignores everything and answers requests with `null`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHandler;

impl JsonRpcHandler for NoopHandler {}

/// Options for a [`StdioJsonRpc`].
#[derive(Clone, Copy, Debug)]
pub struct JsonRpcOptions {
    /// Largest accepted frame from the peer.
    pub max_frame_bytes: usize,
}

impl Default for JsonRpcOptions {
    fn default() -> Self {
        Self { max_frame_bytes: MAX_PROTOCOL_FRAME_BYTES }
    }
}

/// A request the peer sent us. Answer it with [`respond`](Self::respond) or
/// [`respond_error`](Self::respond_error), from any task.
pub struct IncomingRequest {
    method: String,
    params: Value,
    responder: Responder,
}

impl IncomingRequest {
    /// The request id, exactly as the peer sent it.
    pub fn id(&self) -> &JsonRpcId {
        &self.responder.state.id
    }

    /// The method name.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// The parameters, `Null` when absent.
    pub fn params(&self) -> &Value {
        &self.params
    }

    /// Answer with a result.
    pub fn respond(self, result: impl Serialize) {
        self.responder.respond(result);
    }

    /// Answer with an error.
    pub fn respond_error(self, code: i64, message: impl Into<String>, data: Option<Value>) {
        self.responder.respond_error(code, message, data);
    }

    /// Split into method, params and the responder.
    pub fn into_parts(self) -> (String, Value, Responder) {
        (self.method, self.params, self.responder)
    }
}

impl fmt::Debug for IncomingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingRequest")
            .field("id", self.id())
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// Answers one incoming request, exactly once.
pub struct Responder {
    state: Arc<ResponderState>,
}

struct ResponderState {
    inner: Arc<Inner>,
    id: JsonRpcId,
    responded: AtomicBool,
    /// Set while the synchronous handler runs: a panic there is answered by
    /// the transport with the panic's message.
    in_handler: AtomicBool,
}

impl Responder {
    /// The request id.
    pub fn id(&self) -> &JsonRpcId {
        &self.state.id
    }

    /// Answer with a result.
    pub fn respond(self, result: impl Serialize) {
        self.state.answer(Answer::Result(result));
    }

    /// Answer with an error.
    pub fn respond_error(self, code: i64, message: impl Into<String>, data: Option<Value>) {
        self.state.answer::<()>(Answer::Error(JsonRpcError { code, message: message.into(), data }));
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if std::thread::panicking() && self.state.in_handler.load(Ordering::SeqCst) {
            return;
        }
        self.state.answer::<()>(Answer::Error(JsonRpcError {
            code: -32603,
            message: format!("{} request was not answered", self.state.inner.label),
            data: None,
        }));
    }
}

impl fmt::Debug for Responder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Responder").field("id", &self.state.id).finish()
    }
}

enum Answer<T> {
    Result(T),
    Error(JsonRpcError),
}

impl ResponderState {
    fn answer<T: Serialize>(&self, answer: Answer<T>) {
        if self.responded.swap(true, Ordering::SeqCst) {
            return;
        }
        #[derive(Serialize)]
        struct Reply<'a, T> {
            jsonrpc: &'static str,
            id: &'a JsonRpcId,
            #[serde(skip_serializing_if = "Option::is_none")]
            result: Option<T>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<JsonRpcError>,
        }
        let (result, error) = match answer {
            Answer::Result(result) => (Some(result), None),
            Answer::Error(error) => (None, Some(error)),
        };
        let frame = match serde_json::to_vec(&Reply { jsonrpc: "2.0", id: &self.id, result, error }) {
            Ok(frame) => frame,
            Err(error) => {
                let failure = JsonRpcError { code: -32603, message: error.to_string(), data: None };
                serde_json::to_vec(&Reply::<()> { jsonrpc: "2.0", id: &self.id, result: None, error: Some(failure) })
                    .unwrap_or_default()
            }
        };
        self.inner.write(frame);
    }
}

type Pending = oneshot::Sender<Result<Value, RpcError>>;
type Termination = Shared<BoxFuture<'static, Result<(), KillError>>>;

struct State {
    pending: HashMap<u64, Pending>,
    next_id: u64,
    disposed: bool,
    /// Why the transport is finished, so late callers get an answer, not a hang.
    failure: Option<RpcError>,
}

struct Inner {
    label: Arc<str>,
    state: Mutex<State>,
    writer: mpsc::UnboundedSender<Bytes>,
    process: Arc<dyn RpcProcess>,
    handler: Arc<dyn JsonRpcHandler>,
    termination: Mutex<Option<Termination>>,
}

/// A JSON-RPC 2.0 peer over a child's stdio. Cloneable; when the last clone is
/// dropped the transport is disposed (the process tree stopped).
#[derive(Clone)]
pub struct StdioJsonRpc {
    inner: Arc<Inner>,
    _owner: Arc<OwnerGuard>,
}

struct OwnerGuard(Arc<Inner>);

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let inner = self.0.clone();
            runtime.spawn(async move {
                let _ = inner.dispose().await;
            });
        }
    }
}

impl fmt::Debug for StdioJsonRpc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdioJsonRpc").field("label", &self.inner.label).finish_non_exhaustive()
    }
}

/// Per-request options.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestOptions {
    /// Give up (and forget the id) after this long.
    pub timeout: Option<Duration>,
}

impl StdioJsonRpc {
    /// Speak JSON-RPC with `child`, taking its three pipes (which must be
    /// piped). `label` names the process in errors, so a dead child says which
    /// one died. Must be called inside a Tokio runtime.
    pub fn new(
        child: OwnedChild,
        label: impl Into<Arc<str>>,
        options: JsonRpcOptions,
        handler: impl JsonRpcHandler,
    ) -> io::Result<Self> {
        let (control, stdin, stdout, stderr) = child.into_parts();
        let missing = |pipe: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("child {pipe} is not piped"));
        let stdin = stdin.ok_or_else(|| missing("stdin"))?;
        let stdout = stdout.ok_or_else(|| missing("stdout"))?;
        Ok(Self::from_parts(stdin, stdout, stderr, Arc::new(control), label, options, handler))
    }

    /// Speak JSON-RPC over arbitrary pipes, with `process` standing for the
    /// peer's lifetime. Must be called inside a Tokio runtime.
    pub fn from_parts<W, R, E>(
        stdin: W,
        stdout: R,
        stderr: Option<E>,
        process: Arc<dyn RpcProcess>,
        label: impl Into<Arc<str>>,
        options: JsonRpcOptions,
        handler: impl JsonRpcHandler,
    ) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
        E: AsyncRead + Unpin + Send + 'static,
    {
        let (writer, frames) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            label: label.into(),
            state: Mutex::new(State { pending: HashMap::new(), next_id: 1, disposed: false, failure: None }),
            writer,
            process,
            handler: Arc::new(handler),
            termination: Mutex::new(None),
        });
        tokio::spawn(write_frames(inner.clone(), stdin, frames));
        tokio::spawn(read_frames(inner.clone(), stdout, options.max_frame_bytes));
        if let Some(stderr) = stderr {
            tokio::spawn(read_stderr(Arc::downgrade(&inner), stderr));
        }
        Self { _owner: Arc::new(OwnerGuard(inner.clone())), inner }
    }

    /// The label used in errors.
    pub fn label(&self) -> &str {
        &self.inner.label
    }

    /// Call `method` and wait for its result (`Null` when the peer sent none).
    pub async fn request(&self, method: &str, params: impl Serialize) -> Result<Value, RpcError> {
        self.request_with(method, params, RequestOptions::default()).await
    }

    /// Call `method` and decode its result into `T`.
    pub async fn request_as<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        options: RequestOptions,
    ) -> Result<T, RpcError> {
        let value = self.request_with(method, params, options).await?;
        serde_json::from_value(value).map_err(|error| RpcError::Decode(Arc::new(error)))
    }

    /// Call `method` with options such as a timeout. A timed-out or cancelled
    /// call forgets its id, so a late reply is ignored.
    pub async fn request_with(
        &self,
        method: &str,
        params: impl Serialize,
        options: RequestOptions,
    ) -> Result<Value, RpcError> {
        let (sender, receiver) = oneshot::channel();
        let id = {
            let mut state = self.inner.lock();
            // Also when the process is gone: a call made after a crash used to sit
            // pending forever, with no error and no way out.
            if let Some(failure) = &state.failure {
                return Err(failure.clone());
            }
            if state.disposed {
                return Err(RpcError::Disposed);
            }
            // Existing replies may still drain from stdout after exit, but no new
            // request can reach that process.
            if self.inner.process.has_exited() {
                return Err(RpcError::HasExited { label: self.inner.label.clone() });
            }
            let id = state.next_id;
            state.next_id += 1;
            state.pending.insert(id, sender);
            id
        };
        let forget = ForgetOnDrop { inner: &self.inner, id };
        #[derive(Serialize)]
        struct Request<'a, P> {
            jsonrpc: &'static str,
            id: u64,
            method: &'a str,
            params: P,
        }
        match serde_json::to_vec(&Request { jsonrpc: "2.0", id, method, params }) {
            Ok(frame) => self.inner.write(frame),
            Err(error) => return Err(RpcError::Encode(Arc::new(error))),
        }
        let answer = match options.timeout {
            Some(limit) => match tokio::time::timeout(limit, receiver).await {
                Ok(answer) => answer,
                Err(_) => {
                    return Err(RpcError::Timeout { label: self.inner.label.clone(), method: method.to_string() });
                }
            },
            None => receiver.await,
        };
        drop(forget);
        answer.unwrap_or(Err(RpcError::Disposed))
    }

    /// Send a notification. Silently dropped once the transport is finished.
    pub fn notify(&self, method: &str, params: impl Serialize) {
        if self.inner.lock().disposed {
            return;
        }
        #[derive(Serialize)]
        struct Notification<'a, P> {
            jsonrpc: &'static str,
            method: &'a str,
            params: P,
        }
        if let Ok(frame) = serde_json::to_vec(&Notification { jsonrpc: "2.0", method, params }) {
            self.inner.write(frame);
        }
    }

    /// Reject every pending call with [`RpcError::Disposed`] and stop the
    /// process tree. Concurrent calls share one stop; a failed stop can be
    /// retried, a finished one is not repeated.
    pub async fn dispose(&self) -> Result<(), KillError> {
        self.inner.dispose().await
    }
}

struct ForgetOnDrop<'a> {
    inner: &'a Inner,
    id: u64,
}

impl Drop for ForgetOnDrop<'_> {
    fn drop(&mut self) {
        self.inner.lock().pending.remove(&self.id);
    }
}

fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "handler panicked".to_string())
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn finished(&self) -> bool {
        let state = self.lock();
        state.disposed || state.failure.is_some()
    }

    fn write(&self, mut frame: Vec<u8>) {
        if self.finished() || self.process.has_exited() {
            return;
        }
        frame.push(b'\n');
        let _ = self.writer.send(Bytes::from(frame));
    }

    /// Record a terminal failure once; false when the transport already ended.
    fn fail(&self, error: RpcError) -> bool {
        let pending = {
            let mut state = self.lock();
            if state.failure.is_some() || state.disposed {
                return false;
            }
            state.failure = Some(error.clone());
            std::mem::take(&mut state.pending)
        };
        for (_, call) in pending {
            let _ = call.send(Err(error.clone()));
        }
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.handler.on_failure(&error))) {
            self.log(&format!("failure handler failed: {}", panic_text(&*panic)));
        }
        true
    }

    fn log(&self, text: &str) {
        // A failed observer must never interrupt transport cleanup.
        let _ = catch_unwind(AssertUnwindSafe(|| self.handler.on_stderr(text)));
    }

    fn fail_input(self: &Arc<Self>, error: io::Error) {
        let error = RpcError::Input(Arc::new(error));
        if !self.fail(error.clone()) {
            return;
        }
        self.log(&format!("stdin: {error}"));
        let inner = self.clone();
        tokio::spawn(async move {
            let _ = inner.dispose().await;
        });
    }

    fn fail_frame(self: &Arc<Self>, error: ProtocolFrameError) {
        let error = RpcError::Frame(error);
        if !self.fail(error.clone()) {
            return;
        }
        self.log(&error.to_string());
        let inner = self.clone();
        tokio::spawn(async move {
            let _ = inner.dispose().await;
        });
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.handler.on_protocol_error(&error))) {
            self.log(&format!("protocol error handler failed: {}", panic_text(&*panic)));
        }
    }

    fn dispose(self: &Arc<Self>) -> BoxFuture<'static, Result<(), KillError>> {
        let termination = {
            let mut termination = self.termination.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = termination.as_ref() {
                existing.clone()
            } else {
                let pending = {
                    let mut state = self.lock();
                    if state.disposed {
                        HashMap::new()
                    } else {
                        state.disposed = true;
                        std::mem::take(&mut state.pending)
                    }
                };
                for (_, call) in pending {
                    let _ = call.send(Err(RpcError::Disposed));
                }
                let stop = self.process.terminate().shared();
                *termination = Some(stop.clone());
                stop
            }
        };
        let inner = self.clone();
        async move {
            let result = termination.clone().await;
            if result.is_err() {
                // A failed stop stays retryable: caching it made one slow stop
                // permanent for every later caller.
                let mut current = inner.termination.lock().unwrap_or_else(|e| e.into_inner());
                if current.as_ref().is_some_and(|stop| stop.ptr_eq(&termination)) {
                    *current = None;
                }
            }
            result
        }
        .boxed()
    }

    fn handle_line(self: &Arc<Self>, line: &[u8]) {
        if self.finished() {
            return;
        }
        let line = trim_ascii(line);
        if line.is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(line) else {
            // Usually a real error message the CLI printed to stdout.
            self.log(&format!("non-JSON on stdout: {}", String::from_utf8_lossy(line)));
            return;
        };
        let Some(frame) = Envelope::parse(parsed) else {
            self.log(&format!("invalid JSON-RPC on stdout: {}", String::from_utf8_lossy(line)));
            return;
        };
        match (frame.id, frame.method) {
            (Some(id), None) => self.settle(&id, frame.result, frame.error),
            (Some(id), Some(method)) => self.dispatch_request(id, method, frame.params),
            (None, Some(method)) => {
                let handler = &self.handler;
                let params = frame.params.unwrap_or(Value::Null);
                if let Err(panic) = catch_unwind(AssertUnwindSafe(|| handler.on_notification(&method, params))) {
                    self.log(&format!("handler failed for {method}: {}", panic_text(&*panic)));
                }
            }
            (None, None) => {}
        }
    }

    fn dispatch_request(self: &Arc<Self>, id: JsonRpcId, method: String, params: Option<Value>) {
        let state = Arc::new(ResponderState {
            inner: self.clone(),
            id,
            responded: AtomicBool::new(false),
            in_handler: AtomicBool::new(true),
        });
        let request = IncomingRequest {
            method: method.clone(),
            params: params.unwrap_or(Value::Null),
            responder: Responder { state: state.clone() },
        };
        let handler = &self.handler;
        let outcome = catch_unwind(AssertUnwindSafe(|| handler.on_request(request)));
        state.in_handler.store(false, Ordering::SeqCst);
        if let Err(panic) = outcome {
            let text = panic_text(&*panic);
            self.log(&format!("handler failed for {method}: {text}"));
            // Without a reply the peer blocks on this id and the turn never ends.
            state.answer::<()>(Answer::Error(JsonRpcError { code: -32603, message: text, data: None }));
        }
    }

    fn settle(&self, id: &JsonRpcId, result: Option<Value>, error: Option<JsonRpcError>) {
        let JsonRpcId::Number(number) = id else { return };
        let Some(id) = number.as_u64() else { return };
        let Some(call) = self.lock().pending.remove(&id) else { return };
        let _ = call.send(match error {
            Some(error) => Err(RpcError::Remote(error)),
            None => Ok(result.unwrap_or(Value::Null)),
        });
    }
}

/// The validated JSON-RPC envelope of one incoming frame.
struct Envelope {
    id: Option<JsonRpcId>,
    method: Option<String>,
    params: Option<Value>,
    result: Option<Value>,
    error: Option<JsonRpcError>,
}

impl Envelope {
    /// Validates only the envelope (not every payload a second time). Present
    /// fields of the wrong type, including `null`, make the frame invalid.
    fn parse(value: Value) -> Option<Self> {
        let Value::Object(mut map) = value else { return None };
        let id = match map.remove("id") {
            None => None,
            Some(Value::Number(number)) => Some(JsonRpcId::Number(number)),
            Some(Value::String(string)) => Some(JsonRpcId::String(string)),
            Some(_) => return None,
        };
        let method = match map.remove("method") {
            None => None,
            Some(Value::String(method)) => Some(method),
            Some(_) => return None,
        };
        let error = match map.remove("error") {
            None => None,
            Some(Value::Object(error)) => Some(Self::error(error)?),
            Some(_) => return None,
        };
        Some(Self { id, method, params: map.remove("params"), result: map.remove("result"), error })
    }

    fn error(mut error: Map<String, Value>) -> Option<JsonRpcError> {
        let code = match error.remove("code") {
            None => 0,
            Some(Value::Number(code)) => code.as_i64().unwrap_or_else(|| code.as_f64().unwrap_or(0.0) as i64),
            Some(_) => return None,
        };
        let message = match error.remove("message") {
            None => "unknown error".to_string(),
            Some(Value::String(message)) => message,
            Some(_) => return None,
        };
        Some(JsonRpcError { code, message, data: error.remove("data") })
    }
}

async fn write_frames<W: AsyncWrite + Unpin>(inner: Arc<Inner>, mut stdin: W, mut frames: mpsc::UnboundedReceiver<Bytes>) {
    while let Some(frame) = frames.recv().await {
        let written = async {
            stdin.write_all(&frame).await?;
            stdin.flush().await
        }
        .await;
        if let Err(error) = written {
            // A write after the peer died fails the transport instead of a call
            // waiting forever.
            inner.fail_input(error);
            return;
        }
    }
}

async fn read_frames<R: AsyncRead + Unpin>(inner: Arc<Inner>, stdout: R, max_frame_bytes: usize) {
    let mut lines = LineReader::new(stdout, max_frame_bytes);
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => inner.handle_line(&line),
            Ok(None) => break,
            Err(LineReadError::Frame(error)) => {
                inner.fail_frame(error);
                // Keep draining so the peer never blocks on a full pipe.
                let mut rest = lines.into_inner();
                let mut sink = vec![0u8; 64 * 1024];
                while matches!(rest.read(&mut sink).await, Ok(n) if n > 0) {}
                break;
            }
            Err(LineReadError::Io(error)) => {
                if inner.fail(RpcError::Output(Arc::new(error))) {
                    let inner = inner.clone();
                    tokio::spawn(async move {
                        let _ = inner.dispose().await;
                    });
                }
                break;
            }
        }
    }
    // Close: the pipe ended and the process is gone.
    let code = inner.process.wait_exit().await;
    inner.fail(RpcError::Exited { label: inner.label.clone(), code });
}

async fn read_stderr<E: AsyncRead + Unpin>(inner: std::sync::Weak<Inner>, mut stderr: E) {
    let mut decoder = Utf8ChunkDecoder::default();
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let Some(inner) = inner.upgrade() else { continue };
        let text = decoder.decode(&buffer[..read]);
        if !text.is_empty() {
            inner.log(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
    use tokio::sync::watch;

    /// A process the test exits by hand, counting stops.
    struct FakeProcess {
        exit: watch::Sender<Option<Option<i32>>>,
        terminations: AtomicUsize,
        failures_left: AtomicUsize,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl FakeProcess {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                exit: watch::channel(None).0,
                terminations: AtomicUsize::new(0),
                failures_left: AtomicUsize::new(0),
                gate: Mutex::new(None),
            })
        }
        fn exit(&self, code: i32) {
            self.exit.send_replace(Some(Some(code)));
        }
        fn stops(&self) -> usize {
            self.terminations.load(Ordering::SeqCst)
        }
    }

    impl RpcProcess for FakeProcess {
        fn has_exited(&self) -> bool {
            self.exit.borrow().is_some()
        }
        fn wait_exit(&self) -> BoxFuture<'static, Option<i32>> {
            let mut rx = self.exit.subscribe();
            async move { rx.wait_for(Option::is_some).await.ok().and_then(|v| v.flatten()) }.boxed()
        }
        fn terminate(&self) -> BoxFuture<'static, Result<(), KillError>> {
            self.terminations.fetch_add(1, Ordering::SeqCst);
            let fail = self.failures_left.load(Ordering::SeqCst) > 0;
            if fail {
                self.failures_left.fetch_sub(1, Ordering::SeqCst);
            }
            let gate = self.gate.lock().unwrap().take();
            async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                if fail { Err(KillError::DidNotExit) } else { Ok(()) }
            }
            .boxed()
        }
    }

    #[derive(Default)]
    struct Recorder {
        logs: Mutex<Vec<String>>,
        failures: Mutex<Vec<String>>,
        protocol_errors: AtomicUsize,
        notifications: Mutex<Vec<(String, Value)>>,
        panic_on_failure: bool,
        request: Option<fn(IncomingRequest)>,
        notification_panics: bool,
    }

    struct Shared(Arc<Recorder>);

    impl JsonRpcHandler for Shared {
        fn on_notification(&self, method: &str, params: Value) {
            if self.0.notification_panics {
                panic!("bad notification payload");
            }
            self.0.notifications.lock().unwrap().push((method.to_string(), params));
        }
        fn on_request(&self, request: IncomingRequest) {
            match self.0.request {
                Some(handle) => handle(request),
                None => request.respond(Value::Null),
            }
        }
        fn on_stderr(&self, text: &str) {
            self.0.logs.lock().unwrap().push(text.to_string());
        }
        fn on_failure(&self, error: &RpcError) {
            self.0.failures.lock().unwrap().push(error.to_string());
            if self.0.panic_on_failure {
                panic!("downstream listener failed");
            }
        }
        fn on_protocol_error(&self, _error: &RpcError) {
            self.0.protocol_errors.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Peer {
        rpc: StdioJsonRpc,
        process: Arc<FakeProcess>,
        recorder: Arc<Recorder>,
        /// What the transport wrote to the child's stdin.
        input: BufReader<DuplexStream>,
        /// The child's stdout, written by the test.
        output: Option<DuplexStream>,
    }

    impl Peer {
        async fn written(&mut self) -> Value {
            let mut line = String::new();
            self.input.read_line(&mut line).await.unwrap();
            serde_json::from_str(&line).unwrap()
        }
        async fn send(&mut self, text: &str) {
            self.output.as_mut().unwrap().write_all(text.as_bytes()).await.unwrap();
        }
    }

    fn peer(recorder: Recorder, max_frame_bytes: usize) -> Peer {
        let (stdin, input) = tokio::io::duplex(1 << 20);
        let (output, stdout) = tokio::io::duplex(1 << 20);
        let process = FakeProcess::new();
        let recorder = Arc::new(recorder);
        let rpc = StdioJsonRpc::from_parts(
            stdin,
            stdout,
            None::<DuplexStream>,
            process.clone(),
            "test agent",
            JsonRpcOptions { max_frame_bytes },
            Shared(recorder.clone()),
        );
        Peer { rpc, process, recorder, input: BufReader::new(input), output: Some(output) }
    }

    fn default_peer() -> Peer {
        peer(Recorder::default(), MAX_PROTOCOL_FRAME_BYTES)
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn round_trips_a_request_with_the_typescript_wire_shape() {
        let mut p = default_peer();
        let rpc = p.rpc.clone();
        let call = tokio::spawn(async move { rpc.request("initialize", serde_json::json!({"a": 1})).await });
        let sent = p.written().await;
        assert_eq!(sent, serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"a": 1}}));
        p.send("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n").await;
        assert_eq!(call.await.unwrap().unwrap(), serde_json::json!({"ok": true}));
        p.rpc.notify("progress", serde_json::json!({}));
        assert_eq!(p.written().await, serde_json::json!({"jsonrpc": "2.0", "method": "progress", "params": {}}));
    }

    #[tokio::test]
    async fn rejects_with_the_peer_error_object() {
        let mut p = default_peer();
        let rpc = p.rpc.clone();
        let call = tokio::spawn(async move { rpc.request("x", ()).await });
        p.written().await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"Unknown\"}}\n").await;
        match call.await.unwrap() {
            Err(RpcError::Remote(error)) => assert_eq!((error.code, error.message.as_str()), (-32601, "Unknown")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn forgets_a_timed_out_request_and_still_accepts_the_next_reply() {
        let mut p = default_peer();
        let error = p
            .rpc
            .request_with("slow", (), RequestOptions { timeout: Some(Duration::from_millis(10)) })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "test agent request timed out: slow");
        let rpc = p.rpc.clone();
        let next = tokio::spawn(async move { rpc.request("fast", ()).await });
        settle().await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"late\"}\n").await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"ready\"}\n").await;
        assert_eq!(next.await.unwrap().unwrap(), Value::from("ready"));
    }

    #[tokio::test]
    async fn rejects_pending_requests_and_stops_the_peer_on_an_oversized_frame() {
        let mut p = peer(Recorder::default(), 32);
        let rpc = p.rpc.clone();
        let pending = tokio::spawn(async move { rpc.request("waiting", ()).await });
        settle().await;
        p.send("{\"data\":\"").await;
        p.send(&"x".repeat(32)).await;
        let error = pending.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("frame exceeds"));
        settle().await;
        assert_eq!(p.process.stops(), 1);
        assert!(p.rpc.request("later", ()).await.unwrap_err().to_string().contains("frame exceeds"));
        assert_eq!(p.recorder.failures.lock().unwrap().len(), 1);
        assert_eq!(p.recorder.protocol_errors.load(Ordering::SeqCst), 1);
        p.rpc.dispose().await.unwrap();
    }

    /// A transport whose child stdin is already gone: every write fails.
    fn broken(recorder: Recorder) -> (StdioJsonRpc, Arc<FakeProcess>, Arc<Recorder>) {
        let (stdin, closed) = tokio::io::duplex(8);
        drop(closed);
        let process = FakeProcess::new();
        let recorder = Arc::new(recorder);
        let rpc = StdioJsonRpc::from_parts(
            stdin,
            tokio::io::empty(),
            None::<DuplexStream>,
            process.clone(),
            "test agent",
            JsonRpcOptions::default(),
            Shared(recorder.clone()),
        );
        (rpc, process, recorder)
    }

    #[tokio::test]
    async fn rejects_all_calls_after_a_write_error_and_reports_one_failure() {
        let (rpc, process, recorder) = broken(Recorder::default());
        let first = rpc.request("first", ()).await.unwrap_err();
        assert!(matches!(first, RpcError::Input(_)));
        let later = rpc.request("later", ()).await.unwrap_err();
        assert_eq!(later.to_string(), first.to_string());
        settle().await;
        assert_eq!(recorder.failures.lock().unwrap().len(), 1);
        assert_eq!(recorder.logs.lock().unwrap().as_slice(), [format!("stdin: {first}")]);
        assert_eq!(process.stops(), 1);
        rpc.dispose().await.unwrap();
        process.exit(1);
        settle().await;
        assert_eq!(recorder.failures.lock().unwrap().len(), 1);
        assert_eq!(process.stops(), 1);
    }

    #[tokio::test]
    async fn reports_a_failed_notification_write_even_when_no_calls_are_pending() {
        let (rpc, _process, recorder) = broken(Recorder::default());
        rpc.notify("cancel", ());
        for _ in 0..100 {
            if !recorder.failures.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(recorder.failures.lock().unwrap().len(), 1);
        assert!(matches!(rpc.request("later", ()).await, Err(RpcError::Input(_))));
    }

    #[tokio::test]
    async fn still_stops_a_failed_process_when_its_observer_panics() {
        let (rpc, process, recorder) = broken(Recorder { panic_on_failure: true, ..Default::default() });
        let error = rpc.request("pending", ()).await.unwrap_err();
        settle().await;
        assert_eq!(process.stops(), 1);
        let logs = recorder.logs.lock().unwrap().clone();
        assert_eq!(logs, ["failure handler failed: downstream listener failed".to_string(), format!("stdin: {error}")]);
    }

    #[tokio::test]
    async fn reports_unexpected_process_close_exactly_once() {
        for code in [0, 1] {
            let mut p = default_peer();
            let rpc = p.rpc.clone();
            let pending = tokio::spawn(async move { rpc.request("pending", ()).await });
            settle().await;
            p.process.exit(code);
            drop(p.output.take());
            let error = pending.await.unwrap().unwrap_err();
            assert_eq!(error.to_string(), format!("test agent exited (code {code})"));
            assert_eq!(p.rpc.request("later", ()).await.unwrap_err().to_string(), error.to_string());
            assert_eq!(p.recorder.failures.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn drains_existing_replies_after_exit_while_refusing_new_calls() {
        let mut p = default_peer();
        let rpc = p.rpc.clone();
        let pending = tokio::spawn(async move { rpc.request("final", ()).await });
        p.written().await;
        p.process.exit(0);
        assert_eq!(p.rpc.request("late", ()).await.unwrap_err().to_string(), "test agent has exited");
        p.rpc.notify("late", ());
        p.send("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"drained\"}\n").await;
        assert_eq!(pending.await.unwrap().unwrap(), Value::from("drained"));
        assert!(p.recorder.failures.lock().unwrap().is_empty());
        drop(p.output.take());
        settle().await;
        assert_eq!(p.recorder.failures.lock().unwrap().len(), 1);
        // Nothing but the first request reached stdin.
        drop(p.rpc);
        let mut rest = String::new();
        let _ = tokio::time::timeout(Duration::from_millis(50), p.input.read_line(&mut rest)).await;
        assert_eq!(rest, "");
    }

    #[tokio::test]
    async fn settles_a_final_reply_without_a_trailing_newline_before_close() {
        let mut p = default_peer();
        let rpc = p.rpc.clone();
        let pending = tokio::spawn(async move { rpc.request("final", ()).await });
        p.written().await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"unterminated\"}").await;
        drop(p.output.take());
        p.process.exit(0);
        assert_eq!(pending.await.unwrap().unwrap(), Value::from("unterminated"));
    }

    #[tokio::test]
    async fn does_not_report_intentional_disposal_as_a_failure() {
        let p = default_peer();
        let rpc = p.rpc.clone();
        let pending = tokio::spawn(async move { rpc.request("pending", ()).await });
        settle().await;
        let (first, second) = tokio::join!(p.rpc.dispose(), p.rpc.dispose());
        first.unwrap();
        second.unwrap();
        assert!(matches!(pending.await.unwrap(), Err(RpcError::Disposed)));
        p.process.exit(0);
        settle().await;
        p.rpc.notify("late", ());
        assert!(matches!(p.rpc.request("late", ()).await, Err(RpcError::Disposed)));
        assert!(p.recorder.failures.lock().unwrap().is_empty());
        assert_eq!(p.process.stops(), 1);
    }

    #[tokio::test]
    async fn stops_again_after_a_failed_stop() {
        let p = default_peer();
        p.process.failures_left.store(1, Ordering::SeqCst);
        assert!(p.rpc.dispose().await.unwrap_err().to_string().contains("did not exit after forced termination"));
        p.rpc.dispose().await.unwrap();
        // A finished stop is shared, not repeated.
        p.rpc.dispose().await.unwrap();
        assert_eq!(p.process.stops(), 2);
        assert!(matches!(p.rpc.request("late", ()).await, Err(RpcError::Disposed)));
    }

    #[tokio::test]
    async fn shares_one_stop_between_concurrent_callers() {
        let p = default_peer();
        let (open, gate) = oneshot::channel();
        *p.process.gate.lock().unwrap() = Some(gate);
        let first = tokio::spawn({
            let rpc = p.rpc.clone();
            async move { rpc.dispose().await }
        });
        settle().await;
        let second = tokio::spawn({
            let rpc = p.rpc.clone();
            async move { rpc.dispose().await }
        });
        settle().await;
        open.send(()).unwrap();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(p.process.stops(), 1);
    }

    #[tokio::test]
    async fn passes_request_ids_through_without_changing_the_response() {
        for id in [serde_json::json!(0), serde_json::json!(7), serde_json::json!("approval-1")] {
            let recorder = Recorder {
                request: Some(|request| {
                    assert_eq!(request.method(), "approve");
                    request.respond(serde_json::json!({"accepted": true}));
                }),
                ..Default::default()
            };
            let mut p = peer(recorder, MAX_PROTOCOL_FRAME_BYTES);
            p.send(&format!("{}\n", serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "approve", "params": {}})))
                .await;
            assert_eq!(p.written().await, serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"accepted": true}}));
        }
    }

    #[tokio::test]
    async fn answers_a_request_with_an_error_when_its_handler_panics() {
        let recorder = Recorder { request: Some(|_| panic!("bad approval payload")), ..Default::default() };
        let mut p = peer(recorder, MAX_PROTOCOL_FRAME_BYTES);
        p.send("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"approve\",\"params\":{}}\n").await;
        assert_eq!(
            p.written().await,
            serde_json::json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -32603, "message": "bad approval payload"}})
        );
        assert_eq!(p.recorder.logs.lock().unwrap()[0], "handler failed for approve: bad approval payload");
    }

    #[tokio::test]
    async fn does_not_answer_twice_when_the_handler_responded_before_panicking() {
        let recorder = Recorder {
            request: Some(|request| {
                let (_, _, responder) = request.into_parts();
                responder.respond(serde_json::json!({"accepted": true}));
                panic!("observer failed after responding");
            }),
            ..Default::default()
        };
        let mut p = peer(recorder, MAX_PROTOCOL_FRAME_BYTES);
        p.send("{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"approve\",\"params\":{}}\n").await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"approve\",\"params\":{}}\n").await;
        assert_eq!(p.written().await["id"], 5);
        assert_eq!(p.written().await, serde_json::json!({"jsonrpc": "2.0", "id": 6, "result": {"accepted": true}}));
    }

    #[tokio::test]
    async fn answers_a_dropped_request_and_ignores_a_panicking_notification_handler() {
        let recorder = Recorder { request: Some(drop), notification_panics: true, ..Default::default() };
        let mut p = peer(recorder, MAX_PROTOCOL_FRAME_BYTES);
        p.send("{\"jsonrpc\":\"2.0\",\"method\":\"progress\"}\n").await;
        p.send("{\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"approve\"}\n").await;
        let reply = p.written().await;
        assert_eq!(reply["id"], "x");
        assert_eq!(reply["error"]["code"], -32603);
        assert_eq!(p.recorder.logs.lock().unwrap()[0], "handler failed for progress: bad notification payload");
    }

    #[tokio::test]
    async fn reports_non_json_and_invalid_frames_on_stderr() {
        let mut p = default_peer();
        p.send("hello\n{\"id\":null,\"result\":1}\n{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":[1]}\n").await;
        settle().await;
        for _ in 0..100 {
            if !p.recorder.notifications.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let logs = p.recorder.logs.lock().unwrap().clone();
        assert_eq!(logs, ["non-JSON on stdout: hello", "invalid JSON-RPC on stdout: {\"id\":null,\"result\":1}"]);
        assert_eq!(p.recorder.notifications.lock().unwrap()[0], ("n".to_string(), serde_json::json!([1])));
    }
}
