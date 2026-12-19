//! Project MCP server config as the CLI wants it, and the redactor that keeps resolved
//! credentials out of stderr and error text (port of `mcp.ts`).
use std::collections::{HashMap, HashSet};

use egoista_contracts as c;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct McpConfigError(pub String);

fn fail<T>(message: impl Into<String>) -> Result<T, McpConfigError> {
    Err(McpConfigError(message.into()))
}

/// Resolved servers keyed by id, and the credential values that went into them.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub servers: Map<String, Value>,
    pub secrets: Vec<String>,
}

/// Real config travels only on the control stream, after empty ids reserve precedence.
pub fn prepare_claude_mcp_servers(
    servers: &[c::McpServerConfig],
    credentials: &HashMap<String, String>,
) -> Result<Prepared, String> {
    let values: Vec<Value> = servers.iter().map(|s| serde_json::to_value(s).unwrap_or(Value::Null)).collect();
    prepare_claude_mcp_server_values(&values, credentials).map_err(|e| e.0)
}

/// [`prepare_claude_mcp_servers`] over the contract's JSON shape.
pub fn prepare_claude_mcp_server_values(
    servers: &[Value],
    credentials: &HashMap<String, String>,
) -> Result<Prepared, McpConfigError> {
    let mut secrets: Vec<String> = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let mut prepared = Map::new();

    let mut resolve = |value: &Value| -> Result<String, McpConfigError> {
        let resolved = if value.get("source").and_then(Value::as_str) == Some("literal") {
            value.get("value").and_then(Value::as_str).unwrap_or("").to_owned()
        } else {
            let reference = value.get("credentialRef").and_then(Value::as_str).unwrap_or("");
            match credentials.get(reference).filter(|c| !c.is_empty()) {
                Some(credential) => {
                    if !secrets.contains(credential) {
                        secrets.push(credential.clone());
                    }
                    credential.clone()
                }
                None => return fail(format!("MCP credential \"{reference}\" is unavailable")),
            }
        };
        if resolved.contains('\0') {
            return fail("MCP environment and header values cannot contain null bytes");
        }
        Ok(resolved)
    };

    for server in servers {
        crate::capabilities::validate_claude_mcp_server(server).map_err(McpConfigError)?;
        let id = server["id"].as_str().unwrap_or("").to_owned();
        if !ids.insert(id.clone()) {
            return fail(format!("Duplicate MCP server id \"{id}\""));
        }
        let transport = &server["transport"];
        let config = if transport["type"] == "stdio" {
            let mut env = Map::new();
            if let Some(map) = transport.get("environment").and_then(Value::as_object) {
                for (key, value) in map {
                    env.insert(key.clone(), Value::String(resolve(value)?));
                }
            }
            json!({
                "type": "stdio",
                "command": transport["command"],
                "args": transport.get("args").cloned().unwrap_or_else(|| json!([])),
                "env": env,
            })
        } else {
            let mut headers = Map::new();
            if let Some(map) = transport.get("headers").and_then(Value::as_object) {
                for (key, value) in map {
                    headers.insert(key.clone(), Value::String(resolve(value)?));
                }
            }
            json!({ "type": "http", "url": transport["url"], "headers": headers })
        };
        prepared.insert(id, config);
    }

    // A credential copied into a command still becomes the MCP child's argv; a URL can expose it
    // in logs or redirects. These fields never accept credential values.
    let mut metadata: Vec<String> = Vec::new();
    for (id, config) in &prepared {
        metadata.push(id.clone());
        match config["type"].as_str() {
            Some("http") => {
                let raw = config["url"].as_str().unwrap_or("");
                let Ok(url) = url::Url::parse(raw) else {
                    return fail(format!("Invalid MCP server URL \"{raw}\""));
                };
                metadata.push(raw.to_owned());
                metadata.push(url.username().to_owned());
                metadata.push(url.password().unwrap_or("").to_owned());
                metadata.push(url.path().to_owned());
                metadata.push(url.fragment().map(|f| format!("#{f}")).unwrap_or_default());
                metadata.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
            }
            Some("stdio") => {
                metadata.push(config["command"].as_str().unwrap_or("").to_owned());
                metadata.extend(config["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)));
            }
            _ => {}
        }
    }
    let decoded: Vec<String> =
        metadata.iter().filter_map(|value| percent_decode_str(value).decode_utf8().ok().map(|d| d.into_owned())).collect();
    metadata.extend(decoded);
    if secret_variants(&secrets).iter().any(|secret| metadata.iter().any(|value| value.contains(secret.as_str()))) {
        return fail(
            "MCP credentials cannot appear in commands, arguments, or URLs. Use credential-backed environment or header fields.",
        );
    }
    Ok(Prepared { servers: prepared, secrets })
}

/// `encodeURIComponent` leaves these unreserved besides alphanumerics.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');

fn secret_variants(secrets: &[String]) -> Vec<String> {
    let mut variants: Vec<String> = Vec::new();
    for secret in secrets {
        let json = serde_json::to_string(secret).unwrap_or_default();
        let json = json.get(1..json.len().saturating_sub(1)).unwrap_or("").to_owned();
        for variant in [secret.clone(), json, utf8_percent_encode(secret, URI_COMPONENT).to_string()] {
            if !variant.is_empty() && !variants.contains(&variant) {
                variants.push(variant);
            }
        }
    }
    variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
    variants
}

/// Each process keeps its own redactor until stderr closes, including across restarts.
#[derive(Debug, Clone, Default)]
pub struct ClaudeMcpRedactor {
    secrets: Vec<String>,
    holdback: usize,
    pending: String,
}

impl ClaudeMcpRedactor {
    pub fn new(secrets: &[String]) -> Self {
        let secrets = secret_variants(secrets);
        let holdback = secrets.iter().map(|s| s.len().saturating_sub(1)).max().unwrap_or(0);
        Self { secrets, holdback, pending: String::new() }
    }

    pub fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "[REDACTED]");
            }
        }
        text
    }

    /// Feeds a chunk; returns the text that can no longer be the start of a secret.
    pub fn push(&mut self, chunk: &str) -> String {
        let mut input = std::mem::take(&mut self.pending);
        input.push_str(chunk);
        let mut safe = self.redact(&input);
        let mut end = safe.len().saturating_sub(self.holdback);
        while !safe.is_char_boundary(end) {
            end -= 1;
        }
        self.pending = safe.split_off(end);
        safe
    }

    pub fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        self.redact(&pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canary() -> String {
        format!("canary-{}", uuid::Uuid::new_v4())
    }

    fn creds(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    fn http(id: &str, url: &str, headers: Value) -> Value {
        json!({"id": id, "enabled": true, "transport": {"type": "http", "url": url, "headers": headers}})
    }

    #[test]
    fn resolves_credential_and_literal_values_only_into_their_transport() {
        let secret = canary();
        let servers = [
            json!({"id": "local", "enabled": true, "transport": {"type": "stdio", "command": "node", "args": ["server.mjs"],
                "environment": {"TOKEN": {"source": "credential", "credentialRef": "mcp/token"}, "MODE": {"source": "literal", "value": "test"}}}}),
            http("remote", "https://example.test/mcp", json!({"Authorization": {"source": "credential", "credentialRef": "mcp/token"}})),
        ];
        let prepared = prepare_claude_mcp_server_values(&servers, &creds(&[("mcp/token", &secret)])).unwrap();
        assert_eq!(
            Value::Object(prepared.servers),
            json!({
                "local": {"type": "stdio", "command": "node", "args": ["server.mjs"], "env": {"TOKEN": secret, "MODE": "test"}},
                "remote": {"type": "http", "url": "https://example.test/mcp", "headers": {"Authorization": secret}},
            })
        );
        assert_eq!(prepared.secrets, [secret]);
    }

    #[test]
    fn rejects_missing_or_empty_credentials() {
        let servers = [http("remote", "https://example.test/mcp", json!({"Authorization": {"source": "credential", "credentialRef": "constructor"}}))];
        for credentials in [creds(&[]), creds(&[("constructor", "")])] {
            let error = prepare_claude_mcp_server_values(&servers, &credentials).unwrap_err();
            assert!(error.0.contains("is unavailable"));
        }
        let own = prepare_claude_mcp_server_values(&servers, &creds(&[("constructor", "own-value")])).unwrap();
        assert_eq!(own.servers["remote"]["headers"]["Authorization"], "own-value");
    }

    #[test]
    fn rejects_configs_the_cli_cannot_represent() {
        let proto = [http("__proto__", "https://example.test", json!({}))];
        assert!(prepare_claude_mcp_server_values(&proto, &creds(&[])).unwrap_err().0.contains("Choose another id"));
        let twice = [http("duplicate", "https://example.test", json!({})), http("duplicate", "https://example.test", json!({}))];
        assert!(prepare_claude_mcp_server_values(&twice, &creds(&[])).unwrap_err().0.contains("Duplicate MCP server id"));
        let cwd = [json!({"id": "local", "enabled": true, "transport": {"type": "stdio", "command": "node", "cwd": "C:\\repo"}})];
        assert!(prepare_claude_mcp_server_values(&cwd, &creds(&[])).unwrap_err().0.contains("Remove it to use the project directory"));
        let hidden = [json!({"id": "x", "enabled": false})];
        assert!(prepare_claude_mcp_server_values(&hidden, &creds(&[])).unwrap_err().0.contains("cannot hide"));
    }

    #[test]
    fn redacts_split_stderr_and_escaped_error_details_without_losing_the_tail() {
        let secret = format!("{}-\"quoted\"", canary());
        let mut redactor = ClaudeMcpRedactor::new(std::slice::from_ref(&secret));
        let escaped = serde_json::to_string(&secret).unwrap();
        let escaped = &escaped[1..escaped.len() - 1];
        let encoded = utf8_percent_encode(&secret, URI_COMPONENT);
        let input = format!("start {secret} middle {escaped} end {encoded} tail");
        let mut output = String::new();
        for ch in input.chars() {
            output.push_str(&redactor.push(&ch.to_string()));
        }
        output.push_str(&redactor.finish());
        assert_eq!(output, "start [REDACTED] middle [REDACTED] end [REDACTED] tail");
        assert_eq!(redactor.finish(), "");
    }

    #[test]
    fn rejects_a_known_credential_copied_into_argv() {
        let secret = canary();
        let servers = [json!({"id": "local", "enabled": true, "transport": {"type": "stdio", "command": "node", "args": ["server.mjs", secret],
            "environment": {"TOKEN": {"source": "credential", "credentialRef": "token"}}}})];
        let error = prepare_claude_mcp_server_values(&servers, &creds(&[("token", &secret)])).unwrap_err();
        assert!(error.0.contains("MCP credentials cannot appear in commands, arguments, or URLs"));
    }

    #[test]
    fn rejects_a_known_credential_in_an_encoded_url() {
        let secret = format!("{}/value+with spaces", canary());
        let uri = utf8_percent_encode(&secret, URI_COMPONENT).to_string();
        let form = url::form_urlencoded::Serializer::new(String::new()).append_pair("token", &secret).finish();
        for query in [format!("token={uri}"), form, format!("token={}", uri.to_lowercase())] {
            let servers = [http(
                "remote",
                &format!("https://example.test/mcp?{query}"),
                json!({"Authorization": {"source": "credential", "credentialRef": "token"}}),
            )];
            let error = prepare_claude_mcp_server_values(&servers, &creds(&[("token", &secret)])).unwrap_err();
            assert!(error.0.contains("MCP credentials cannot appear"), "{query}");
        }
    }
}
