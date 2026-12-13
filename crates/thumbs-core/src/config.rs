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
    /// Whether an assistant turn's reasoning goes back to the model.
    pub reasoning: Reasoning,
    /// What happens when a reply hits the output limit with no tool call
    /// and no text.
    pub on_length: OnLength,
    pub builtins: Builtins,
    /// A turn whose tool calls include a successful `write` ends right after
    /// the results, with no model call to sum up.  The model gets no chance
    /// to go on or say what it did, which suits a bench's one-file task (the
    /// call after a whole-file write is nearly always a closing reply no one
    /// reads) and nothing interactive, so it is off unless a profile says.
    pub end_after_write: bool,
    /// Whether a turn that ran a `code_run` script without an error gets one
    /// more step, after its reply, to save the scripts worth keeping.  A
    /// small model asked to save as it goes answers and forgets.
    pub keep_scripts: bool,
    pub verify: Verify,
    pub max_steps: u32,
    /// What the session may spend over its whole life; a subagent's cap.
    pub budget: Budget,
    /// A tool still running after this long hands the model a job handle and
    /// finishes in the background (rule 12).
    pub job_after_ms: u64,
    /// Bytes of tool output the model sees before the rest is cut.
    pub tool_output_limit: usize,
    /// Name each turn's goal with one short model call beside it, so a
    /// person can find and measure work goal by goal.  Unset, the command
    /// decides: `thumbs node` names goals, a one-shot run and a bench don't.
    pub goals: Option<bool>,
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
            reasoning: Reasoning::Turn,
            on_length: OnLength::Nudge,
            builtins: Builtins::default(),
            end_after_write: false,
            keep_scripts: true,
            verify: Verify::default(),
            max_steps: 50,
            budget: Budget::default(),
            job_after_ms: 120_000,
            tool_output_limit: 50_000,
            goals: None,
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

/// Which reasoning goes back to the model with its assistant turns.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reasoning {
    /// Never: every call plans again from the transcript alone.
    Drop,
    /// Since the turn began: about what Gemma 4's template renders unless
    /// told to preserve thinking, so the model sees what it was trained on,
    /// and old turns' thinking doesn't fill the context.  The cost is the
    /// prompt cache at each new turn: a server that rendered the last turn's
    /// thinking (llama.cpp does by default) reads that turn in again.
    #[default]
    Turn,
    /// Always, as Pi does.  The chat template decides what it renders:
    /// llama.cpp asks templates to preserve thinking unless started with
    /// `--no-reasoning-preserve`.
    Keep,
}

/// What happens when a reply spends all of `max_tokens` thinking, with no
/// text and no tool call.  A small model can think through its whole budget
/// and never act, and ending the turn then throws the turn away.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OnLength {
    /// The turn ends, as Pi's does.
    End,
    /// Once a turn, the model is told to act now and called again.
    #[default]
    Nudge,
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
    /// The same, for a call that failed the same way each time with no file
    /// changed between.  Benches show no recovery once a failed call is
    /// repeated word for word, but the warning lands on the second, so the
    /// stop waits for the third: at two the model never read it.
    pub stuck_after_fail: u32,
    /// Failures in a row of one tool before the turn ends "stuck".
    pub streak_stuck: u32,
    /// Failures in a row of one tool before the turn ends "stuck" when no
    /// file changed since the first of them: the model is going nowhere.
    /// Any command that ran counts as a change, since it may have been one.
    pub streak_idle_stuck: u32,
    /// Whether a command that ran and exited nonzero counts as a failure in
    /// a streak.  A failing test run between edits is progress, not a loop.
    pub exit_code_streak: bool,
    /// In any turn after the session's first, this many failed calls to
    /// file-changing tools in a row (any other call breaks the run) end the
    /// turn "stuck".  A retry turn that opens with failed edits rarely
    /// recovers, and the first turn sometimes does, so it is left alone.
    pub retry_fail_stop: u32,
    /// Whether a turn a guard stopped gets one more model call to reply with
    /// what it has.  Its tool calls aren't run.  A stuck turn that ends
    /// silent throws away everything it found.
    pub reply_on_stuck: bool,
}

impl Default for Guards {
    fn default() -> Self {
        Guards {
            repeats: true,
            streak_note: 3,
            stuck_after: 3,
            stuck_after_fail: 3,
            streak_stuck: 6,
            streak_idle_stuck: 4,
            exit_code_streak: false,
            retry_fail_stop: 0,
            reply_on_stuck: true,
        }
    }
}

