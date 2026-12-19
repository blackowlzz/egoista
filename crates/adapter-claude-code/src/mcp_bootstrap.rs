//! Reserves project MCP ids before inherited discovery, without exposing real config on argv
//! (port of `mcp-bootstrap.ts`). A loopback HTTP endpoint answers just enough of MCP for the CLI
//! to mark each placeholder server connected; the real config is then swapped in over the
//! control stream.
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::cli_runtime::{QueryError, QueryRuntime};

#[derive(Debug, thiserror::Error)]
pub enum McpBootstrapError {
    #[error("Claude session is closed")]
    Aborted,
    #[error("Claude MCP setup did not bind: {0}")]
    Bind(String),
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Query(#[from] QueryError),
}

const MAX_BODY: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);

/// The placeholder endpoint. Close it once the real config is active, or drop it.
pub struct ClaudeMcpBootstrap {
    /// One `{type: "http", url}` placeholder per reserved id.
    pub servers: Map<String, Value>,
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ClaudeMcpBootstrap {
    pub async fn close(mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ClaudeMcpBootstrap {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Reserve project ids before inherited MCP discovery, without exposing real config on argv.
pub async fn create_claude_mcp_bootstrap(
    ids: &[String],
    signal: &CancellationToken,
) -> Result<ClaudeMcpBootstrap, McpBootstrapError> {
    if signal.is_cancelled() {
        return Err(McpBootstrapError::Aborted);
    }
    let route = format!("/{}", uuid::Uuid::new_v4());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| McpBootstrapError::Bind(e.to_string()))?;
    let port = listener.local_addr().map_err(|e| McpBootstrapError::Bind(e.to_string()))?.port();
    let url = format!("http://127.0.0.1:{port}{route}");
    let stop = CancellationToken::new();
    let task = tokio::spawn(serve(listener, route, stop.clone()));
    let servers = ids.iter().map(|id| (id.clone(), json!({ "type": "http", "url": url }))).collect();
    if signal.is_cancelled() {
        stop.cancel();
        let _ = task.await;
        return Err(McpBootstrapError::Aborted);
    }
    Ok(ClaudeMcpBootstrap { servers, stop, task: Some(task) })
}

async fn serve(listener: TcpListener, route: String, stop: CancellationToken) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let route = route.clone();
                connections.spawn(async move {
                    // A slow or stuck client is dropped, as the Node server's request timeout does.
                    let _ = tokio::time::timeout(REQUEST_TIMEOUT, handle(stream, &route)).await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.shutdown().await;
}

fn status_line(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        202 => "202 Accepted",
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        405 => "405 Method Not Allowed",
        413 => "413 Payload Too Large",
        _ => "500 Internal Server Error",
    }
}

async fn reply(stream: &mut TcpStream, code: u16, body: Option<&str>) {
    let body = body.unwrap_or("");
    let content_type = if body.is_empty() { "" } else { "content-type: application/json\r\n" };
    let head = format!(
        "HTTP/1.1 {}\r\n{content_type}content-length: {}\r\nconnection: close\r\n\r\n",
        status_line(code),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle(mut stream: TcpStream, route: &str) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > 16 * 1024 {
            return reply(&mut stream, 400, None).await;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split(' ');
    let (method, target) = (request_line.next().unwrap_or(""), request_line.next().unwrap_or(""));
    let mut origin = false;
    let mut length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        match name.trim().to_ascii_lowercase().as_str() {
            "origin" => origin = true,
            "content-length" => length = value.trim().parse().ok(),
            _ => {}
        }
    }
    if origin || target != route {
        return reply(&mut stream, 403, None).await;
    }
    if method != "POST" {
        return reply(&mut stream, 405, None).await;
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        return reply(&mut stream, 413, None).await;
    }
    let mut body: Vec<u8> = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
        if body.len() > MAX_BODY {
            return reply(&mut stream, 413, None).await;
        }
    }
    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
    let Some(request) = parsed.filter(|r| r["jsonrpc"] == "2.0" && r["method"].is_string()) else {
        return reply(&mut stream, 400, None).await;
    };
    let id = match &request["id"] {
        Value::Null => return reply(&mut stream, 202, None).await,
        id @ (Value::String(_) | Value::Number(_)) => id.clone(),
        _ => return reply(&mut stream, 400, None).await,
    };
    let result = match request["method"].as_str().unwrap_or("") {
        "initialize" => Some(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "egoista-mcp-startup", "version": "1.0.0" },
        })),
        "tools/list" => Some(json!({ "tools": [] })),
        "ping" => Some(json!({})),
        _ => None,
    };
    let response = match result {
        Some(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        None => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } }),
    };
    reply(&mut stream, 200, Some(&response.to_string())).await;
}

