//! A stdio-to-HTTP MCP JSON-RPC bridge, for CLIs that only speak stdio MCP.
//!
//! The TypeScript app wrote a Node script to disk and ran it with the Electron
//! binary. Here the bridge is native and runs as this app's own executable:
//! [`create_http_mcp_bridge_launch`] returns `current_exe --egoista-mcp-stdio-bridge
//! <PREFIX>`, and the app's `main` must start with [`bridge_main_if_requested`].
//! The URL and headers travel only in the child's environment (`<PREFIX>_URL`,
//! `<PREFIX>_HEADERS`), never in arguments or on disk.
//!
//! Each stdin line is POSTed as is. `202`/`204` answer nothing; other HTTP
//! errors answer a request with a `-32603` error; JSON bodies are forwarded as
//! one line; SSE events are forwarded as they complete. A stream that fails
//! after the request's own answer was forwarded adds nothing.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::frames::{LineReader, MAX_PROTOCOL_FRAME_BYTES, SseDecoder};
use crate::platform::Env;

/// The first argument that makes this app's binary run as the bridge.
pub const MCP_STDIO_BRIDGE_ARG: &str = "--egoista-mcp-stdio-bridge";

/// An HTTP MCP endpoint to bridge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpMcpBridgeTarget {
    /// The endpoint URL.
    pub url: String,
    /// Extra request headers (credentials included); passed only via env.
    pub headers: BTreeMap<String, String>,
}

/// How to start the bridge as a stdio MCP server.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpMcpBridgeLaunch {
    /// The executable (this app's binary by default).
    pub command: PathBuf,
    /// Its arguments: the bridge flag and the env prefix, nothing secret.
    pub args: Vec<String>,
    /// Variables to lay over the inherited environment.
    pub env: Env,
}

impl std::fmt::Debug for HttpMcpBridgeLaunch {
    // The environment carries credentials: never print it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpMcpBridgeLaunch")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Options for [`create_http_mcp_bridge_launch`].
#[derive(Clone, Debug, Default)]
pub struct BridgeLaunchOptions {
    /// The variable prefix; a unique one by default.
    pub env_prefix: Option<String>,
    /// The executable that runs the bridge; this process's binary by default.
    pub executable: Option<PathBuf>,
}

static NEXT_PREFIX: AtomicU64 = AtomicU64::new(1);

/// A stdio launch that bridges one HTTP MCP endpoint. Credentials travel only
/// in `env`, never in `args` or on disk.
pub fn create_http_mcp_bridge_launch(
    target: &HttpMcpBridgeTarget,
    options: BridgeLaunchOptions,
) -> io::Result<HttpMcpBridgeLaunch> {
    let prefix = options
        .env_prefix
        .unwrap_or_else(|| format!("EGOISTA_MCP_BRIDGE_{}", NEXT_PREFIX.fetch_add(1, Ordering::Relaxed)));
    let command = match options.executable {
        Some(executable) => executable,
        None => std::env::current_exe()?,
    };
    let mut env = Env::new();
    env.insert(format!("{prefix}_URL"), target.url.clone());
    if !target.headers.is_empty() {
        env.insert(format!("{prefix}_HEADERS"), serde_json::to_string(&target.headers).map_err(io::Error::other)?);
    }
    Ok(HttpMcpBridgeLaunch { command, args: vec![MCP_STDIO_BRIDGE_ARG.to_string(), prefix], env })
}

/// Call first thing in `main`: when this process was started as the bridge,
/// runs it to completion and returns the exit code to exit with.
pub fn bridge_main_if_requested() -> Option<std::process::ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != MCP_STDIO_BRIDGE_ARG {
        return None;
    }
    let Some(prefix) = args.next().and_then(|prefix| prefix.into_string().ok()) else {
        return Some(std::process::ExitCode::from(1));
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => return Some(std::process::ExitCode::from(1)),
    };
    let code = runtime.block_on(run_http_mcp_bridge(&prefix));
    Some(std::process::ExitCode::from(code))
}