/// What a session may spend over its life, each part unlimited when unset.
/// Running out ends the turn with `budget: <part>`, and a session that has
/// run out closes once its last reply has gone to its parent.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Budget {
    /// Turns, so `turns = 1` is a subagent that replies once and is gone.
    pub turns: Option<u32>,
    /// Model calls.
    pub steps: Option<u32>,
    /// Prompt and completion tokens together.
    pub tokens: Option<u64>,
    /// Wall time from when the session opened; fractions are fine.
    pub minutes: Option<f64>,
}

/// The harness's own test run, apart from anything the model runs.  After
/// each call that changes a file it runs `command` in the session's cwd and
/// reads a score from it, so a turn can end once the tests pass or stop
/// improving, and leave the files as they were at their best.  The model
/// never sees these runs: they're bookkeeping, and showing them would be a
/// different prompt.  Off while `command` is unset.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Verify {
    /// A shell command, run with bash in the session's cwd and the node's
    /// environment.  Exit 0 is a full pass and ends the turn.
    pub command: Option<String>,
    pub score: VerifyScore,
    pub timeout_secs: u64,
    /// Once anything passes, this many changes in a row that don't beat the
    /// best score end the turn.  0 never does.
    pub stop_after_no_gain: u32,
    /// At the end of a turn whose files score below the best seen in it,
    /// put back the files as they were then.
    pub restore_best: bool,
}

impl Default for Verify {
    fn default() -> Self {
        Verify {
            command: None,
            score: VerifyScore::default(),
            timeout_secs: 120,
            stop_after_no_gain: 0,
            restore_best: false,
        }
    }
}

/// How a verify run's output becomes a score from 0 to 1.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerifyScore {
    /// 1 on exit 0, else 0.
    Exit,
    /// Passed over passed plus failed (or errors), from pytest's last
    /// summary line or else cargo's `test result:` lines.  Exit 0 is still
    /// 1, and a run with no exit code, such as a timeout, is 0.
    #[default]
    Counts,
}

/// How the built-in tools behave.  Read when the node registers its tools,
/// so it's the node's defaults that count, not a session's overrides.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Builtins {
    pub edit: EditMode,
    pub bash_output: BashOutput,
    /// An edit whose newText (whole lines, two or more) is in the file once
    /// and whose oldText isn't, or is only inside that newText, succeeds
    /// saying so.  Small models resend an edit that already landed.
    pub edit_applied: bool,
    /// In lenient mode, more names for path, oldText and newText, mixed
    /// freely (`input_file`, `file_path`, `search`, `output_text` and so on).
    pub edit_aliases: bool,
    /// Edit errors show the file with line numbers: all of a small file or
    /// the nearest region when oldText isn't found, and the lines around
    /// each place when it matches more than one.
    pub edit_context: bool,
    /// In lenient mode, an edit whose one change has newText and no oldText
    /// replaces the whole file, inferring a missing path when only one file
    /// fits.  Small models send that shape for a rewrite, and bouncing it to
    /// write costs a model call each time.
    pub edit_whole: bool,
    /// Whose words the tools answer in.  The node reads it at dispatch too,
    /// for Pi's wording of calls that never reach a tool.
    pub text: ToolWords,
}

impl Default for Builtins {
    fn default() -> Self {
        Builtins {
            edit: EditMode::default(),
            bash_output: BashOutput::default(),
            edit_applied: true,
            edit_aliases: true,
            edit_context: true,
            edit_whole: false,
            text: ToolWords::default(),
        }
    }
}

