//! What models an endpoint offers, asked of the endpoint itself, so a
//! config names a provider once and gets every model it serves.

use anyhow::{Context, bail};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use crate::{ModelSettings, api_key, http};

/// One model an endpoint lists.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub id: String,
    pub name: String,
}

/// How long a listing may take before the provider counts as unreachable.
const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Lists the models behind `s`.  `kind` picks the API: `anthropic` and
/// `anthropic-bearer` ask the Messages API's `/v1/models`, `openai` and
/// `responses` ask `/models`, and `vertex` reads Google's publisher catalog
/// on Vertex AI, keeping the Gemini chat models.
pub async fn list(kind: &str, s: &ModelSettings) -> anyhow::Result<Vec<Listed>> {
    let base = s.base_url.trim_end_matches('/');
    let mut headers = http::headers(&s.headers)?;
    let key = api_key(s)?;
    let (url, models): (String, fn(&Value) -> Vec<Listed>) = match kind {
        "anthropic" | "anthropic-bearer" => {
            headers.insert(
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static("2023-06-01"),
            );
            if let Some(k) = &key {
                if kind == "anthropic" {
                    headers.insert(HeaderName::from_static("x-api-key"), http::secret(k)?);
                } else {
                    headers.insert(AUTHORIZATION, http::secret(&format!("Bearer {k}"))?);
                }
            }
            let root = base.strip_suffix("/v1").unwrap_or(base);
            (format!("{root}/v1/models?limit=1000"), anthropic)
        }
        "openai" | "responses" => {
            bearer(&mut headers, key.as_deref())?;
            (format!("{base}/models"), openai)
        }
        "vertex" => {
            bearer(&mut headers, key.as_deref())?;
            (
                format!("{base}/v1beta1/publishers/google/models?pageSize=300"),
                vertex,
            )
        }
        other => bail!("can't list the models of a {other:?} endpoint"),
    };
    let client = http::client(s.proxy.as_deref())?;
    let mut out = Vec::new();
    let mut page: Option<String> = None;
    // Vertex lists a few hundred models a page; the others answer in one.
    for _ in 0..10 {
        let at = match &page {
            Some(token) => format!("{url}&pageToken={token}"),
            None => url.clone(),
        };
        let resp = client
            .get(&at)
            .headers(headers.clone())
            .timeout(LIMIT)
            .send()
            .await
            .with_context(|| format!("can't reach {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let short: String = text.chars().take(300).collect();
            bail!("{url} answered {status}: {short}");
        }
        let v: Value =
            serde_json::from_str(&text).with_context(|| format!("{url} sent no JSON"))?;
        out.extend(models(&v));
        page = v["nextPageToken"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(String::from);
        if page.is_none() {
            break;
        }
    }
    if kind == "vertex" {
        out.sort_by_key(|a| std::cmp::Reverse(version(&a.id)));
        out.dedup_by(|a, b| a.id == b.id);
    }
    Ok(out)
}

fn bearer(headers: &mut HeaderMap, key: Option<&str>) -> anyhow::Result<()> {
    if let Some(k) = key {
        headers.insert(AUTHORIZATION, http::secret(&format!("Bearer {k}"))?);
    }
    Ok(())
}

fn anthropic(v: &Value) -> Vec<Listed> {
    data(v)
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let name = m["display_name"].as_str().unwrap_or(id);
            Some(Listed {
                id: id.into(),
                name: name.into(),
            })
        })
        .collect()
}

/// Gemini's OpenAI-compatible endpoint names its models `models/<id>`.
fn openai(v: &Value) -> Vec<Listed> {
    data(v)
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let id = id.strip_prefix("models/").unwrap_or(id);
            Some(Listed {
                id: id.into(),
                name: id.into(),
            })
        })
        .collect()
}

fn data(v: &Value) -> impl Iterator<Item = &Value> {
    v["data"].as_array().into_iter().flatten()
}

/// The catalog lists every model Google publishes on Vertex, most of which
/// aren't chat models (embeddings, images, speech) or are pinned snapshots
/// of one that is.  Released and preview chat models stay, newest first.
fn vertex(v: &Value) -> Vec<Listed> {
    let mut out: Vec<Listed> = v["publisherModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| matches!(m["launchStage"].as_str(), Some("GA" | "PUBLIC_PREVIEW")))
        .filter_map(|m| {
            let id = m["name"].as_str()?.rsplit('/').next()?;
            gemini_chat(id).then(|| Listed {
                id: id.into(),
                name: gemini_name(id),
            })
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(version(&a.id)));
    out
}

/// `gemini-<version>-<variant>`, where no part of the variant says it's for
/// something other than chat, and no snapshot date or number ends it.
pub fn gemini_chat(id: &str) -> bool {
    const NOT_CHAT: &[&str] = &[
        "tts",
        "image",
        "embedding",
        "live",
        "transcribe",
        "translate",
        "audio",
        "omni",
        "nano",
        "exp",
        "experimental",
    ];
    let mut parts = id.split('-');
    if parts.next() != Some("gemini") {
        return false;
    }
    let numbered = parts
        .next()
        .is_some_and(|v| !v.is_empty() && v.split('.').all(|n| n.parse::<u32>().is_ok()));
    let variant: Vec<&str> = parts.collect();
    let snapshot = |p: &&str| p.len() >= 2 && p.chars().all(|c| c.is_ascii_digit());
    numbered
        && !variant.is_empty()
        && !variant.iter().any(|p| NOT_CHAT.contains(p))
        && !variant.last().is_some_and(snapshot)
}

pub fn gemini_name(id: &str) -> String {
    id.split('-')
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(f) if p == "gemini" => format!("{}emini", f.to_ascii_uppercase()),
                Some(f) => format!("{}{}", f.to_ascii_uppercase(), c.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The numbers in a model id, in order, for newest-first sorting.
pub fn version(id: &str) -> Vec<u64> {
    id.split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vertex_keeps_released_gemini_chat_models_newest_first() {
        let m = |id: &str, stage: &str| json!({"name": format!("publishers/google/models/{id}"), "launchStage": stage});
        let v = json!({"publisherModels": [
            m("gemini-2.5-flash", "GA"),
            m("gemini-1.5-pro-002", "GA"),
            m("gemini-embedding-2", "GA"),
            m("gemini-live-2.5-flash-native-audio", "GA"),
            m("gemini-2.5-flash-image", "GA"),
            m("gemini-3.5-flash", "PUBLIC_PREVIEW"),
            m("gemini-4-argon", "PUBLIC_PREVIEW"),
            m("gemini-9-secret", "PRIVATE_PREVIEW"),
            m("imagen-4", "GA"),
        ]});
        let ids: Vec<String> = vertex(&v).into_iter().map(|l| l.id).collect();
        assert_eq!(
            ids,
            ["gemini-4-argon", "gemini-3.5-flash", "gemini-2.5-flash"]
        );
        assert_eq!(gemini_name("gemini-3.5-flash"), "Gemini 3.5 Flash");
    }

    #[test]
    fn listings_read_each_apis_shape() {
        let a = json!({"data": [{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5"}]});
        assert_eq!(anthropic(&a)[0].name, "Claude Opus 5.5");
        let o = json!({"data": [{"id": "models/gemini-2.5-pro"}, {"id": "gpt-6"}]});
        let ids: Vec<String> = openai(&o).into_iter().map(|l| l.id).collect();
        assert_eq!(ids, ["gemini-2.5-pro", "gpt-6"]);
    }
}