/// Run the bridge on this process's stdio, reading `<prefix>_URL` and the
/// optional `<prefix>_HEADERS` (a JSON object) from the environment. Returns
/// the exit code: 1 without a URL, 0 once stdin closed.
pub async fn run_http_mcp_bridge(prefix: &str) -> u8 {
    let Ok(url) = std::env::var(format!("{prefix}_URL")) else { return 1 };
    if url.is_empty() {
        return 1;
    }
    let headers = std::env::var(format!("{prefix}_HEADERS"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(
                map.into_iter()
                    .map(|(key, value)| (key, value.as_str().map_or_else(|| value.to_string(), str::to_string)))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default();
    match serve_http_mcp_bridge(tokio::io::stdin(), tokio::io::stdout(), HttpMcpBridgeTarget { url, headers }).await {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Bridge `input` lines to `target` and write answers to `output`, until
/// `input` ends. Requests in flight when it ends are abandoned.
pub async fn serve_http_mcp_bridge<I, O>(input: I, mut output: O, target: HttpMcpBridgeTarget) -> io::Result<()>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin + Send + 'static,
{
    let (sender, mut lines_out) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = lines_out.recv().await {
            output.write_all(line.as_bytes()).await?;
            output.flush().await?;
        }
        io::Result::Ok(())
    });
    let bridge = Arc::new(Bridge::new(target, sender)?);
    let mut inflight = JoinSet::new();
    let mut lines = LineReader::new(input, MAX_PROTOCOL_FRAME_BYTES);
    while let Ok(Some(line)) = lines.next_line().await {
        let line = String::from_utf8_lossy(&line).trim().to_string();
        if !line.is_empty() {
            inflight.spawn(bridge.clone().forward(line));
        }
        while inflight.try_join_next().is_some() {}
    }
    bridge.closing.store(true, Ordering::SeqCst);
    inflight.abort_all();
    while inflight.join_next().await.is_some() {}
    drop(bridge);
    writer.await.map_err(io::Error::other)?
}

struct Bridge {
    client: reqwest::Client,
    url: String,
    headers: reqwest::header::HeaderMap,
    out: mpsc::UnboundedSender<String>,
    closing: AtomicBool,
}

#[derive(Serialize)]
struct ErrorReply<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: i64,
    message: String,
}

fn parse_message(raw: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str(raw) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

impl Bridge {
    fn new(target: HttpMcpBridgeTarget, out: mpsc::UnboundedSender<String>) -> io::Result<Self> {
        use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
        let mut headers = HeaderMap::new();
        for (name, value) in &target.headers {
            if let (Ok(name), Ok(value)) = (HeaderName::try_from(name.as_str()), HeaderValue::try_from(value.as_str())) {
                headers.insert(name, value);
            }
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json, text/event-stream"));
        let client = reqwest::Client::builder().build().map_err(io::Error::other)?;
        Ok(Self { client, url: target.url, headers, out, closing: AtomicBool::new(false) })
    }

    fn send_line(&self, line: String) {
        if !self.closing.load(Ordering::SeqCst) {
            let _ = self.out.send(line);
        }
    }

    fn send_raw(&self, text: &str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.send_line(format!("{trimmed}\n"));
        }
    }

    fn send_error(&self, id: Option<&Value>, message: String) {
        let Some(id) = id else { return };
        let reply = ErrorReply { jsonrpc: "2.0", id, error: ErrorBody { code: -32603, message } };
        if let Ok(text) = serde_json::to_string(&reply) {
            self.send_line(format!("{text}\n"));
        }
    }

    async fn forward(self: Arc<Self>, raw: String) {
        let id = parse_message(&raw).and_then(|mut message| message.remove("id"));
        let sent = self.client.post(&self.url).headers(self.headers.clone()).body(raw).send().await;
        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                if !self.closing.load(Ordering::SeqCst) {
                    self.send_error(id.as_ref(), error.to_string());
                }
                return;
            }
        };
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = futures_util::stream::unfold(response, |mut response| async move {
            match response.chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk), response)),
                Ok(None) => None,
                Err(error) => Some((Err(error.to_string()), response)),
            }
        });
        self.deliver(id.as_ref(), status, &content_type, Box::pin(body)).await;
    }

    async fn deliver<S>(&self, id: Option<&Value>, status: u16, content_type: &str, mut body: S)
    where
        S: Stream<Item = Result<Bytes, String>> + Unpin,
    {
        if status == 202 || status == 204 {
            return;
        }
        if !(200..300).contains(&status) {
            self.send_error(id, format!("HTTP {status}"));
            return;
        }
        if content_type.contains("text/event-stream") {
            let mut decoder = SseDecoder::new(MAX_PROTOCOL_FRAME_BYTES);
            let mut events = std::collections::VecDeque::new();
            let mut answered = false;
            let failure = loop {
                let fed = match body.next().await {
                    Some(Ok(chunk)) => decoder.feed(&chunk, &mut events).map_err(|error| error.to_string()),
                    Some(Err(error)) => Err(error),
                    None => {
                        let finished = decoder.finish(&mut events).map_err(|error| error.to_string());
                        self.flush(&mut events, id, &mut answered);
                        break finished.err();
                    }
                };
                self.flush(&mut events, id, &mut answered);
                if let Err(error) = fed {
                    break Some(error);
                }
            };
            if let Some(error) = failure
                && !self.closing.load(Ordering::SeqCst) && !answered {
                    self.send_error(id, error);
                }
            return;
        }
        let mut text = Vec::new();
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(chunk) => text.extend_from_slice(&chunk),
                Err(error) => {
                    if !self.closing.load(Ordering::SeqCst) {
                        self.send_error(id, error);
                    }
                    return;
                }
            }
        }
        let text = String::from_utf8_lossy(&text);
        if text.trim().is_empty() {
            return;
        }
        if serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok() {
            self.send_line(format!("{}\n", minify_json(&text)));
        } else {
            self.send_raw(&text);
        }
    }

    fn flush(&self, events: &mut std::collections::VecDeque<String>, id: Option<&Value>, answered: &mut bool) {
        for event in events.drain(..) {
            let payload = event.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            self.send_raw(payload);
            if let (false, Some(id)) = (*answered, id) {
                *answered = parse_message(payload).is_some_and(|message| {
                    message.get("id") == Some(id) && (message.contains_key("result") || message.contains_key("error"))
                });
            }
        }
    }
}