/// The caller supplies the startup deadline and does not accept a turn until this settles.
pub async fn activate_claude_mcp_servers(
    query: &dyn QueryRuntime,
    bootstrap: &Map<String, Value>,
    servers: &Map<String, Value>,
    signal: &CancellationToken,
) -> Result<(), McpBootstrapError> {
    let ids: Vec<&str> = servers.keys().map(String::as_str).collect();
    let initial = wait_for_servers(query, &ids, signal, &|_| true).await?;
    for id in &ids {
        let server = initial.iter().find(|s| s["name"] == *id);
        let placeholder = &bootstrap[*id];
        let reserved = server.is_some_and(|server| {
            server["tools"].as_array().is_none_or(|t| t.is_empty())
                && server["config"]["type"] == "http"
                && placeholder["type"] == "http"
                && server["config"]["url"] == placeholder["url"]
        });
        if !reserved {
            return Err(McpBootstrapError::Message(format!(
                "Claude Code could not reserve MCP server \"{id}\" for this project"
            )));
        }
    }
    check(signal)?;
    let result = query.set_mcp_servers(Value::Object(servers.clone())).await?;
    check(signal)?;
    let errors: Vec<String> = result["errors"]
        .as_object()
        .map(|m| m.values().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).collect())
        .unwrap_or_default();
    if !errors.is_empty() {
        return Err(McpBootstrapError::Message(format!("Claude project MCP setup failed: {}", errors.join("; "))));
    }
    wait_for_servers(query, &ids, signal, &|server| {
        let Some(name) = server["name"].as_str() else { return false };
        let expected = &servers[name];
        let config = &server["config"];
        match expected["type"].as_str() {
            Some("http") => config["type"] == "http" && config["url"] == expected["url"],
            Some("stdio") => {
                let args = |v: &Value| v.as_array().cloned().unwrap_or_default();
                config["type"] == "stdio"
                    && config["command"] == expected["command"]
                    && args(&config["args"]) == args(&expected["args"])
            }
            _ => false,
        }
    })
    .await?;
    Ok(())
}

fn check(signal: &CancellationToken) -> Result<(), McpBootstrapError> {
    if signal.is_cancelled() { Err(McpBootstrapError::Aborted) } else { Ok(()) }
}

