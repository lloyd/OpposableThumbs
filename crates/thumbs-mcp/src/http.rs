//! MCP's Streamable HTTP transport: every message is a POST to one URL, and
//! the server answers a request with either a JSON body or a short SSE stream
//! that ends with the response.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};

use crate::rpc::{Transport, response, server_request_reply};

const SESSION: &str = "mcp-session-id";
const PROTOCOL: &str = "mcp-protocol-version";

pub(crate) struct HttpClient {
    name: String,
    url: String,
    http: reqwest::Client,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next: AtomicU64,
}

impl HttpClient {
    pub(crate) fn new(name: &str, url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .build()
            .context("building the HTTP client")?;
        Ok(HttpClient {
            name: name.to_string(),
            url: url.to_string(),
            http,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next: AtomicU64::new(1),
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let session = self.session.lock().unwrap().clone();
        if let Some(v) = session.and_then(|s| HeaderValue::from_str(&s).ok()) {
            h.insert(SESSION, v);
        }
        let protocol = self.protocol.lock().unwrap().clone();
        if let Some(v) = protocol.and_then(|p| HeaderValue::from_str(&p).ok()) {
            h.insert(PROTOCOL, v);
        }
        h
    }

    async fn post(&self, body: &Value) -> Result<reqwest::Response> {
        let resp = self
            .http
            .post(&self.url)
            .headers(self.headers())
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "MCP server '{}' at {} is unreachable: {e}. Check that it is running",
                    self.name,
                    self.url
                )
            })?;
        let status = resp.status();
        if status.as_u16() == 404 && self.session.lock().unwrap().is_some() {
            bail!(
                "MCP server '{}' forgot our session (HTTP 404); reconnect it",
                self.name
            );
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!(
                "MCP server '{}' answered HTTP {status}: {}",
                self.name,
                text.chars().take(300).collect::<String>()
            );
        }
        Ok(resp)
    }

    /// Reads an SSE stream until the response to `id` arrives, answering any
    /// requests the server slips in first.
    async fn read_events(
        &self,
        mut resp: reqwest::Response,
        id: u64,
        method: &str,
    ) -> Result<Value> {
        let mut buf = String::new();
        loop {
            let chunk = resp
                .chunk()
                .await
                .map_err(|e| anyhow!("MCP server '{}' stream broke: {e}", self.name))?;
            let Some(chunk) = chunk else {
                bail!(
                    "MCP server '{}' ended its stream without answering {method}",
                    self.name
                );
            };
            buf.push_str(&String::from_utf8_lossy(&chunk).replace('\r', ""));
            while let Some(end) = buf.find("\n\n") {
                let event: String = buf.drain(..end + 2).collect();
                let Some(msg) =
                    sse_data(&event).and_then(|d| serde_json::from_str::<Value>(&d).ok())
                else {
                    continue;
                };
                if let Some(found) = self.handle(msg, id, method).await {
                    return found;
                }
            }
        }
    }

    async fn handle(&self, msg: Value, id: u64, method: &str) -> Option<Result<Value>> {
        if let Some(m) = msg.get("method").and_then(Value::as_str) {
            if let Some(rid) = msg.get("id") {
                let reply = server_request_reply(rid.clone(), m);
                let _ = self.post(&reply).await;
            }
            return None;
        }
        if msg.get("id").and_then(Value::as_u64) != Some(id) {
            return None;
        }
        Some(response(&self.name, method, msg).map_err(|e| anyhow!(e)))
    }
}

/// The data lines of one SSE event, joined as the SSE spec says.
fn sse_data(event: &str) -> Option<String> {
    let lines: Vec<&str> = event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[async_trait]
impl Transport for HttpClient {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    async fn request(&self, id: u64, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.post(&body).await?;
        if let Some(s) = resp.headers().get(SESSION).and_then(|v| v.to_str().ok()) {
            *self.session.lock().unwrap() = Some(s.to_string());
        }
        let kind = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if kind.starts_with("text/event-stream") {
            return self.read_events(resp, id, method).await;
        }
        let text = resp
            .text()
            .await
            .map_err(|e| anyhow!("MCP server '{}' body broke: {e}", self.name))?;
        let msg: Value = serde_json::from_str(&text).with_context(|| {
            format!(
                "MCP server '{}' answered {method} with something that isn't JSON",
                self.name
            )
        })?;
        let msgs = match msg {
            Value::Array(batch) => batch,
            one => vec![one],
        };
        for msg in msgs {
            if let Some(found) = self.handle(msg, id, method).await {
                return found;
            }
        }
        bail!(
            "MCP server '{}' answered {method} without a response for it",
            self.name
        )
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let body = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.post(&body).await.map(drop)
    }

    fn negotiated(&self, protocol: &str) {
        *self.protocol.lock().unwrap() = Some(protocol.to_string());
    }
}

impl Drop for HttpClient {
    fn drop(&mut self) {
        // The spec asks clients to end their session explicitly, so the
        // server can free it now rather than on a timeout.
        let Some(session) = self.session.lock().unwrap().take() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let req = self.http.delete(&self.url).header(SESSION, session);
        rt.spawn(async move {
            let _ = req.send().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_data_joins_lines_and_skips_comments() {
        assert_eq!(
            sse_data("event: message\ndata: {\"a\":\ndata: 1}\n\n").as_deref(),
            Some("{\"a\":\n1}")
        );
        assert_eq!(sse_data(": keepalive\n\n"), None);
        assert_eq!(sse_data("data:x\n\n").as_deref(), Some("x"));
    }
}
