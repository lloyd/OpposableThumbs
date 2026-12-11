//! Model clients: OpenAI-compatible chat completions (the local reference
//! model, rule 18) and the Anthropic Messages API (for gateways).  Both stream,
//! both implement `thumbs_core::Model`, and both report cached prompt tokens so
//! every model call can say what the cache saved (rule 11).

mod anthropic;
pub mod catalog;
mod http;
mod key;
mod openai;
mod responses;
pub mod sse;

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::bail;
use serde::{Deserialize, Serialize};
use thumbs_core::Model;

pub use anthropic::AnthropicModel;
pub use openai::OpenAiModel;
pub use responses::{Responses, Token};

use key::api_key;

/// How to reach a model.  Mirrors `thumbs_core::config::ModelConfig` field for
/// field, so the binary converts one to the other.
///
/// `kind` is `openai` (chat completions), `responses` (OpenAI's Responses
/// API) or `anthropic`.  An `anthropic` model sends its key as
/// `x-api-key`, and `anthropic-bearer` sends it as `Authorization: Bearer`,
/// which is what most gateways in front of the Messages API expect.
///
/// The key comes from `api_key_env` (the name of an env var) or `api_key_cmd`
/// (a shell command that prints it, run once at startup), and an exported env
/// var wins over the command.  `proxy` sends every request through an HTTP
/// proxy, for endpoints only reachable that way; without it the usual
/// `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` env vars apply.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelSettings {
    #[serde(default = "default_kind")]
    pub kind: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key_cmd: Option<String>,
    /// The key itself, from a vault.  It wins, and is never written anywhere.
    #[serde(skip)]
    pub api_key: Option<thumbs_proto::Hidden>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// How hard an Anthropic model thinks: `low`, `medium`, `high`, `xhigh`
    /// or `max`, sent as `output_config.effort`.  Unset leaves the model's own
    /// default.  OpenAI-compatible servers don't get it.
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Tools the Anthropic API runs itself, by name: `web_search` and
    /// `web_fetch`.  Their calls and results come back in the model's own
    /// turn and go back to it verbatim.  Others don't get them.
    #[serde(default)]
    pub server_tools: Vec<String>,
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
            api_key_cmd: None,
            api_key: None,
            proxy: None,
            temperature: None,
            max_tokens: None,
            effort: None,
            headers: BTreeMap::new(),
            server_tools: Vec::new(),
        }
    }
}

/// Builds the model a config describes.
pub fn from_settings(s: &ModelSettings) -> anyhow::Result<Arc<dyn Model>> {
    Ok(match s.kind.as_str() {
        "openai" => Arc::new(OpenAiModel::new(s)?),
        "anthropic" => Arc::new(AnthropicModel::new(s, false)?),
        "anthropic-bearer" => Arc::new(AnthropicModel::new(s, true)?),
        "responses" => Arc::new(Responses::from_settings(s)?),
        other => bail!(
            "unknown model kind {other:?}: use \"openai\", \"responses\", \"anthropic\" or \"anthropic-bearer\""
        ),
    })
}
