//! Model clients: OpenAI-compatible chat completions (the local reference
//! model, rule 18) and the Anthropic Messages API (for gateways).  Both stream,
//! both implement `thumbs_core::Model`, and both report cached prompt tokens so
//! every model call can say what the cache saved (rule 11).

mod anthropic;
mod http;
mod openai;
pub mod sse;

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use thumbs_core::Model;

pub use anthropic::AnthropicModel;
pub use openai::OpenAiModel;

/// How to reach a model.  Mirrors `thumbs_core::config::ModelConfig` field for
/// field, so the binary converts one to the other.
///
/// `kind` is `openai` or `anthropic`.  An `anthropic` model sends its key as
/// `x-api-key`, and `anthropic-bearer` sends it as `Authorization: Bearer`,
/// which is what most gateways in front of the Messages API expect.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelSettings {
    #[serde(default = "default_kind")]
    pub kind: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_kind() -> String {
    "openai".into()
}

impl Default for ModelSettings {
    /// The local reference endpoint: llama-server's default port.
    fn default() -> Self {
        ModelSettings {
            kind: default_kind(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "default".into(),
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            headers: BTreeMap::new(),
        }
    }
}

/// Builds the model a config describes.
pub fn from_settings(s: &ModelSettings) -> anyhow::Result<Arc<dyn Model>> {
    Ok(match s.kind.as_str() {
        "openai" => Arc::new(OpenAiModel::new(s)?),
        "anthropic" => Arc::new(AnthropicModel::new(s, false)?),
        "anthropic-bearer" => Arc::new(AnthropicModel::new(s, true)?),
        other => bail!("unknown model kind {other:?}: use \"openai\" or \"anthropic\""),
    })
}

/// Reads the key from the env var the config names.  Failing here, at
/// startup, beats a 401 on the first turn.
fn api_key(s: &ModelSettings) -> anyhow::Result<Option<String>> {
    let Some(var) = s.api_key_env.as_deref().filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let key = std::env::var(var)
        .with_context(|| format!("the model config reads its API key from ${var}, which is not set: export it or drop api_key_env"))?;
    Ok(Some(key))
}
