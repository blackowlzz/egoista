//! Behaviour of the session against a scripted fake `claude` (no process).
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use egoista_adapter_api::{ProviderRuntime, SessionEvent, StartOptions, TurnOptions};
use egoista_contracts as c;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    adapter::{ClaudeCodeRuntime, ClaudeOptions, SessionQueryFactory},
    cli_runtime::{MessageStream, PermissionHandler, QueryError, QueryOptions, QueryRuntime, ToolPermissionRequest},
};

#[derive(Default)]
struct Fake {
    init: Mutex<Vec<Result<Value, QueryError>>>,
    sent: Mutex<Vec<Value>>,
    requests: Mutex<Vec<Value>>,
    closed: Mutex<bool>,
}

#[async_trait]
impl QueryRuntime for Fake {
    async fn request(&self, request: Value) -> Result<Value, QueryError> {
        self.requests.lock().unwrap().push(request.clone());
        match request["subtype"].as_str() {
            Some("interrupt") => Ok(json!({ "still_queued": [] })),
            Some("mcp_status") => Ok(json!({ "mcpServers": [] })),
            _ => Ok(json!({})),
        }
    }
    async fn initialization_result(&self) -> Result<Value, QueryError> {
        let mut init = self.init.lock().unwrap();
        if init.is_empty() { Ok(json!({ "commands": [], "models": [] })) } else { init.remove(0) }
    }
    fn latest_commands(&self) -> Option<Vec<Value>> {
        None
    }
    fn send_user(&self, message: Value) {
        self.sent.lock().unwrap().push(message);
    }
    fn close(&self) {
        *self.closed.lock().unwrap() = true;
    }
}

type Feed = Arc<Mutex<Option<mpsc::Sender<Result<Value, QueryError>>>>>;

struct Harness {
    runtime: ClaudeCodeRuntime,
    fake: Arc<Fake>,
    feed: Feed,
    handler: Arc<Mutex<Option<Arc<dyn PermissionHandler>>>>,
    options: Arc<Mutex<Vec<QueryOptions>>>,
}

fn harness(fake: Fake) -> Harness {
    let fake = Arc::new(fake);
    let feed = Arc::new(Mutex::new(None));
    let handler = Arc::new(Mutex::new(None));
    let options = Arc::new(Mutex::new(vec![]));
    let factory: SessionQueryFactory = {
        let (fake, feed, handler, options) = (fake.clone(), feed.clone(), handler.clone(), options.clone());
        Arc::new(move |o, h, _| {
            options.lock().unwrap().push(o);
            *handler.lock().unwrap() = Some(h);
            let (tx, rx): (_, MessageStream) = mpsc::channel(64);
            *feed.lock().unwrap() = Some(tx);
            Ok((fake.clone() as Arc<dyn QueryRuntime>, rx))
        })
    };
    let runtime = ClaudeCodeRuntime::new(ClaudeOptions {
        environment: Some(Default::default()),
        query_factory: factory,
        stop_timeout: Duration::from_millis(200),
        ..Default::default()
    });
    Harness { runtime, fake, feed, handler, options }
}

impl Harness {
    async fn push(&self, message: Value) {
        let tx = self.feed.lock().unwrap().clone().unwrap();
        tx.send(Ok(message)).await.unwrap();
    }
}

async fn next_domain(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> Value {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.expect("event in time").expect("channel open");
        if let SessionEvent::Domain(d) = e {
            return serde_json::to_value(d).unwrap();
        }
    }
}

async fn start(h: &Harness) -> (egoista_adapter_api::SessionHandle, std::path::PathBuf) {
    let dir = std::env::temp_dir();
    let handle = h.runtime.start(&dir, StartOptions { approval: Some(c::ApprovalMode::Ask), ..Default::default() }).await.unwrap();
    (handle, dir)
}

#[tokio::test]
async fn starts_with_the_sdk_options_and_a_new_session_id() {
    let h = harness(Fake::default());
    let (handle, _) = start(&h).await;
    assert!(handle.thread.id.starts_with("claude-"));
    let o = h.options.lock().unwrap()[0].clone();
    assert!(o.can_use_tool && o.include_partial_messages && o.allow_dangerously_skip_permissions);
    assert_eq!(o.permission_mode.as_deref(), Some("default"));
    assert_eq!(o.setting_sources, Some(vec!["user".into(), "project".into(), "local".into()]));
    assert_eq!(o.session_id.as_deref(), Some(handle.thread.id.trim_start_matches("claude-")));
    assert!(o.resume.is_none());
    handle.session.dispose().await;
    assert!(*h.fake.closed.lock().unwrap());
}