/// Whose words read, write, edit and bash answer in.  The same outcome put
/// another way is a different prompt to a small model, so matching Pi has
/// to go down to the byte before a comparison with it says anything.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolWords {
    #[default]
    Thumbs,
    /// Pi's exact result text, and Pi's argument checks, coercions and edit
    /// matching behind it.  The edit part needs `edit = "strict"`.
    Pi,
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
    /// Tools this session neither lists, finds nor calls, unless `start`
    /// names them: work meant for a subagent that starts with them, such as
    /// mapping a site.  Unset, the command decides: `thumbs node` keeps the
    /// mapping tools for the researcher.
    pub hide: Option<Vec<String>>,
    pub scope: Scope,
    pub loading: Loading,
    /// `all`, `lexical`, or the name of a searcher added with `Node::add_searcher`.
    pub searcher: String,
    /// Groups the node's tools into chests, one text tool each backed by a
    /// tier-two agent, and starts sessions with the chests: `source` (E3)
    /// or `domain` (E4).  Read where the node is wired, not by sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chests: Option<String>,
    /// How many of a search's tools come back with their input schema, best
    /// first; the rest come back as name and description, and searching one's
    /// exact name brings its schema.  Schemas are most of what a search
    /// costs, so fewer is cheaper.
    pub schemas: usize,
    /// Within a turn, a read already made with the same arguments is
    /// answered from that result until any call that may write.  A read is
    /// a tool whose name says list, get, search, count and the like.
    /// Scripts that each read the same pages made a fifth of a bench's calls.
    pub cache_reads: bool,
    /// A result over this many bytes goes to the model as its start and an
    /// id, and code_run scripts read the whole of it as `results.<id>`, when
    /// code_run is loaded.  0 sends every result whole.  A list read whole
    /// into the conversation is paid for again on every later step.
    pub keep_big_results: usize,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        ToolsConfig {
            start: ToolStart::Mode(StartMode::All),
            hide: None,
            scope: Scope::Turn,
            loading: Loading::Inline,
            searcher: "lexical".into(),
            chests: None,
            schemas: usize::MAX,
            cache_reads: true,
            keep_big_results: 6_000,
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
    /// The tools earlier sessions on this node called, the saved scripts and
    /// code mode, plus `tool_search` and `tool_call` for the rest.  All of
    /// them until the node has seen `LEARN_AFTER` sessions.  A big tool
    /// surface is mostly tools no task touches, sent on every call.
    Learned,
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
    fn new_switches_parse_and_turn_back_off() {
        let d = SessionConfig::default();
        assert_eq!(
            (d.reasoning, d.on_length),
            (Reasoning::Turn, OnLength::Nudge)
        );
        assert_eq!(
            (d.guards.stuck_after_fail, d.guards.streak_idle_stuck),
            (3, 4)
        );
        assert!(!d.guards.exit_code_streak);
        let b = &d.builtins;
        assert!(b.edit_applied && b.edit_aliases && b.edit_context && !b.edit_whole);
        let on = d.merged(Some(&json!({"builtins": {"edit_whole": true}})));
        assert!(on.unwrap().builtins.edit_whole);
        let old = d
            .merged(Some(&json!({
                "reasoning": "drop",
                "on_length": "end",
                "guards": {"stuck_after_fail": 0, "streak_idle_stuck": 0, "exit_code_streak": true},
                "builtins": {"edit_applied": false, "edit_aliases": false, "edit_context": false}
            })))
            .unwrap();
        assert_eq!(
            (old.reasoning, old.on_length),
            (Reasoning::Drop, OnLength::End)
        );
        assert_eq!(
            (old.guards.stuck_after_fail, old.guards.streak_idle_stuck),
            (0, 0)
        );
        assert!(old.guards.exit_code_streak);
        let b = &old.builtins;
        assert!(!b.edit_applied && !b.edit_aliases && !b.edit_context);
        let keep = d.merged(Some(&json!({"reasoning": "keep"}))).unwrap();
        assert_eq!(keep.reasoning, Reasoning::Keep);
        assert!(d.merged(Some(&json!({"reasoning": "all"}))).is_err());
        assert!(d.merged(Some(&json!({"on_length": "retry"}))).is_err());
    }

    #[test]
    fn stop_rules_are_off_until_a_profile_turns_them_on() {
        let d = SessionConfig::default();
        assert!(!d.end_after_write && d.guards.retry_fail_stop == 0);
        assert_eq!(d.verify.command, None);
        assert!(!d.verify.restore_best && d.verify.stop_after_no_gain == 0);
        let on = d
            .merged(Some(&json!({
                "end_after_write": true,
                "guards": {"retry_fail_stop": 2},
                "verify": {"command": "pytest -q", "score": "exit", "stop_after_no_gain": 2, "restore_best": true}
            })))
            .unwrap();
        assert!(on.end_after_write && on.verify.restore_best);
        assert_eq!(on.guards.retry_fail_stop, 2);
        assert_eq!(
            on.guards.stuck_after_fail, 3,
            "the other guards keep their defaults"
        );
        assert_eq!(on.verify.command.as_deref(), Some("pytest -q"));
        assert_eq!(
            (on.verify.score, on.verify.stop_after_no_gain),
            (VerifyScore::Exit, 2)
        );
        assert_eq!(on.verify.timeout_secs, 120);
        assert!(
            d.merged(Some(&json!({"verify": {"score": "regex"}})))
                .is_err()
        );
    }

    #[test]
    fn empty_json_is_default() {
        let c: SessionConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, SessionConfig::default());
    }
}
