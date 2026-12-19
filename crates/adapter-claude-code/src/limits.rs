//! Claude's plan limits: the full `get_usage` read and the windows a live `rate_limit_event`
//! reports (port of `limits.ts`). The read asks Claude's own control stream; no credentials.
use std::time::Duration;

use chrono::DateTime;
use egoista_contracts as c;
use egoista_proc::{platform::Env, process_env};
use serde_json::{Map, Value, json};

use crate::{
    account_home::with_claude_account,
    cli_runtime::{QueryFactory, QueryOptions},
};

#[derive(Debug, Clone, PartialEq)]
pub enum ClaudeLimitSource {
    Ready(Vec<c::ProviderLimit>),
    /// Plan limits do not apply (API key, Bedrock, Vertex).
    Unavailable,
}

/// Only these messages leave the adapter; the CLI's own text can carry account details.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("Claude usage response was invalid.")]
    Invalid,
    #[error("Claude did not report plan limits this time.")]
    NotReported,
    /// A missed deadline, so the caller can stop repeating a read that never finishes.
    #[error("Claude usage request timed out.")]
    TimedOut,
    #[error("Claude usage request failed.")]
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeLimitSourceOptions {
    pub environment: Option<Env>,
    /// Read the plan of the account in this config folder. Absent: the default account.
    pub account_home: Option<String>,
    pub timeout: Option<Duration>,
}

const TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_MINUTES: i64 = 5 * 60;
const WEEK_MINUTES: i64 = 7 * 24 * 60;

fn limit(
    id: &str,
    label: &str,
    used_percent: f64,
    resets_at: Option<i64>,
    window_minutes: Option<i64>,
) -> c::ProviderLimit {
    let mut row = Map::new();
    row.insert("id".into(), json!(id));
    row.insert("label".into(), json!(label));
    row.insert("usedPercent".into(), json!(used_percent));
    if let Some(at) = resets_at {
        row.insert("resetsAt".into(), json!(at));
    }
    if let Some(minutes) = window_minutes {
        row.insert("windowMinutes".into(), json!(minutes));
    }
    serde_json::from_value(Value::Object(row)).expect("a limit row the contract accepts")
}

/// `utilization` (clamped to 0..=100, `None` for null) and `resets_at` of one window.
struct UsageWindow {
    utilization: Option<f64>,
    resets_at: Option<i64>,
}

/// `Err` when the value is not a window; a missing key counts as invalid, as with the zod schema.
fn usage_window(value: &Value) -> Result<UsageWindow, LimitError> {
    let object = value.as_object().ok_or(LimitError::Invalid)?;
    let utilization = match object.get("utilization") {
        Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.as_f64().ok_or(LimitError::Invalid)?.clamp(0.0, 100.0)),
        _ => return Err(LimitError::Invalid),
    };
    let resets_at = match object.get("resets_at") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => {
            Some(DateTime::parse_from_rfc3339(text).map_err(|_| LimitError::Invalid)?.timestamp_millis())
        }
        _ => return Err(LimitError::Invalid),
    };
    Ok(UsageWindow { utilization, resets_at })
}

/// A nullish window: absent and `null` are none, anything else must parse.
fn optional_window(object: &Map<String, Value>, key: &str) -> Result<Option<UsageWindow>, LimitError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => usage_window(value).map(Some),
    }
}

fn window_row(id: &str, label: &str, window: Option<&UsageWindow>, minutes: Option<i64>) -> Option<c::ProviderLimit> {
    let window = window?;
    Some(limit(id, label, window.utilization?, window.resets_at, minutes))
}

fn model_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    slug
}