#[tokio::test]
async fn a_streamed_turn_ends_with_usage_and_completion() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let thread = handle.thread.id.clone();
    let turn = handle.session.send_turn(&thread, "hi", &[], &TurnOptions::default()).await.unwrap();
    assert_eq!(next_domain(&mut handle.events).await["type"], "turn.started");
    assert_eq!(h.fake.sent.lock().unwrap()[0]["message"]["content"][0]["text"], "hi");

    h.push(json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}})).await;
    h.push(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}})).await;
    h.push(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}})).await;
    h.push(json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}})).await;
    h.push(json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}})).await;
    // The full message repeats the streamed text: it must not show twice.
    h.push(json!({"type":"assistant","message":{"id":"m1","model":"claude-opus-5-5","content":[{"type":"text","text":"Hello"}],"usage":{"input_tokens":10,"output_tokens":2}}})).await;
    h.push(json!({"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25,"usage":{"input_tokens":10,"output_tokens":2},
        "modelUsage":{"claude-opus-5-5":{"contextWindow":200000}}})).await;

    let started = next_domain(&mut handle.events).await;
    assert_eq!((started["type"].as_str(), started["item"]["id"].as_str(), started["item"]["status"].as_str()), (Some("item.started"), Some("m1-text-0"), Some("started")));
    assert_eq!(next_domain(&mut handle.events).await["textDelta"], "Hel");
    assert_eq!(next_domain(&mut handle.events).await["textDelta"], "lo");
    let done = next_domain(&mut handle.events).await;
    assert_eq!((done["type"].as_str(), done["item"]["text"].as_str()), (Some("item.completed"), Some("Hello")));
    let usage = next_domain(&mut handle.events).await;
    assert_eq!((usage["type"].as_str(), usage["usage"]["costUsd"].as_f64(), usage["usage"]["totalTokens"].as_f64()), (Some("usage.updated"), Some(0.25), Some(12.0)));
    let context = next_domain(&mut handle.events).await;
    assert_eq!((context["usage"]["contextWindow"].as_f64(), context["usage"]["totalTokens"].as_f64()), (Some(200000.0), Some(12.0)));
    let end = next_domain(&mut handle.events).await;
    assert_eq!((end["type"].as_str(), end["turnId"].as_str(), end["status"].as_str()), (Some("turn.completed"), Some(turn.as_str()), Some("completed")));
}

#[tokio::test]
async fn an_approval_waits_for_the_user() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let permissions = h.handler.lock().unwrap().clone().unwrap();
    let ask = tokio::spawn(async move {
        permissions
            .can_use_tool(
                ToolPermissionRequest {
                    request_id: "r".into(),
                    tool_name: "Bash".into(),
                    input: json!({"command":"ls"}),
                    tool_use_id: "tu1".into(),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
    });
    let requested = next_domain(&mut handle.events).await;
    assert_eq!(requested["type"], "approval.requested");
    assert_eq!((requested["request"]["kind"].as_str(), requested["request"]["command"].as_str()), (Some("command"), Some("ls")));
    let id = requested["request"]["id"].as_str().unwrap().to_owned();
    handle.session.respond_to_approval(&id, c::ApprovalDecision::Approve);
    assert_eq!(next_domain(&mut handle.events).await["type"], "approval.resolved");
    let answer = ask.await.unwrap().unwrap().unwrap();
    assert_eq!((answer["behavior"].as_str(), answer["toolUseID"].as_str(), answer["decisionClassification"].as_str()), (Some("allow"), Some("tu1"), Some("user_temporary")));
}

#[tokio::test]
async fn a_withdrawn_request_is_denied_and_resolved() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let permissions = h.handler.lock().unwrap().clone().unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let ask = tokio::spawn(async move {
        permissions
            .can_use_tool(ToolPermissionRequest { tool_name: "Write".into(), input: json!({"file_path":"/x"}), tool_use_id: "tu2".into(), ..Default::default() }, token)
            .await
    });
    assert_eq!(next_domain(&mut handle.events).await["request"]["kind"], "file_change");
    cancel.cancel();
    assert_eq!(next_domain(&mut handle.events).await["type"], "approval.resolved");
    let answer = ask.await.unwrap().unwrap().unwrap();
    assert_eq!((answer["behavior"].as_str(), answer["message"].as_str()), (Some("deny"), Some("Tool request was cancelled.")));
}

