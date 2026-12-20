//! What both clients share: a POST that retries until the stream starts, and a
//! loop that feeds the body through the SSE parser.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;

use crate::sse::{SseEvent, SseParser};

/// A server that refuses connections is usually not running, so it gets a
/// few quick tries.
const RETRIES: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(500);
/// A 429 or 5xx gets six tries over about a minute, since providers limit by
/// the minute and a busy shared limit stays full for longer than a few seconds.
const BUSY_RETRIES: u32 = 6;
const BUSY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_secs(30);

/// `proxy`, when set, carries every request, whatever the env's proxy vars
/// say.
pub(crate) fn client(proxy: Option<&str>) -> anyhow::Result<Client> {
    let mut b = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // A local model can think for minutes over a long prompt before its
        // first byte, so only a truly silent server times out.
        .read_timeout(Duration::from_secs(600));
    if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
        let p = reqwest::Proxy::all(p.trim())
            .with_context(|| format!("model proxy {p:?} is not a valid proxy URL"))?;
        b = b.proxy(p);
    }
    b.build().context("building the HTTP client")
}

pub(crate) fn headers(extra: &BTreeMap<String, String>) -> anyhow::Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in extra {
        let name = HeaderName::try_from(k.as_str())
            .with_context(|| format!("model header name {k:?} is not a valid HTTP header"))?;
        let value = HeaderValue::try_from(v.as_str())
            .with_context(|| format!("model header {k:?} has a value that isn't valid in HTTP"))?;
        map.insert(name, value);
    }
    Ok(map)
}

pub(crate) fn secret(v: &str) -> anyhow::Result<HeaderValue> {
    let mut h =
        HeaderValue::try_from(v).context("the API key has characters that can't go in a header")?;
    h.set_sensitive(true);
    Ok(h)
}