/// The plan limits in a `get_usage` answer.
pub fn map_claude_usage(value: &Value) -> Result<ClaudeLimitSource, LimitError> {
    let object = value.as_object().ok_or(LimitError::Invalid)?;
    let available = object.get("rate_limits_available").and_then(Value::as_bool).ok_or(LimitError::Invalid)?;
    let rate_limits = match object.get("rate_limits") {
        Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        _ => return Err(LimitError::Invalid),
    };
    // Only `rate_limits_available: false` means plan limits do not apply. Available limits that
    // came back null are a read that failed, not "no plan limits".
    let Some(rate_limits) = rate_limits else {
        return if available { Err(LimitError::NotReported) } else { Ok(ClaudeLimitSource::Unavailable) };
    };
    // Validate every window before judging availability, as the schema does.
    let five_hour = optional_window(rate_limits, "five_hour")?;
    let seven_day = optional_window(rate_limits, "seven_day")?;
    let oauth_apps = optional_window(rate_limits, "seven_day_oauth_apps")?;
    let opus = optional_window(rate_limits, "seven_day_opus")?;
    let sonnet = optional_window(rate_limits, "seven_day_sonnet")?;
    let mut scoped: Vec<(String, UsageWindow)> = Vec::new();
    match rate_limits.get("model_scoped") {
        None => {}
        Some(Value::Array(list)) => {
            for entry in list {
                let name = entry.get("display_name").and_then(Value::as_str).ok_or(LimitError::Invalid)?;
                scoped.push((name.to_owned(), usage_window(entry)?));
            }
        }
        Some(_) => return Err(LimitError::Invalid),
    }
    let extra = match rate_limits.get("extra_usage") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let enabled = map.get("is_enabled").and_then(Value::as_bool).ok_or(LimitError::Invalid)?;
            let utilization = match map.get("utilization") {
                Some(Value::Null) => None,
                Some(Value::Number(n)) => Some(n.as_f64().ok_or(LimitError::Invalid)?.clamp(0.0, 100.0)),
                _ => return Err(LimitError::Invalid),
            };
            Some((enabled, utilization))
        }
        Some(_) => return Err(LimitError::Invalid),
    };
    if !available {
        return Ok(ClaudeLimitSource::Unavailable);
    }

    let mut limits: Vec<c::ProviderLimit> = [
        window_row("five_hour", "Session", five_hour.as_ref(), Some(SESSION_MINUTES)),
        window_row("seven_day", "Weekly", seven_day.as_ref(), Some(WEEK_MINUTES)),
        window_row("seven_day_sonnet", "Sonnet weekly", sonnet.as_ref(), Some(WEEK_MINUTES)),
        window_row("seven_day_opus", "Opus weekly", opus.as_ref(), Some(WEEK_MINUTES)),
        window_row("seven_day_oauth_apps", "OAuth apps weekly", oauth_apps.as_ref(), Some(WEEK_MINUTES)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut labels: Vec<String> = limits.iter().map(|l| serde_json::to_value(l).unwrap()["label"].as_str().unwrap().to_owned()).collect();
    for (display_name, window) in &scoped {
        let name = display_name.trim();
        if name.is_empty() {
            continue;
        }
        let mut chars = name.chars();
        let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
        let label = format!("{first}{} weekly", chars.as_str());
        if labels.contains(&label) {
            continue;
        }
        let slug = model_slug(name);
        if slug.is_empty() {
            continue;
        }
        let Some(row) = window_row(&format!("model:{slug}"), &label, Some(window), Some(WEEK_MINUTES)) else { continue };
        limits.push(row);
        labels.push(label);
    }
    if let Some((true, Some(percent))) = extra {
        limits.push(limit("extra_usage", "Extra usage", percent, None, None));
    }
    Ok(ClaudeLimitSource::Ready(limits))
}

/// The windows a live event can report, under the row ids and labels the full read uses.
fn live_window(kind: &str) -> Option<(&'static str, i64)> {
    match kind {
        "five_hour" => Some(("Session", SESSION_MINUTES)),
        "seven_day" => Some(("Weekly", WEEK_MINUTES)),
        "seven_day_sonnet" => Some(("Sonnet weekly", WEEK_MINUTES)),
        "seven_day_opus" => Some(("Opus weekly", WEEK_MINUTES)),
        _ => None,
    }
}

/// One `unifiedWindows` entry: kind, utilization, reset time.
type LiveWindowRow<'a> = (&'a String, Option<f64>, Option<f64>);

/// The event reports utilization as a fraction; anything else is a unit this mapping does not know.
fn fraction(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|v| (0.0..=1.0).contains(v))
}

fn epoch_seconds(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|v| *v > 0.0 && v.is_finite())
}

fn live_row(kind: &str, utilization: Option<f64>, resets_at: Option<f64>) -> Option<c::ProviderLimit> {
    let (label, minutes) = live_window(kind)?;
    let utilization = utilization?;
    Some(limit(
        kind,
        label,
        (utilization * 10_000.0).round() / 100.0,
        resets_at.map(|seconds| (seconds * 1000.0) as i64),
        Some(minutes),
    ))
}