/// Valid JSON text without insignificant whitespace, keys in their order.
fn minify_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_whitespace() && c != '\u{feff}' {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    fn bridge() -> (Bridge, mpsc::UnboundedReceiver<String>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let target = HttpMcpBridgeTarget { url: "https://bridge.invalid".into(), headers: BTreeMap::new() };
        (Bridge::new(target, sender).unwrap(), receiver)
    }

    fn drain(receiver: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut writes = Vec::new();
        while let Ok(line) = receiver.try_recv() {
            writes.push(line);
        }
        writes
    }

    fn chunks(parts: Vec<Result<&'static [u8], &'static str>>) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
        futures_util::stream::iter(
            parts.into_iter().map(|part| part.map(Bytes::from_static).map_err(str::to_string)).collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn forwards_completed_events_before_eof_and_retains_split_lines_and_utf8() {
        let (bridge, mut receiver) = bridge();
        let (feed, body) = mpsc::unbounded_channel::<Result<Bytes, String>>();
        let body = futures_util::stream::unfold(body, |mut body| async move { body.recv().await.map(|item| (item, body)) });
        let id = Value::from(7);
        let delivery = bridge.deliver(Some(&id), 200, "text/event-stream", Box::pin(body));
        let feeder = async {
            for part in [&b": heartbeat\r\ndata: first\r"[..], b"\n\r", b"\ndata: [DONE]\n\ndata:  second\n"] {
                feed.send(Ok(Bytes::copy_from_slice(part))).unwrap();
            }
            for byte in "data: €\r\n\r\n".bytes() {
                feed.send(Ok(Bytes::copy_from_slice(&[byte]))).unwrap();
            }
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            let delivered = drain(&mut receiver);
            feed.send(Ok(Bytes::from_static(b"data: trailing"))).unwrap();
            drop(feed);
            delivered
        };
        let ((), delivered) = tokio::join!(delivery, feeder);
        assert_eq!(delivered, ["first\n", "second\n€\n"]);
        assert_eq!(drain(&mut receiver), ["trailing\n"]);
    }

    #[tokio::test]
    async fn reports_a_stream_error_after_forwarding_completed_events() {
        let (bridge, mut receiver) = bridge();
        let id = Value::from(7);
        let body = chunks(vec![Ok(b"data: ready\n\ndata: incomplete"), Err("broken stream")]);
        bridge.deliver(Some(&id), 200, "text/event-stream", body).await;
        let writes = drain(&mut receiver);
        assert_eq!(writes[0], "ready\n");
        assert_eq!(writes.len(), 2);
        let error: Value = serde_json::from_str(&writes[1]).unwrap();
        assert_eq!((error["id"].clone(), error["error"]["code"].clone()), (Value::from(7), Value::from(-32603)));
    }

    #[tokio::test]
    async fn keeps_one_answer_when_the_stream_fails_after_the_request_was_answered() {
        for response in [r#""result":{}"#, r#""result":null"#, r#""error":{"code":-32601,"message":"Unknown method"}"#] {
            let (bridge, mut receiver) = bridge();
            let answer = format!(r#"{{"jsonrpc":"2.0","id":7,{response}}}"#);
            let event: &'static str = Box::leak(format!("data: {answer}\n\n").into_boxed_str());
            let id = Value::from(7);
            bridge.deliver(Some(&id), 200, "text/event-stream", chunks(vec![Ok(event.as_bytes()), Err("broken")])).await;
            assert_eq!(drain(&mut receiver), [format!("{answer}\n")]);
        }
    }

    #[tokio::test]
    async fn still_reports_a_stream_error_when_the_event_did_not_answer_the_request() {
        for event in [r#"{"jsonrpc":"2.0","id":"7","result":{}}"#, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#] {
            let (bridge, mut receiver) = bridge();
            let data: &'static str = Box::leak(format!("data: {event}\n\n").into_boxed_str());
            let id = Value::from(7);
            bridge.deliver(Some(&id), 200, "text/event-stream", chunks(vec![Ok(data.as_bytes()), Err("broken")])).await;
            let writes = drain(&mut receiver);
            assert_eq!(writes[0], format!("{event}\n"));
            assert_eq!(writes.len(), 2);
        }
    }

    #[tokio::test]
    async fn still_forwards_json_raw_fallback_and_http_errors() {
        let (bridge, mut receiver) = bridge();
        let id = Value::from(7);
        bridge.deliver(Some(&id), 200, "application/json", chunks(vec![Ok(b" { \"x\": 1 } ")])).await;
        bridge.deliver(Some(&id), 200, "text/plain", chunks(vec![Ok(b" plain ")])).await;
        bridge.deliver(Some(&id), 204, "", chunks(vec![])).await;
        bridge.deliver(Some(&id), 503, "", chunks(vec![])).await;
        assert_eq!(
            drain(&mut receiver),
            [
                "{\"x\":1}\n",
                "plain\n",
                "{\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{\"code\":-32603,\"message\":\"HTTP 503\"}}\n"
            ]
        );
    }

    #[test]
    fn keeps_credentials_out_of_the_arguments() {
        let secret = "Bearer bridge-test-secret-token";
        let target = HttpMcpBridgeTarget {
            url: "http://127.0.0.1:1/mcp".into(),
            headers: [("Authorization".to_string(), secret.to_string())].into_iter().collect(),
        };
        let launch = create_http_mcp_bridge_launch(&target, BridgeLaunchOptions::default()).unwrap();
        assert_eq!(launch.args[0], MCP_STDIO_BRIDGE_ARG);
        let args = launch.args.join(" ");
        assert!(!args.contains(secret) && !args.contains(&target.url));
        let prefix = &launch.args[1];
        assert_eq!(launch.env[&format!("{prefix}_URL")], target.url);
        assert!(launch.env[&format!("{prefix}_HEADERS")].contains(secret));
        assert!(!format!("{launch:?}").contains(secret));
    }

    /// A minimal HTTP/1.1 server on 127.0.0.1 standing in for an MCP endpoint.
    async fn serve_mcp(seen: Arc<Mutex<Vec<(String, String)>>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(socket);
                    let (mut length, mut auth) = (0usize, String::new());
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':') {
                            match name.to_ascii_lowercase().as_str() {
                                "content-length" => length = value.trim().parse().unwrap_or(0),
                                "authorization" => auth = value.trim().to_string(),
                                _ => {}
                            }
                        }
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).await.unwrap();
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    let method = parsed["method"].as_str().unwrap_or("").to_string();
                    seen.lock().unwrap().push((method.clone(), auth));
                    let id = parsed.get("id").cloned();
                    let (status, content_type, body) = match (&id, method.as_str()) {
                        (None, _) => ("202 Accepted", "text/plain", String::new()),
                        (_, "fail") => ("500 Internal Server Error", "text/plain", "boom".to_string()),
                        (Some(id), "sse") => (
                            "200 OK",
                            "text/event-stream",
                            format!("event: message\ndata: {}\n\n", serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"ok": "sse"}})),
                        ),
                        (Some(id), _) => (
                            "200 OK",
                            "application/json",
                            serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"method": method}}).to_string(),
                        ),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = reader.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn bridges_stdio_json_rpc_to_http_with_headers_from_the_target() {
        let secret = "Bearer bridge-test-secret-token";
        let seen = Arc::new(Mutex::new(Vec::new()));
        let url = serve_mcp(seen.clone()).await;
        let target = HttpMcpBridgeTarget {
            url,
            headers: [("Authorization".to_string(), secret.to_string())].into_iter().collect(),
        };
        let (mut stdin, input) = tokio::io::duplex(1 << 16);
        let (output, stdout) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(serve_http_mcp_bridge(input, output, target));
        let mut answers = BufReader::new(stdout).lines();
        let mut received: Vec<Value> = Vec::new();
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"sse"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"fail"}"#,
        ] {
            stdin.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            // One at a time keeps the server's arrival order fixed.
            if !line.contains("notifications") {
                received.push(serde_json::from_str(&answers.next_line().await.unwrap().unwrap()).unwrap());
            } else {
                while seen.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            }
        }
        drop(stdin);
        served.await.unwrap().unwrap();
        let auth = secret.to_string();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                ("initialize".to_string(), auth.clone()),
                ("notifications/initialized".to_string(), auth.clone()),
                ("sse".to_string(), auth.clone()),
                ("fail".to_string(), auth),
            ]
        );
        assert_eq!(
            received,
            [
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"method": "initialize"}}),
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {"ok": "sse"}}),
                serde_json::json!({"jsonrpc": "2.0", "id": 3, "error": {"code": -32603, "message": "HTTP 500"}}),
            ]
        );
    }
}