/// Posts `body` and returns the response once it's a 2xx.  Connect errors,
/// 429 and 5xx are retried with backoff.  Nothing has streamed yet at that
/// point, so a retry can't duplicate output.
pub(crate) async fn post(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    body: &Value,
    server: &str,
) -> anyhow::Result<Response> {
    let body = serde_json::to_vec(body).context("encoding the model request")?;
    let (mut attempt, mut busy) = (0, 0);
    loop {
        let wait = BACKOFF * 2u32.pow(attempt);
        let sent = client
            .post(url)
            .headers(headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await;
        let resp = match sent {
            Ok(r) => r,
            Err(e) if (e.is_connect() || e.is_timeout()) && attempt < RETRIES => {
                attempt += 1;
                tokio::time::sleep(wait).await;
                continue;
            }
            Err(e) if e.is_connect() || e.is_timeout() => {
                bail!(
                    "could not reach {url} after {} tries ({e}): {}",
                    RETRIES + 1,
                    unreachable_hint(server)
                )
            }
            Err(e) => bail!("request to {url} failed: {e}"),
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let later = retry_after(&resp);
        let body = resp.text().await.unwrap_or_default();
        if retryable(status) && busy < BUSY_RETRIES && !never(&body) {
            let wait = BUSY_BACKOFF * 2u32.pow(busy);
            busy += 1;
            tokio::time::sleep(later.unwrap_or(wait).min(MAX_WAIT)).await;
            continue;
        }
        return Err(Status {
            code: status.as_u16(),
            message: explain(status, url, server, &body),
            body,
        }
        .into());
    }
}

/// Whether a 429 says the quota is none at all, as Gemini's free tier does
/// for the models it leaves out, so no wait will help.
fn never(body: &str) -> bool {
    body.contains("limit: 0,")
}

/// A non-2xx answer, kept typed so a client can recover from one it
/// understands (a stale thinking signature) and report the rest as they are.
#[derive(Debug)]
pub(crate) struct Status {
    pub code: u16,
    pub body: String,
    pub message: String,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Status {}

/// A local server that doesn't answer is down.  A remote one may only be
/// reachable through a forward proxy, which the shell may not export.
fn unreachable_hint(server: &str) -> String {
    let host = server
        .split("://")
        .nth(1)
        .unwrap_or(server)
        .split(['/', ':'])
        .next()
        .unwrap_or("");
    if matches!(host, "127.0.0.1" | "localhost" | "[" | "") {
        format!("is the server running at {server}?")
    } else {
        format!(
            "is {server} up, and does it need a proxy?  Set proxy in the model config, or HTTPS_PROXY"
        )
    }
}

fn retryable(s: StatusCode) -> bool {
    s == StatusCode::TOO_MANY_REQUESTS || s.is_server_error()
}

fn retry_after(resp: &Response) -> Option<Duration> {
    let secs: u64 = resp
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

fn explain(status: StatusCode, url: &str, server: &str, body: &str) -> String {
    let detail: String = body.chars().take(600).collect();
    let hint = match status.as_u16() {
        401 | 403 => {
            "check the API key (api_key_env or api_key_cmd) and auth headers in the model config"
        }
        // The Messages API says 404 for a model it doesn't serve, and the URL
        // is fine then, so the base_url hint would send people the wrong way.
        404 if body.contains("not_found_error") && body.contains("model") => {
            "the server doesn't serve this model: check the model name"
        }
        404 => "check base_url: it should be the API root, such as http://127.0.0.1:8080/v1",
        // Newer Claude models refuse any temperature, and a profile inherits
        // one from the base [model] table unless the base leaves it out.
        400 if body.contains("temperature") => {
            "this model refuses a temperature: drop temperature from the model config"
        }
        400 | 422 => {
            "the server rejected the request: check the model name and that it supports tools"
        }
        429 => "rate limited, and still limited after retries: wait or lower concurrency",
        _ if status.is_server_error() => "the server kept failing after retries: check its logs",
        _ => "",
    };
    let mut msg = format!("{url} returned {status}");
    if !detail.trim().is_empty() {
        msg.push_str(&format!(": {}", detail.trim()));
    }
    if !hint.is_empty() {
        msg.push_str(&format!(" ({hint}; server {server})"));
    }
    msg
}

/// Feeds the body through the SSE parser until `on_event` returns true or the
/// stream ends.
pub(crate) async fn read_sse(
    mut resp: Response,
    url: &str,
    mut on_event: impl FnMut(SseEvent) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let mut parser = SseParser::default();
    loop {
        let chunk = resp.chunk().await.map_err(|e| {
            anyhow::Error::new(thumbs_core::StreamBroke(format!(
                "the stream from {url} broke mid-response: {e}"
            )))
        })?;
        let events = match &chunk {
            Some(c) => parser.push(c),
            None => parser.finish(),
        };
        for ev in events {
            if on_event(ev)? {
                return Ok(());
            }
        }
        if chunk.is_none() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_what_to_do() {
        let m = explain(
            StatusCode::UNAUTHORIZED,
            "http://x/v1/chat/completions",
            "http://x/v1",
            "bad key",
        );
        assert!(
            m.contains("401") && m.contains("bad key") && m.contains("api_key_env"),
            "{m}"
        );
        assert!(explain(StatusCode::NOT_FOUND, "u", "s", "").contains("base_url"));
        let m = explain(
            StatusCode::NOT_FOUND,
            "u",
            "s",
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-nope"}}"#,
        );
        assert!(m.contains("model name") && !m.contains("base_url"), "{m}");
        let m = explain(
            StatusCode::BAD_REQUEST,
            "u",
            "s",
            r#"{"error":{"message":"`temperature` is deprecated for this model."}}"#,
        );
        assert!(m.contains("drop temperature"), "{m}");
    }

    #[test]
    fn unreachable_remote_servers_mention_the_proxy() {
        assert!(unreachable_hint("http://127.0.0.1:8080/v1").contains("running at"));
        assert!(unreachable_hint("http://localhost:8080/v1").contains("running at"));
        assert!(unreachable_hint("https://gw.example").contains("proxy"));
    }

    #[test]
    fn proxy_must_be_a_url() {
        assert!(client(Some("http://127.0.0.1:3128")).is_ok());
        assert!(client(Some("")).is_ok());
        assert!(client(None).is_ok());
        let e = client(Some("not a url at all")).unwrap_err();
        assert!(format!("{e:#}").contains("proxy"), "{e:#}");
    }

    #[test]
    fn rejects_bad_headers() {
        let mut h = BTreeMap::new();
        h.insert("bad header".to_string(), "v".to_string());
        assert!(headers(&h).is_err());
        h.clear();
        h.insert("x-gateway".to_string(), "team".to_string());
        assert_eq!(headers(&h).unwrap()["x-gateway"], "team");
    }
}