#[tokio::test]
async fn full_access_allows_without_asking() {
    let h = harness(Fake::default());
    let dir = std::env::temp_dir();
    let handle = h.runtime.start(&dir, StartOptions { approval: Some(c::ApprovalMode::Full), ..Default::default() }).await.unwrap();
    let permissions = h.handler.lock().unwrap().clone().unwrap();
    let answer = permissions
        .can_use_tool(ToolPermissionRequest { tool_name: "Bash".into(), input: json!({"command":"ls"}), tool_use_id: "t".into(), ..Default::default() }, CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer["behavior"], "allow");
    drop(handle);
}

#[tokio::test]
async fn a_stopped_run_is_interrupted_and_a_hung_one_is_abandoned() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let thread = handle.thread.id.clone();
    handle.session.send_turn(&thread, "go", &[], &TurnOptions::default()).await.unwrap();
    next_domain(&mut handle.events).await;
    handle.session.interrupt(&thread).await.unwrap();
    assert!(h.fake.requests.lock().unwrap().iter().any(|r| r["subtype"] == "interrupt"));
    h.push(json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["[ede_diagnostic] x"],"terminal_reason":"aborted_streaming"})).await;
    let end = next_domain(&mut handle.events).await;
    assert_eq!((end["type"].as_str(), end["status"].as_str()), (Some("turn.completed"), Some("interrupted")));

    // A Stop that no result ever follows ends the turn at the deadline and drops the process.
    handle.session.send_turn(&thread, "again", &[], &TurnOptions::default()).await.unwrap();
    next_domain(&mut handle.events).await;
    handle.session.interrupt(&thread).await.unwrap();
    let end = next_domain(&mut handle.events).await;
    assert_eq!((end["type"].as_str(), end["status"].as_str()), (Some("turn.completed"), Some("interrupted")));
    assert!(*h.fake.closed.lock().unwrap());
}

#[tokio::test]
async fn a_failed_run_reports_its_error() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let thread = handle.thread.id.clone();
    handle.session.send_turn(&thread, "go", &[], &TurnOptions::default()).await.unwrap();
    next_domain(&mut handle.events).await;
    h.push(json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Something broke"]})).await;
    let error = next_domain(&mut handle.events).await;
    assert_eq!((error["type"].as_str(), error["message"].as_str()), (Some("thread.error"), Some("Something broke")));
    assert_eq!(next_domain(&mut handle.events).await["status"], "failed");
}

#[tokio::test]
async fn a_process_that_ends_mid_turn_fails_the_turn_and_disconnects() {
    let h = harness(Fake::default());
    let (mut handle, _) = start(&h).await;
    let thread = handle.thread.id.clone();
    handle.session.send_turn(&thread, "go", &[], &TurnOptions::default()).await.unwrap();
    next_domain(&mut handle.events).await;
    drop(h.feed.lock().unwrap().take());
    let error = next_domain(&mut handle.events).await;
    assert_eq!(error["message"], "Claude Code session ended before the turn completed.");
    assert_eq!(next_domain(&mut handle.events).await["status"], "failed");
    loop {
        if matches!(handle.events.recv().await, Some(SessionEvent::Disconnected)) {
            break;
        }
    }
}

#[tokio::test]
async fn resume_falls_back_to_a_new_session_when_there_is_no_transcript() {
    let fake = Fake::default();
    fake.init.lock().unwrap().push(Err(QueryError::Process("Claude Code returned an error result: No conversation found with session ID: abc".into())));
    let h = harness(fake);
    let dir = std::env::temp_dir();
    let handle = h.runtime.resume("claude-abc", &dir, StartOptions::default()).await.unwrap();
    assert_eq!(handle.thread.id.as_str(), "claude-abc");
    let options = h.options.lock().unwrap().clone();
    assert_eq!(options.len(), 2);
    assert_eq!(options[0].resume.as_deref(), Some("abc"));
    assert!(options[1].resume.is_none());
    assert_eq!(options[1].session_id.as_deref(), Some("abc"));
}

#[tokio::test]
async fn model_listing_merges_live_rows_and_falls_back_to_the_catalog() {
    let h = harness(Fake::default());
    // The fake answers an empty model list: the catalog stands in, unless a refresh was asked for.
    let models = h.runtime.list_models(None, false, None).await.unwrap();
    assert_eq!(models[0].id, "claude-fable-5-1");
    assert!(h.runtime.list_models(None, true, None).await.is_err());
}

/// Needs the installed, signed-in `claude`: `cargo test -- --ignored live_`.
#[tokio::test]
#[ignore]
async fn live_model_discovery_and_commands() {
    let runtime = ClaudeCodeRuntime::default();
    let models = runtime.list_models(None, true, None).await.unwrap();
    assert!(!models.is_empty());
    println!("{:?}", models.iter().map(|m| m.id.clone()).collect::<Vec<_>>());
}
