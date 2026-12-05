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
    /// Replaces what the model reads about a tool, by tool name, in the
    /// session's tool list.  The tool runs as before: this is for measuring
    /// what tool text alone is worth (rule 17).
    pub tool_text: BTreeMap<String, ToolText>,
    /// These tools first in the session's tool list, in this order, and the
    /// rest after them by name.  Order is part of the prompt a model reads.
    pub tool_order: Vec<String>,
    pub guards: Guards,
    /// Starts a failed tool's result with `error: `.  Pi sends the text alone.
    pub error_prefix: bool,
    pub builtins: Builtins,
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
            tool_text: BTreeMap::new(),
            tool_order: Vec::new(),
            guards: Guards::default(),
            error_prefix: true,
            builtins: Builtins::default(),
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
    /// Anything else a model client understands, passed through untouched so
    /// a new client setting needs no change here.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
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
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ToolText {
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

/// What the loop does when a small model goes round in circles.  Pi does
/// none of it, so each part can be turned off to measure what it's worth.
/// A count of 0 turns its part off.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Guards {
    /// The second time a call comes back exactly as before, the result says
    /// so, and a repeated success isn't sent again in full.
    pub repeats: bool,
    /// Failures in a row of one tool before its result says to stop and
    /// look again.
    pub streak_note: u32,
    /// Times one call may come back the same before the turn ends "stuck".
    pub stuck_after: u32,
    /// Failures in a row of one tool before the turn ends "stuck".
    pub streak_stuck: u32,
}

impl Default for Guards {
    fn default() -> Self {
        Guards {
            repeats: true,
            streak_note: 3,
            stuck_after: 3,
            streak_stuck: 6,
        }
    }
}

/// How the built-in tools behave.  Read when the node registers its tools,
/// so it's the node's defaults that count, not a session's overrides.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Builtins {
    pub edit: EditMode,
    pub bash_output: BashOutput,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    /// Guesses what a malformed call meant, matches across stray spaces
    /// inside a line, and shows near misses when nothing matches.
    #[default]
    Lenient,
    /// Pi's behaviour: the call must fit the schema, matching is exact or
    /// Pi's fuzzy match, and errors are Pi's.
    Strict,
    /// `edit_lines` replaces a numbered line range, and `read` numbers
    /// lines, so the model never quotes the text it changes.
    Lines,
    /// `edit_anchor` replaces lines named by number and a short hash of
    /// their text, which `read` shows, so a stale view is caught.
    Anchor,
    /// `apply_patch` takes a unified diff and matches its context loosely.
    Patch,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BashOutput {
    /// The first and last lines of long output, the middle cut to a file.
    #[default]
    HeadTail,
    /// Pi's: the last 2000 lines or 50KB, the whole of it in a file.
    Tail,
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
    fn unknown_model_fields_pass_through() {
        let c = SessionConfig::default()
            .merged(Some(
                &json!({"model": {"api_key_cmd": "pass show k", "model": "m"}}),
            ))
            .unwrap();
        assert_eq!(c.model.model, "m");
        assert_eq!(c.model.extra["api_key_cmd"], json!("pass show k"));
        let back = serde_json::to_value(&c.model).unwrap();
        assert_eq!(back["api_key_cmd"], json!("pass show k"));
        assert_eq!(c.merged(None).unwrap(), c);
    }

    #[test]
    fn ablation_switches_parse_and_default_to_todays_behaviour() {
        let d = SessionConfig::default();
        assert!(d.guards.repeats && d.error_prefix);
        assert_eq!((d.guards.stuck_after, d.guards.streak_stuck), (3, 6));
        assert_eq!(d.builtins.edit, EditMode::Lenient);
        assert_eq!(d.builtins.bash_output, BashOutput::HeadTail);
        let c = d
            .merged(Some(&json!({
                "guards": {"repeats": false, "stuck_after": 0},
                "builtins": {"edit": "strict", "bash_output": "tail"},
                "tool_text": {"bash": {"description": "run it"}},
                "tool_order": ["read", "bash"],
                "error_prefix": false
            })))
            .unwrap();
        assert!(!c.guards.repeats && !c.error_prefix);
        assert_eq!((c.guards.stuck_after, c.guards.streak_note), (0, 3));
        assert_eq!(c.builtins.edit, EditMode::Strict);
        assert_eq!(c.builtins.bash_output, BashOutput::Tail);
        assert_eq!(c.tool_text["bash"].description.as_deref(), Some("run it"));
        assert_eq!(c.tool_text["bash"].input_schema, None);
        assert_eq!(c.tool_order, ["read", "bash"]);
        assert!(
            d.merged(Some(&json!({"builtins": {"edit": "loose"}})))
                .is_err()
        );
        for (name, mode) in [
            ("lines", EditMode::Lines),
            ("anchor", EditMode::Anchor),
            ("patch", EditMode::Patch),
        ] {
            let c = d.merged(Some(&json!({"builtins": {"edit": name}})));
            assert_eq!(c.unwrap().builtins.edit, mode);
        }
    }

    #[test]
    fn empty_json_is_default() {
        let c: SessionConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, SessionConfig::default());
    }
}
