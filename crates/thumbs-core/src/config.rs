//! Session config.  An experiment is a config file (rule 16), so every knob
//! the loop has lives here, and every field defaults so a config only says
//! what it changes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SessionConfig {
    pub model: ModelConfig,
    pub tools: ToolsConfig,
    /// Replaces the built-in prompt.  `{cwd}` and `{date}` are filled in.
    pub system_prompt: Option<String>,
    pub max_steps: u32,
    /// A tool still running after this long hands the model a job handle and
    /// finishes in the background (rule 12).
    pub job_after_ms: u64,
    /// Bytes of tool output the model sees before the rest is cut.
    pub tool_output_limit: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            model: ModelConfig::default(),
            tools: ToolsConfig::default(),
            system_prompt: None,
            max_steps: 50,
            job_after_ms: 120_000,
            tool_output_limit: 50_000,
        }
    }
}

impl SessionConfig {
    /// Layers `overrides` on top of `self`, object by object, so a client can
    /// send `{"tools":{"start":"search"}}` and keep every other default.
    pub fn merged(&self, overrides: Option<&Value>) -> anyhow::Result<SessionConfig> {
        let mut base = serde_json::to_value(self)?;
        if let Some(o) = overrides {
            merge(&mut base, o);
        }
        serde_json::from_value(base).map_err(|e| anyhow::anyhow!("bad session config: {e}"))
    }
}

fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                merge(b.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (b, o) => *b = o.clone(),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ModelConfig {
    /// `openai` or `anthropic`.  The model factory decides what it supports.
    pub kind: String,
    pub base_url: String,
    pub model: String,
    /// The name of the env var holding the key, never the key itself.
    pub api_key_env: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub headers: BTreeMap<String, String>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        ModelConfig {
            kind: "openai".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "gemma-4-e4b".into(),
            api_key_env: None,
            temperature: None,
            max_tokens: None,
            headers: BTreeMap::new(),
        }
    }
}

/// Where a session sits between every tool loaded and search alone (rule 10).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ToolsConfig {
    pub start: ToolStart,
    pub scope: Scope,
    pub loading: Loading,
    /// `all`, `lexical`, or the name of a searcher added with `Node::add_searcher`.
    pub searcher: String,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        ToolsConfig {
            start: ToolStart::Mode(StartMode::All),
            scope: Scope::Turn,
            loading: Loading::Inline,
            searcher: "lexical".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum ToolStart {
    Mode(StartMode),
    /// These tools, plus `tool_search` and `tool_call`.
    List(Vec<String>),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StartMode {
    /// Every registered tool in the tool list from the first turn.
    All,
    /// Only `tool_search` and `tool_call`.
    Search,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// A found tool can be called until the turn ends.
    Turn,
    Session,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Loading {
    /// Found tools arrive as text and are called through `tool_call`.
    Inline,
    /// Found tools join the request's tool list.  This changes the prompt
    /// prefix, so it busts the model's cache: it exists to measure that cost.
    List,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn partial_overrides_keep_defaults() {
        let c = SessionConfig::default()
            .merged(Some(&json!({"tools": {"start": "search"}, "max_steps": 3})))
            .unwrap();
        assert_eq!(c.tools.start, ToolStart::Mode(StartMode::Search));
        assert_eq!(c.tools.searcher, "lexical");
        assert_eq!(c.max_steps, 3);
        assert_eq!(c.model.model, "gemma-4-e4b");
        let l = SessionConfig::default()
            .merged(Some(&json!({"tools": {"start": ["read"]}})))
            .unwrap();
        assert_eq!(l.tools.start, ToolStart::List(vec!["read".into()]));
        assert!(
            SessionConfig::default()
                .merged(Some(&json!({"tools": {"start": "most"}})))
                .is_err()
        );
    }

    #[test]
    fn empty_json_is_default() {
        let c: SessionConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, SessionConfig::default());
    }
}