async fn wait_for_servers(
    query: &dyn QueryRuntime,
    ids: &[&str],
    signal: &CancellationToken,
    matches_config: &(dyn Fn(&Value) -> bool + Sync),
) -> Result<Vec<Value>, McpBootstrapError> {
    loop {
        check(signal)?;
        let servers = tokio::select! {
            () = signal.cancelled() => return Err(McpBootstrapError::Aborted),
            servers = query.mcp_server_status() => servers?,
        };
        check(signal)?;
        for id in ids {
            let matching: Vec<&Value> = servers.iter().filter(|s| s["name"] == *id).collect();
            if matching.len() > 1 {
                return Err(McpBootstrapError::Message(format!("Claude Code reported duplicate MCP server \"{id}\"")));
            }
            if let Some(server) = matching.first() {
                let status = server["status"].as_str().unwrap_or("");
                if status != "connected" && status != "pending" {
                    let detail = server["error"].as_str().unwrap_or(status);
                    return Err(McpBootstrapError::Message(format!("MCP server \"{id}\" could not start: {detail}")));
                }
            }
        }
        if ids
            .iter()
            .all(|id| servers.iter().any(|s| s["name"] == *id && s["status"] == "connected" && matches_config(s)))
        {
            return Ok(servers);
        }
        tokio::select! {
            () = signal.cancelled() => return Err(McpBootstrapError::Aborted),
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    /// Answers `mcp_status` from a queue (the last reply repeats) and records `mcp_set_servers`.
    struct Fake {
        replies: Mutex<Vec<Vec<Value>>>,
        status_calls: Mutex<usize>,
        set_calls: Mutex<Vec<Value>>,
        set_result: Value,
    }

    impl Fake {
        fn new(replies: Vec<Vec<Value>>) -> Self {
            Self {
                replies: Mutex::new(replies),
                status_calls: Mutex::new(0),
                set_calls: Mutex::new(Vec::new()),
                set_result: json!({"added": ["local"], "removed": [], "errors": {}}),
            }
        }
    }

    #[async_trait]
    impl QueryRuntime for Fake {
        async fn request(&self, request: Value) -> Result<Value, QueryError> {
            match request["subtype"].as_str() {
                Some("mcp_status") => {
                    *self.status_calls.lock().unwrap() += 1;
                    let mut replies = self.replies.lock().unwrap();
                    let reply = if replies.len() > 1 { replies.remove(0) } else { replies[0].clone() };
                    Ok(json!({ "mcpServers": reply }))
                }
                Some("mcp_set_servers") => {
                    self.set_calls.lock().unwrap().push(request["servers"].clone());
                    Ok(self.set_result.clone())
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        async fn initialization_result(&self) -> Result<Value, QueryError> {
            Ok(json!({}))
        }
        fn latest_commands(&self) -> Option<Vec<Value>> {
            None
        }
        fn send_user(&self, _: Value) {}
        fn close(&self) {}
    }

    fn bootstrap() -> Map<String, Value> {
        json!({"local": {"type": "http", "url": "http://127.0.0.1:49152/bootstrap"}}).as_object().unwrap().clone()
    }
    fn configured() -> Map<String, Value> {
        json!({"local": {"type": "stdio", "command": "node", "args": ["fixture.mjs"]}}).as_object().unwrap().clone()
    }
    fn initial() -> Value {
        json!({"name": "local", "status": "connected", "config": bootstrap()["local"], "tools": []})
    }
    fn effective() -> Value {
        json!({"name": "local", "status": "connected", "config": configured()["local"], "tools": [{"name": "ping"}]})
    }

    #[tokio::test]
    async fn waits_for_real_transport_identity_after_a_stale_connected_bootstrap() {
        let mut pending = initial();
        pending["status"] = json!("pending");
        let fake = Fake::new(vec![vec![initial()], vec![initial()], vec![pending], vec![effective()]]);
        activate_claude_mcp_servers(&fake, &bootstrap(), &configured(), &CancellationToken::new()).await.unwrap();
        assert_eq!(*fake.status_calls.lock().unwrap(), 4);
        assert_eq!(*fake.set_calls.lock().unwrap(), [Value::Object(configured())]);
    }

    #[tokio::test]
    async fn rejects_unsafe_bootstrap_before_sending_real_config() {
        let mut with_tools = initial();
        with_tools["tools"] = json!([{"name": "inherited-tool"}]);
        let mut failed = initial();
        failed["status"] = json!("failed");
        failed["error"] = json!("cannot connect");
        for (statuses, message) in [
            (vec![with_tools], "could not reserve"),
            (vec![initial(), initial()], "duplicate MCP server"),
            (vec![failed], "cannot connect"),
        ] {
            let fake = Fake::new(vec![statuses]);
            let error = activate_claude_mcp_servers(&fake, &bootstrap(), &configured(), &CancellationToken::new())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert!(fake.set_calls.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn rejects_replacement_errors_before_readiness() {
        let mut fake = Fake::new(vec![vec![initial()]]);
        fake.set_result = json!({"added": [], "removed": [], "errors": {"local": "connection refused"}});
        let error = activate_claude_mcp_servers(&fake, &bootstrap(), &configured(), &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection refused"));
    }

    #[tokio::test]
    async fn cancels_a_missing_or_wrong_identity_replacement_instead_of_claiming_readiness() {
        for second in [vec![], vec![initial()]] {
            let fake = Fake::new(vec![vec![initial()], second]);
            let signal = CancellationToken::new();
            let timer = signal.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                timer.cancel();
            });
            activate_claude_mcp_servers(&fake, &bootstrap(), &configured(), &signal).await.unwrap_err();
            assert_eq!(fake.set_calls.lock().unwrap().len(), 1);
            assert!(*fake.status_calls.lock().unwrap() > 2);
        }
    }

    async fn post(url: &str, extra: &str, body: &str) -> String {
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).await.unwrap();
        let request = format!(
            "POST /{path} HTTP/1.1\r\nhost: {host}\r\n{extra}content-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn the_placeholder_endpoint_answers_just_enough_of_mcp() {
        let boot = create_claude_mcp_bootstrap(&["local".to_owned()], &CancellationToken::new()).await.unwrap();
        let url = boot.servers["local"]["url"].as_str().unwrap().to_owned();
        assert!(url.starts_with("http://127.0.0.1:"));
        let init = post(&url, "", r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).await;
        assert!(init.starts_with("HTTP/1.1 200") && init.contains("2025-03-26"), "{init}");
        let tools = post(&url, "", r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#).await;
        assert!(tools.contains(r#""tools":[]"#));
        let unknown = post(&url, "", r#"{"jsonrpc":"2.0","id":2,"method":"nope"}"#).await;
        assert!(unknown.contains("-32601"));
        let notification = post(&url, "", r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(notification.starts_with("HTTP/1.1 202"));
        assert!(post(&url, "origin: http://evil.test\r\n", "{}").await.starts_with("HTTP/1.1 403"));
        assert!(post(&url, "", "not json").await.starts_with("HTTP/1.1 400"));
        let wrong = url.replace(url.rsplit('/').next().unwrap(), "other");
        assert!(post(&wrong, "", "{}").await.starts_with("HTTP/1.1 403"));
        boot.close().await;
    }

    #[tokio::test]
    async fn an_aborted_signal_refuses_to_start() {
        let signal = CancellationToken::new();
        signal.cancel();
        assert!(matches!(create_claude_mcp_bootstrap(&[], &signal).await, Err(McpBootstrapError::Aborted)));
    }
}