/// The plan-limit windows a `rate_limit_event` reports during a turn. Claude Code lists the windows
/// an event reports in `unifiedWindows` (utilization as a fraction, reset times in epoch seconds)
/// and sets the top-level `utilization` only near a limit. A refused request with no utilization
/// means the window is used up. Windows this mapping does not know, such as overage, are left to
/// the full read rather than guessed.
pub fn map_claude_rate_limit_event(info: &Value) -> Vec<c::ProviderLimit> {
    let Some(object) = info.as_object() else { return vec![] };
    let text = |key: &str| match object.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(()),
    };
    let (Ok(status), Ok(rate_limit_type)) = (text("status"), text("rateLimitType")) else { return vec![] };
    let utilization = fraction(object.get("utilization"));
    let resets_at = epoch_seconds(object.get("resetsAt"));
    // A record whose values are not all objects is dropped whole.
    let windows: Option<Vec<LiveWindowRow>> = object.get("unifiedWindows").and_then(Value::as_object).and_then(|map| {
        map.iter()
            .map(|(kind, window)| {
                window.as_object().map(|w| (kind, fraction(w.get("utilization")), epoch_seconds(w.get("resetsAt"))))
            })
            .collect()
    });
    let mut rows: Vec<c::ProviderLimit> = match (&windows, rate_limit_type) {
        (Some(windows), _) => windows.iter().filter_map(|(kind, u, r)| live_row(kind, *u, *r)).collect(),
        (None, Some(kind)) => live_row(kind, utilization, resets_at).into_iter().collect(),
        (None, None) => vec![],
    };
    if let (Some("rejected"), Some(kind)) = (status, rate_limit_type) {
        let listed = rows.iter().any(|row| serde_json::to_value(row).unwrap()["id"] == kind);
        if !listed {
            let window_reset = windows.as_ref().and_then(|w| w.iter().find(|(k, ..)| k.as_str() == kind)).and_then(|(_, _, r)| *r);
            rows.extend(live_row(kind, Some(1.0), window_reset.or(resets_at)));
        }
    }
    rows
}

