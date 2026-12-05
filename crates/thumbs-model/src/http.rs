//! What both clients share: a POST that retries until the stream starts, and a
//! loop that feeds the body through the SSE parser.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;

use crate::sse::{SseEvent, SseParser};

const RETRIES: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(500);
const MAX_WAIT: Duration = Duration::from_secs(30);

pub(crate) fn client() -> anyhow::Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // A local model can think for minutes over a long prompt before its
        // first byte, so only a truly silent server times out.
        .read_timeout(Duration::from_secs(600))
        .build()
        .context("building the HTTP client")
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
    let mut attempt = 0;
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
                    "could not reach {url} after {} tries ({e}): is the server running at {server}?",
                    RETRIES + 1
                )
            }
            Err(e) => bail!("request to {url} failed: {e}"),
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        if retryable(status) && attempt < RETRIES {
            attempt += 1;
            tokio::time::sleep(retry_after(&resp).unwrap_or(wait).min(MAX_WAIT)).await;
            continue;
        }
        let text = resp.text().await.unwrap_or_default();
        bail!("{}", explain(status, url, server, &text));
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
        401 | 403 => "check the API key (api_key_env) and auth headers in the model config",
        404 => "check base_url: it should be the API root, such as http://127.0.0.1:8080/v1",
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
        let chunk = resp
            .chunk()
            .await
            .map_err(|e| anyhow!("the stream from {url} broke mid-response: {e}"))?;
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