/// The limit read starts a full CLI only to ask one control question, so it turns off the startup
/// work an interactive session does.
fn limit_read_environment(mut env: Env) -> Env {
    // claude.ai connectors are fetched outside the filesystem settings.
    env.insert("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into());
    // IDE detection walks the process list.
    env.insert("CLAUDE_CODE_AUTO_CONNECT_IDE".into(), "0".into());
    // A read must never install an IDE extension.
    env.insert("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".into(), "1".into());
    // An inherited value would make the CLI treat the read as an IDE terminal.
    env.remove("FORCE_CODE_TERMINAL");
    env
}

/// Read Claude's own structured /usage data without accessing its credentials. Asks Claude to skip
/// the local transcript scan behind `/usage`'s behaviors section, which plan limits never use; an
/// older CLI that predates the option scans, so on a long history it reports a timeout here.
pub async fn claude_limit_source(
    factory: &QueryFactory,
    options: &ClaudeLimitSourceOptions,
) -> Result<ClaudeLimitSource, LimitError> {
    let base = options.environment.clone().unwrap_or_else(process_env);
    let (query, _messages) = factory(QueryOptions {
        cwd: std::env::current_dir().ok(),
        env: Some(limit_read_environment(with_claude_account(base, options.account_home.as_deref()))),
        persist_session: false,
        allowed_tools: vec![],
        mcp_servers: Some(Map::new()),
        strict_mcp_config: true,
        setting_sources: Some(vec![]),
        ..Default::default()
    })
    .map_err(|_| LimitError::Failed)?;
    let outcome = tokio::time::timeout(options.timeout.unwrap_or(TIMEOUT), query.get_usage(true)).await;
    query.shutdown().await;
    match outcome {
        Err(_) => Err(LimitError::TimedOut),
        Ok(Err(_)) => Err(LimitError::Failed),
        Ok(Ok(usage)) => map_claude_usage(&usage),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::*;
    use crate::cli_runtime::{QueryError, QueryRuntime};

    fn rows(limits: &[c::ProviderLimit]) -> Value {
        serde_json::to_value(limits).unwrap()
    }

    fn ready(value: Value) -> Value {
        match map_claude_usage(&value).unwrap() {
            ClaudeLimitSource::Ready(limits) => rows(&limits),
            ClaudeLimitSource::Unavailable => panic!("unavailable"),
        }
    }

    fn ms(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text).unwrap().timestamp_millis()
    }

    #[test]
    fn maps_every_reported_window_and_reset_time() {
        let got = ready(json!({
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": {"utilization": 42.5, "resets_at": "2026-08-22T10:00:00Z"},
                "seven_day": {"utilization": 80, "resets_at": "2026-08-25T00:00:00Z"},
                "seven_day_sonnet": {"utilization": 0, "resets_at": null},
                "seven_day_opus": null,
                "seven_day_oauth_apps": {"utilization": null, "resets_at": null},
                "model_scoped": [{"display_name": "fable", "utilization": 55, "resets_at": "2026-08-26T00:00:00Z"}],
                "extra_usage": {"is_enabled": true, "utilization": 12},
            },
        }));
        assert_eq!(
            got,
            json!([
                {"id": "five_hour", "label": "Session", "usedPercent": 42.5, "resetsAt": ms("2026-08-22T10:00:00Z"), "windowMinutes": 300},
                {"id": "seven_day", "label": "Weekly", "usedPercent": 80.0, "resetsAt": ms("2026-08-25T00:00:00Z"), "windowMinutes": 10080},
                {"id": "seven_day_sonnet", "label": "Sonnet weekly", "usedPercent": 0.0, "windowMinutes": 10080},
                {"id": "model:fable", "label": "Fable weekly", "usedPercent": 55.0, "resetsAt": ms("2026-08-26T00:00:00Z"), "windowMinutes": 10080},
                {"id": "extra_usage", "label": "Extra usage", "usedPercent": 12.0},
            ])
        );
    }

    #[test]
    fn maps_the_rate_limits_claude_code_reports_today() {
        let got = ready(json!({
            "rate_limits_available": true,
            "subscription_type": "max",
            "rate_limits": {
                "five_hour": {"utilization": 49, "resets_at": "2026-10-17T01:09:59.645762+00:00",
                    "used_dollars": null, "limit_dollars": null, "remaining_dollars": null, "locked_reason": null},
                "seven_day": null, "seven_day_oauth_apps": null, "seven_day_opus": null, "seven_day_sonnet": null,
                "seven_day_cowork": null,
                "extra_usage": {"is_enabled": false, "utilization": null},
                "limits": [{"kind": "session", "group": "session", "percent": 49, "is_active": true}],
                "model_scoped": [{"display_name": "Fable", "utilization": 0, "resets_at": "2026-10-23T06:00:00+00:00"}],
            },
        }));
        assert_eq!(
            got,
            json!([
                {"id": "five_hour", "label": "Session", "usedPercent": 49.0, "resetsAt": ms("2026-10-17T01:09:59.645762+00:00"), "windowMinutes": 300},
                {"id": "model:fable", "label": "Fable weekly", "usedPercent": 0.0, "resetsAt": ms("2026-10-23T06:00:00+00:00"), "windowMinutes": 10080},
            ])
        );
    }

    fn session(used: f64, resets_at: i64) -> Value {
        json!({"id": "five_hour", "label": "Session", "usedPercent": used, "resetsAt": resets_at * 1000, "windowMinutes": 300})
    }

    #[test]
    fn maps_captured_live_events_to_the_five_hour_row() {
        let allowed = json!({
            "status": "allowed", "resetsAt": 1_792_119_600, "rateLimitType": "five_hour", "overageStatus": "rejected",
            "isUsingOverage": false, "unifiedWindows": {"five_hour": {"utilization": 0.76, "resetsAt": 1_792_119_600}},
        });
        assert_eq!(rows(&map_claude_rate_limit_event(&allowed)), json!([session(76.0, 1_792_119_600)]));
        let warning = json!({
            "status": "allowed_warning", "resetsAt": 1_791_773_400, "rateLimitType": "five_hour", "utilization": 0.93,
            "surpassedThreshold": 0.9, "unifiedWindows": {"five_hour": {"utilization": 0.93, "resetsAt": 1_791_773_400}},
        });
        assert_eq!(rows(&map_claude_rate_limit_event(&warning)), json!([session(93.0, 1_791_773_400)]));
    }

    #[test]
    fn maps_every_known_window_and_leaves_unknown_ones_to_the_full_read() {
        let got = map_claude_rate_limit_event(&json!({
            "status": "allowed",
            "unifiedWindows": {
                "five_hour": {"utilization": 0.2, "resetsAt": 1_800_000_000},
                "seven_day": {"utilization": 0.455, "resetsAt": 1_800_400_000},
                "seven_day_overage_included": {"utilization": 0.5, "resetsAt": 1_800_400_000},
                "overage": {"utilization": 0.1},
                "constructor": {"utilization": 0.3},
            },
        }));
        assert_eq!(
            rows(&got),
            json!([
                session(20.0, 1_800_000_000),
                {"id": "seven_day", "label": "Weekly", "usedPercent": 45.5, "resetsAt": 1_800_400_000_000_i64, "windowMinutes": 10080},
            ])
        );
    }

    #[test]
    fn reads_the_top_level_window_when_an_event_lists_no_windows() {
        let got = map_claude_rate_limit_event(&json!({
            "status": "allowed_warning", "rateLimitType": "seven_day_opus", "utilization": 0.91, "resetsAt": 1_800_000_000,
        }));
        assert_eq!(
            rows(&got),
            json!([{"id": "seven_day_opus", "label": "Opus weekly", "usedPercent": 91.0, "resetsAt": 1_800_000_000_000_i64, "windowMinutes": 10080}])
        );
        assert!(map_claude_rate_limit_event(&json!({"status": "allowed", "rateLimitType": "five_hour", "resetsAt": 1})).is_empty());
    }

    #[test]
    fn shows_a_refused_window_as_used_up() {
        let got = map_claude_rate_limit_event(&json!({"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1_800_000_000}));
        assert_eq!(rows(&got), json!([session(100.0, 1_800_000_000)]));
    }

    #[test]
    fn skips_values_in_another_unit_and_malformed_events() {
        let wrong_unit = json!({"status": "allowed", "unifiedWindows": {"five_hour": {"utilization": 76, "resetsAt": 1_800_000_000}}});
        assert!(map_claude_rate_limit_event(&wrong_unit).is_empty());
        assert!(map_claude_rate_limit_event(&Value::Null).is_empty());
        assert!(map_claude_rate_limit_event(&json!({"status": "allowed", "unifiedWindows": "changed"})).is_empty());
    }

    #[test]
    fn clamps_invalid_percentages_and_deduplicates_model_windows() {
        let got = ready(json!({
            "rate_limits_available": true,
            "rate_limits": {
                "seven_day_sonnet": {"utilization": 130, "resets_at": null},
                "model_scoped": [
                    {"display_name": "Sonnet", "utilization": 20, "resets_at": null},
                    {"display_name": " ", "utilization": 30, "resets_at": null},
                ],
            },
        }));
        assert_eq!(got, json!([{"id": "seven_day_sonnet", "label": "Sonnet weekly", "usedPercent": 100.0, "windowMinutes": 10080}]));
    }

    #[test]
    fn keeps_non_subscription_sessions_unavailable() {
        assert_eq!(
            map_claude_usage(&json!({"rate_limits_available": false, "rate_limits": null})),
            Ok(ClaudeLimitSource::Unavailable)
        );
    }

    #[test]
    fn reports_available_limits_that_came_back_empty_as_a_failed_read() {
        let error = map_claude_usage(&json!({"rate_limits_available": true, "rate_limits": null})).unwrap_err();
        assert_eq!(error.to_string(), "Claude did not report plan limits this time.");
    }

    #[test]
    fn rejects_malformed_experimental_responses() {
        for value in [
            json!({"rate_limits_available": true, "rate_limits": "changed"}),
            json!({"rate_limits_available": true, "rate_limits": {"five_hour": {"utilization": 20, "resets_at": "not-a-date"}}}),
        ] {
            assert_eq!(map_claude_usage(&value).unwrap_err().to_string(), "Claude usage response was invalid.");
        }
    }

    struct Fake {
        usage: Mutex<Option<Result<Value, QueryError>>>,
        hang: bool,
        calls: Mutex<Vec<Value>>,
        shutdowns: Mutex<usize>,
    }

    #[async_trait]
    impl QueryRuntime for Fake {
        async fn request(&self, request: Value) -> Result<Value, QueryError> {
            self.calls.lock().unwrap().push(request);
            if self.hang {
                std::future::pending::<()>().await;
            }
            self.usage.lock().unwrap().take().unwrap()
        }
        async fn initialization_result(&self) -> Result<Value, QueryError> {
            Ok(json!({}))
        }
        fn latest_commands(&self) -> Option<Vec<Value>> {
            None
        }
        fn send_user(&self, _: Value) {}
        fn close(&self) {}
        async fn shutdown(&self) {
            *self.shutdowns.lock().unwrap() += 1;
        }
    }

    fn factory(fake: Arc<Fake>, seen: Arc<Mutex<Vec<QueryOptions>>>) -> QueryFactory {
        Arc::new(move |options| {
            seen.lock().unwrap().push(options);
            Ok((fake.clone() as Arc<dyn QueryRuntime>, None))
        })
    }

    fn fake(usage: Result<Value, QueryError>, hang: bool) -> Arc<Fake> {
        Arc::new(Fake { usage: Mutex::new(Some(usage)), hang, calls: Mutex::default(), shutdowns: Mutex::new(0) })
    }

    #[tokio::test]
    async fn reads_usage_through_a_short_lived_query_and_closes_it() {
        let fake = fake(Ok(json!({"rate_limits_available": true, "rate_limits": {"five_hour": {"utilization": 25, "resets_at": null}}})), false);
        let seen = Arc::default();
        let source = claude_limit_source(&factory(fake.clone(), Arc::clone(&seen)), &ClaudeLimitSourceOptions::default()).await.unwrap();
        let ClaudeLimitSource::Ready(limits) = source else { panic!() };
        assert_eq!(rows(&limits), json!([{"id": "five_hour", "label": "Session", "usedPercent": 25.0, "windowMinutes": 300}]));
        // Plan limits never need the behaviors section, whose transcript scan is slow.
        assert_eq!(*fake.calls.lock().unwrap(), [json!({"subtype": "get_usage", "skip_behaviors": true})]);
        assert_eq!(*fake.shutdowns.lock().unwrap(), 1);
        let options = &seen.lock().unwrap()[0];
        assert!(!options.persist_session && options.strict_mcp_config);
        assert_eq!(options.setting_sources, Some(vec![]));
        assert!(options.allowed_tools.is_empty());
        assert_eq!(options.mcp_servers, Some(Map::new()));
    }

    #[tokio::test]
    async fn turns_off_ide_and_connector_startup_work_for_the_read_only() {
        let fake = fake(Ok(json!({"rate_limits_available": false, "rate_limits": null})), false);
        let seen: Arc<Mutex<Vec<QueryOptions>>> = Arc::default();
        let environment = Env::from([
            ("PATH".to_owned(), "fixture-path".to_owned()),
            ("CLAUDE_CONFIG_DIR".to_owned(), "fixture-config".to_owned()),
            ("FORCE_CODE_TERMINAL".to_owned(), "1".to_owned()),
            ("CLAUDE_CODE_AUTO_CONNECT_IDE".to_owned(), "1".to_owned()),
        ]);
        let options = ClaudeLimitSourceOptions { environment: Some(environment.clone()), ..Default::default() };
        claude_limit_source(&factory(fake, Arc::clone(&seen)), &options).await.unwrap();
        let env = seen.lock().unwrap()[0].env.clone().unwrap();
        assert_eq!(
            env,
            Env::from([
                ("PATH".to_owned(), "fixture-path".to_owned()),
                ("CLAUDE_CONFIG_DIR".to_owned(), "fixture-config".to_owned()),
                ("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "false".to_owned()),
                ("CLAUDE_CODE_AUTO_CONNECT_IDE".to_owned(), "0".to_owned()),
                ("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".to_owned(), "1".to_owned()),
            ])
        );
        assert_eq!(environment.len(), 4);
    }

    #[tokio::test]
    async fn closes_a_failed_query_and_reports_a_stable_error() {
        let fake = fake(Err(QueryError::Control("private detail".into())), false);
        let error = claude_limit_source(&factory(fake.clone(), Arc::default()), &ClaudeLimitSourceOptions::default()).await.unwrap_err();
        assert_eq!(error, LimitError::Failed);
        assert_eq!(error.to_string(), "Claude usage request failed.");
        assert_eq!(*fake.shutdowns.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cuts_off_a_stuck_usage_request_with_a_stable_timeout_message() {
        let fake = fake(Ok(Value::Null), true);
        let error = claude_limit_source(&factory(fake.clone(), Arc::default()), &ClaudeLimitSourceOptions::default()).await.unwrap_err();
        assert_eq!(error, LimitError::TimedOut);
        assert_eq!(error.to_string(), "Claude usage request timed out.");
        assert_eq!(*fake.shutdowns.lock().unwrap(), 1);
    }
}
