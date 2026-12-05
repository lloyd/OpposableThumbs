//! `edit`: exact text replacement, one block or several.  Most failed edits
//! from small models are an `oldText` that's slightly off, so the errors say
//! where the text nearly matched instead of only that it didn't.  That, and
//! guessing what a malformed call meant, is `EditMode::Lenient`; `Strict` is
//! Pi's edit, so an ablation can measure what the leniency is worth.  The
//! `builtins.edit_*` switches add to either mode, one at a time.

use std::path::Path;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Builtins, EditMode, Effect, Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::{Args, builtin, resolve};

/// The edit tool.  `Default` is lenient with every `builtins.edit_*` switch
/// off; `Edit::new` takes them from the config.
#[derive(Default)]
pub struct Edit {
    pub mode: EditMode,
    /// `builtins.edit_applied`
    pub applied: bool,
    /// `builtins.edit_aliases`
    pub aliases: bool,
    /// `builtins.edit_context`
    pub context: bool,
    /// `builtins.edit_whole`
    pub whole: bool,
}

impl Edit {
    pub fn new(b: &Builtins) -> Self {
        Edit {
            mode: b.edit,
            applied: b.edit_applied,
            aliases: b.edit_aliases,
            context: b.edit_context,
            whole: b.edit_whole,
        }
    }

    fn strict(&self) -> bool {
        self.mode == EditMode::Strict
    }
}

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        builtin(
            "edit",
            "Change part of a file by exact text replacement. Each edits[].oldText must match \
             exactly one place in the file, whitespace and newlines included; add surrounding \
             lines until it does. Batch changes to one file in one call: every edit is matched \
             against the original file, and they must not overlap.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit, relative to the working directory or absolute"},
                    "edits": {
                        "type": "array",
                        "description": "One or more replacements, each matched against the original file",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": {"type": "string", "description": "The exact text to replace"},
                                "newText": {"type": "string", "description": "The text to put in its place"}
                            },
                            "required": ["oldText", "newText"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        match edit(&cx, input, self).await {
            Ok((text, true)) => ToolResult::ok(text).with(Effect::Changed),
            Ok((text, false)) => ToolResult::ok(text),
            Err(text) => ToolResult::err(text),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Change {
    old: String,
    new: String,
}

/// Small models drop `path` when the change is the whole file, then send the
/// same call again, so the error shows the full shape.
const NO_PATH: &str = "Missing `path`: the file to change.";

/// The whole call, for errors about its shape.
const SHAPE: &str = "Call edit as {\"path\": \"<file>\", \"edits\": [{\"oldText\": \"<exact text now \
in the file>\", \"newText\": \"<replacement>\"}]}.";

/// The first of these key pairs a model used.  Pi's names come first; the
/// others are what models trained on other harnesses tend to send.
const KEYS: [(&str, &str); 3] = [
    ("oldText", "newText"),
    ("old_text", "new_text"),
    ("old_string", "new_string"),
];

/// With `builtins.edit_aliases`, any of these, mixed freely: small models
/// pair names from different harnesses (`old_text` with `output_text`) and
/// then resend the same call.
const OLD_KEYS: [&str; 6] = [
    "oldText",
    "old_text",
    "old_string",
    "old",
    "search",
    "input_text",
];
const NEW_KEYS: [&str; 7] = [
    "newText",
    "new_text",
    "new_string",
    "new",
    "replace",
    "replacement",
    "output_text",
];
const PATH_KEYS: [&str; 5] = ["path", "input_file", "file", "file_path", "filename"];

fn one_change(v: &Value, aliases: bool) -> Option<Result<Change, String>> {
    if aliases {
        let o = OLD_KEYS.iter().find(|k| v.get(**k).is_some())?;
        let new = NEW_KEYS.iter().find_map(|k| v.get(*k));
        return Some(match (v[*o].as_str(), new.and_then(Value::as_str)) {
            (Some(old), Some(new)) => Ok(Change {
                old: old.into(),
                new: new.into(),
            }),
            (Some(_), None) => Err(format!("`{o}` needs a matching `newText` string")),
            _ => Err(format!("`{o}` must be a string")),
        });
    }
    KEYS.iter().find_map(|(o, n)| {
        let (old, new) = (v.get(*o), v.get(*n));
        Some(match (old?.as_str(), new.and_then(Value::as_str)) {
            (Some(old), Some(new)) => Ok(Change {
                old: old.into(),
                new: new.into(),
            }),
            (Some(_), None) => Err(format!("`{o}` needs a matching `{n}` string")),
            _ => Err(format!("`{o}` must be a string")),
        })
    })
}

/// A change with only the new text: the model meant to replace the whole
/// file, which is write's job, and it should hear that rather than "no
/// changes".
fn only_new(v: &Value, aliases: bool) -> bool {
    if aliases {
        return !OLD_KEYS.iter().any(|k| v.get(*k).is_some())
            && NEW_KEYS.iter().any(|k| v.get(*k).is_some());
    }
    KEYS.iter()
        .any(|(o, n)| v.get(*o).is_none() && v.get(*n).is_some())
}

/// The newText of a call whose one change has no oldText, which with
/// `builtins.edit_whole` is the whole new file.  Several changes with one
/// like that stay an error: there's no telling what the model meant.
fn whole_text(args: &Args, aliases: bool) -> Option<String> {
    let alone = |v: &Value| one_change(v, aliases).is_none() && only_new(v, aliases);
    let top_change = one_change(&args.0, aliases).is_some() || only_new(&args.0, aliases);
    let parsed;
    let item = match edits_value(args, aliases) {
        None => &args.0,
        Some((_, v)) => {
            let list = match v {
                Value::String(s) => {
                    parsed = serde_json::from_str::<Value>(s).ok()?;
                    &parsed
                }
                v => v,
            };
            match list {
                Value::Array(a) if a.is_empty() => &args.0,
                Value::Array(a) if a.len() == 1 && !top_change => &a[0],
                v @ Value::Object(_) if !top_change => v,
                _ => return None,
            }
        }
    };
    if !alone(item) {
        return None;
    }
    let keys: Vec<&str> = if aliases {
        NEW_KEYS.to_vec()
    } else {
        KEYS.iter().map(|(_, n)| *n).collect()
    };
    keys.iter()
        .find_map(|k| item.get(*k))
        .and_then(Value::as_str)
        .map(String::from)
}

const ONLY_NEW: &str = "has newText but no oldText. edit replaces text that is already in \
the file; to replace the whole file, call write with path and content.";

/// Accepts `edits` as an array, a single object or a JSON string of either,
/// plus a top-level oldText/newText pair, because models send all of them.
fn changes(args: &Args, aliases: bool) -> Result<Vec<Change>, String> {
    let mut out = Vec::new();
    if let Some((key, edits)) = edits_value(args, aliases) {
        let parsed;
        let edits = match edits {
            Value::String(s) => {
                parsed = serde_json::from_str::<Value>(s).map_err(|_| {
                    format!("`{key}` must be a list of {{oldText, newText}} objects")
                })?;
                &parsed
            }
            v => v,
        };
        let list = match edits {
            Value::Array(a) => a.iter().collect(),
            v @ Value::Object(_) => vec![v],
            _ => {
                return Err(format!(
                    "`{key}` must be a list of {{oldText, newText}} objects"
                ));
            }
        };
        for (i, e) in list.into_iter().enumerate() {
            match one_change(e, aliases) {
                Some(c) => out.push(c.map_err(|m| format!("edits[{i}]: {m}"))?),
                None if only_new(e, aliases) => return Err(format!("edits[{i}] {ONLY_NEW}")),
                None => return Err(format!("edits[{i}] needs oldText and newText strings")),
            }
        }
    }
    match one_change(&args.0, aliases) {
        Some(c) => out.push(c?),
        None if out.is_empty() && only_new(&args.0, aliases) => {
            return Err(format!("The call {ONLY_NEW}"));
        }
        None => {}
    }
    if out.is_empty() {
        return Err(format!("No changes given. {SHAPE}"));
    }
    Ok(out)
}

/// The list of changes: `edits`, or another key holding something shaped
/// like it.  Small models rename the list (`edit`, `edit_items`, `changes`)
/// and then resend the same call, so guessing beats a fourth failed call.
fn edits_value(args: &Args, aliases: bool) -> Option<(&str, &Value)> {
    if let Some(v) = args.get("edits") {
        return Some(("edits", v));
    }
    fn shaped(v: &Value, aliases: bool) -> bool {
        let change = |e: &Value| one_change(e, aliases).is_some() || only_new(e, aliases);
        match v {
            Value::Array(a) => a.iter().all(change),
            Value::Object(_) => change(v),
            Value::String(s) => serde_json::from_str::<Value>(s).is_ok_and(|v| shaped(&v, aliases)),
            _ => false,
        }
    }
    // A key that names the path or a text holds that text, even when it
    // reads as JSON: an edit to a JSON file isn't a list of edits.
    let text_key = |k: &str| {
        k == "path"
            || KEYS.iter().any(|(o, n)| k == *o || k == *n)
            || (aliases
                && (OLD_KEYS.contains(&k) || NEW_KEYS.contains(&k) || PATH_KEYS.contains(&k)))
    };
    args.0
        .as_object()?
        .iter()
        .find(|(k, v)| !text_key(k) && shaped(v, aliases))
        .map(|(k, v)| (k.as_str(), v))
}

/// The call as Pi takes it: `path` and an `edits` array of oldText/newText
/// strings, or Pi's plain validation error with the arguments it got.
fn strict_call(args: &Args) -> Result<(String, Vec<Change>), String> {
    let mut problems = Vec::new();
    let path = match args.0.get("path") {
        Some(Value::String(p)) => Some(p.clone()),
        Some(_) => {
            problems.push("path: must be string".to_string());
            None
        }
        None => {
            problems.push("must have required property 'path'".to_string());
            None
        }
    };
    let mut changes = Vec::new();
    match args.0.get("edits") {
        Some(Value::Array(edits)) => {
            for (i, e) in edits.iter().enumerate() {
                let text = |key: &str| match e.get(key) {
                    Some(Value::String(t)) => Ok(t.clone()),
                    Some(_) => Err(format!("edits/{i}/{key}: must be string")),
                    None => Err(format!("edits/{i}: must have required property '{key}'")),
                };
                match (text("oldText"), text("newText")) {
                    (Ok(old), Ok(new)) => changes.push(Change { old, new }),
                    (a, b) => problems.extend([a.err(), b.err()].into_iter().flatten()),
                }
            }
        }
        Some(_) => problems.push("edits: must be array".into()),
        None => problems.push("must have required property 'edits'".into()),
    }
    match path {
        Some(p) if problems.is_empty() => Ok((p, changes)),
        _ => Err(format!(
            "Validation failed for tool \"edit\":\n{}\n\nReceived arguments:\n{}",
            problems
                .iter()
                .map(|p| format!("  - {p}"))
                .collect::<Vec<_>>()
                .join("\n"),
            serde_json::to_string_pretty(&args.0).unwrap_or_default()
        )),
    }
}

/// The path when the model put it inside the edits instead of beside them.
fn item_path(args: &Args, aliases: bool) -> Option<&str> {
    let (_, edits) = edits_value(args, aliases)?;
    let first = match edits {
        Value::Array(a) => a.first()?,
        v => v,
    };
    path_in(first, aliases)
}

/// The path a JSON object names, under `path` or, with aliases, any of
/// `PATH_KEYS`.
pub(crate) fn path_in(v: &Value, aliases: bool) -> Option<&str> {
    let keys = if aliases {
        &PATH_KEYS[..]
    } else {
        &PATH_KEYS[..1]
    };
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .filter(|p| !p.trim().is_empty())
}

/// With no path at all, the one file under the working directory that holds
/// every oldText, if there is exactly one.  The model has said precisely what
/// it wants changed, so a unique match is safer than a bounce: small models
/// tend to resend the same pathless call.
fn guess_path(root: &Path, olds: &[String]) -> Option<String> {
    const MAX_FILES: usize = 500;
    const MAX_BYTES: u64 = 1 << 20;
    let mut found = None;
    let files = crate::search::walk(root)
        .filter_map(Result::ok)
        .filter(|e| e.depth() <= 4 && e.file_type().is_some_and(|t| t.is_file()))
        .filter(|e| !e.path().components().any(|c| c.as_os_str() == "target"))
        .take(MAX_FILES);
    for e in files {
        if e.metadata().map_or(true, |m| m.len() > MAX_BYTES) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        if olds.iter().all(|o| text.contains(o.as_str())) {
            if found.is_some() {
                return None;
            }
            found = Some(crate::search::relative(root, e.path()));
        }
    }
    found
}

/// The file and the changes, read leniently: a path inside the edits, or
/// the one file holding every oldText, when the call has none.
async fn lenient_call(
    cx: &ToolCx,
    args: &Args,
    aliases: bool,
) -> Result<(String, Vec<Change>), String> {
    let changes = changes(args, aliases)?;
    let shown = match given_path(args, aliases)? {
        Some(p) => p,
        None => {
            let root = cx.cwd.clone();
            let olds: Vec<String> = changes.iter().map(|c| c.old.clone()).collect();
            tokio::task::spawn_blocking(move || guess_path(&root, &olds))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| format!("{NO_PATH} {SHAPE}"))?
        }
    };
    Ok((shown, changes))
}

/// The path the call names: beside the edits, under another name, or
/// inside them.
fn given_path(args: &Args, aliases: bool) -> Result<Option<String>, String> {
    let top = match args.opt_str("path")?.filter(|p| !p.trim().is_empty()) {
        Some(p) => Some(p),
        None => path_in(&args.0, aliases),
    };
    Ok(top.or_else(|| item_path(args, aliases)).map(String::from))
}

/// The result text, and whether the file changed.
async fn edit(cx: &ToolCx, input: Value, tool: &Edit) -> Result<(String, bool), String> {
    let args = Args::new(input)?;
    if tool.whole
        && !tool.strict()
        && let Some(new) = whole_text(&args, tool.aliases)
    {
        let given = given_path(&args, tool.aliases)?;
        return crate::edit_whole::replace(cx, given, &new, format!("{NO_PATH} {SHAPE}")).await;
    }
    let (shown, changes) = if tool.strict() {
        strict_call(&args)?
    } else {
        lenient_call(cx, &args, tool.aliases).await?
    };
    let shown = shown.as_str();
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(shown, &cx.cwd);
    let raw = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("File not found: {shown}. Use write to create a new file.")
            }
            std::io::ErrorKind::InvalidData => {
                format!("{shown} isn't UTF-8 text, so it can't be edited")
            }
            _ => format!("Could not read {shown}: {e}"),
        })?;
    let (bom, body) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw.as_str()),
    };
    let crlf = body.contains("\r\n");
    let text = if crlf {
        body.replace("\r\n", "\n")
    } else {
        body.to_string()
    };
    let done = apply(&text, &changes, shown, tool)?;
    let many = changes.len() > 1;
    let already = |a: &[(usize, usize)]| {
        and_list(
            &a.iter()
                .map(|(i, l)| {
                    if many {
                        format!("edits[{i}] at line {l}")
                    } else {
                        format!("line {l}")
                    }
                })
                .collect::<Vec<_>>(),
        )
    };
    if done.lines.is_empty() {
        return Ok((
            format!(
                "No change needed: the newText is already in the file at {} of {shown}, so this \
                 edit was made before. Go on to the next step.",
                already(&done.already)
            ),
            false,
        ));
    }
    let new_text = if crlf {
        done.text.replace('\n', "\r\n")
    } else {
        done.text
    };
    tokio::fs::write(&path, format!("{bom}{new_text}"))
        .await
        .map_err(|e| format!("Could not write {shown}: {e}"))?;
    let at = done.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let (blocks, lines_word) = if at.len() == 1 {
        ("block", "line")
    } else {
        ("blocks", "lines")
    };
    let mut msg = format!(
        "Successfully replaced {} {blocks} in {shown} (at {lines_word} {}).",
        at.len(),
        and_list(&at)
    );
    if !done.already.is_empty() {
        msg.push_str(&format!(
            " Already in the file, so skipped: {}.",
            already(&done.already)
        ));
    }
    Ok((msg, true))
}

/// What `apply` did: the new text, the line each applied change starts on,
/// and, by index, the changes already in the file with their line.
struct Applied {
    text: String,
    lines: Vec<usize>,
    already: Vec<(usize, usize)>,
}

/// Where `new` already sits in `text`, when an edit looks made before: its
/// oldText is gone (`old_at` is `None`, and no loose match found it either),
/// or found only at its own place inside the one copy of newText (an
/// insertion that would go in twice).  A false "made before" tells the model
/// to move on from an edit that never landed, which is worse than an error,
/// so newText must be whole lines, at least two of them with text, found
/// once: a single line, or a piece of one, turns up elsewhere by chance.
fn made_before(text: &str, old: &str, new: &str, old_at: Option<usize>) -> Option<usize> {
    let new = new.replace("\r\n", "\n");
    if new == old || new.lines().filter(|l| !l.trim().is_empty()).count() < 2 {
        return None;
    }
    let mut found = text.match_indices(&new).map(|(at, _)| at);
    let at = found.next()?;
    let end = at + new.len();
    let whole = (at == 0 || text[..at].ends_with('\n'))
        && (end == text.len() || new.ends_with('\n') || text[end..].starts_with('\n'));
    if found.next().is_some() || !whole {
        return None;
    }
    match old_at {
        None => Some(line_of(text, at)),
        Some(o) if o >= at && new.match_indices(old).any(|(i, _)| at + i == o) => {
            Some(line_of(text, at))
        }
        Some(_) => None,
    }
}

fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].matches('\n').count() + 1
}

/// Applies every change against the original text, returning the result and
/// the line each change starts on in the new text.  `strict` matches and
/// fails as Pi does: no squeezed match, and no near misses in the errors.
fn apply(text: &str, changes: &[Change], shown: &str, tool: &Edit) -> Result<Applied, String> {
    let strict = tool.strict();
    let context = tool.context;
    let many = changes.len() > 1;
    let which = |i: usize| {
        if many {
            format!("edits[{i}]")
        } else {
            "the text".to_string()
        }
    };
    let name = |i: usize| {
        if many {
            format!("edits[{i}].oldText")
        } else {
            "oldText".to_string()
        }
    };
    let mut loose: [Option<Loose>; 2] = [None, None];
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut already = Vec::new();
    for (i, c) in changes.iter().enumerate() {
        let old = c.old.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!(
                "{} is empty. It must be text copied from {shown}.",
                name(i)
            ));
        }
        let exact: Vec<usize> = text.match_indices(&old).map(|(at, _)| at).collect();
        if tool.applied
            && let [at] = exact.as_slice()
            && let Some(line) = made_before(text, &old, &c.new, Some(*at))
        {
            already.push((i, line));
            continue;
        }
        let span = match exact.as_slice() {
            [at] => (*at, at + old.len()),
            [] => {
                let mut span = None;
                let passes = if strict { 1 } else { 2 };
                for (l, squeeze) in loose.iter_mut().zip([false, true]).take(passes) {
                    let l = l.get_or_insert_with(|| Loose::new(text, squeeze));
                    let want = Loose::new(&old, squeeze).text;
                    let found: Vec<usize> = l.text.match_indices(&want).map(|(at, _)| at).collect();
                    match found.as_slice() {
                        [at] => {
                            span = Some(l.original_span(*at, want.len()));
                            break;
                        }
                        [] => {}
                        found => {
                            let at: Vec<usize> =
                                found.iter().map(|&b| l.original_span(b, 1).0).collect();
                            let mut e = if strict {
                                pi_duplicates(found.len(), &which(i), many, shown)
                            } else {
                                duplicates(text, &at, &name(i), shown)
                            };
                            if context {
                                e.push_str(&around_each(text, &at, &old, shown));
                            }
                            return Err(e);
                        }
                    }
                }
                match span {
                    Some(span) => span,
                    None if tool.applied
                        && let Some(line) = made_before(text, &old, &c.new, None) =>
                    {
                        already.push((i, line));
                        continue;
                    }
                    None if strict => {
                        let mut e = pi_not_found(&which(i), many, shown);
                        if context {
                            e.push_str(&nearby(text, &old, shown).1);
                        }
                        return Err(e);
                    }
                    None => return Err(not_found(text, &old, &name(i), shown, context)),
                }
            }
            found => {
                let mut e = if strict {
                    pi_duplicates(found.len(), &which(i), many, shown)
                } else {
                    duplicates(text, found, &name(i), shown)
                };
                if context {
                    e.push_str(&around_each(text, found, &old, shown));
                }
                return Err(e);
            }
        };
        spans.push((span.0, span.1, i));
    }
    spans.sort();
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {shown}. Merge them into one edit, or make them cover separate text.",
                w[0].2, w[1].2
            ));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut lines = Vec::new();
    let mut pos = 0;
    for &(start, end, i) in &spans {
        out.push_str(&text[pos..start]);
        lines.push(out.matches('\n').count() + 1);
        out.push_str(&changes[i].new.replace("\r\n", "\n"));
        pos = end;
    }
    out.push_str(&text[pos..]);
    // An edit whose newText matches what it replaces is usually a botched
    // change, so it stays an error even with `edit_applied`.
    if out == text && !spans.is_empty() {
        return Err(format!(
            "No changes made to {shown}: newText is the same as the text it replaces."
        ));
    }
    Ok(Applied {
        text: out,
        lines,
        already,
    })
}

/// Text with trailing whitespace dropped from each line and typographic
/// quotes, dashes and spaces made plain, remembering where each byte came
/// from.  Pi falls back to the same kind of match when the exact one fails.
/// `squeeze` also drops whitespace after each line's indentation: small
/// models (and some servers' tool-call parsers) add or lose a space inside a
/// line, as in `"" .join`, and then repeat the same failing edit.  Keeping
/// the indentation means a block is never matched at the wrong depth.
struct Loose {
    text: String,
    /// For each byte of `text`, the span of the original char it came from.
    from: Vec<(usize, usize)>,
}

impl Loose {
    fn new(original: &str, squeeze: bool) -> Self {
        let mut text = String::with_capacity(original.len());
        let mut from = Vec::with_capacity(original.len());
        let mut base = 0;
        for line in original.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            let mut indented = false;
            for (at, ch) in body.trim_end().char_indices() {
                let plain = plain(ch);
                if squeeze && indented && plain.is_whitespace() {
                    continue;
                }
                indented |= !plain.is_whitespace();
                let span = (base + at, base + at + ch.len_utf8());
                for _ in 0..plain.len_utf8() {
                    from.push(span);
                }
                text.push(plain);
            }
            if line.ends_with('\n') {
                from.push((base + body.len(), base + line.len()));
                text.push('\n');
            }
            base += line.len();
        }
        Loose { text, from }
    }

    fn original_span(&self, at: usize, len: usize) -> (usize, usize) {
        (self.from[at].0, self.from[at + len - 1].1)
    }
}

fn plain(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        c => c,
    }
}

fn duplicates(text: &str, at: &[usize], name: &str, shown: &str) -> String {
    let mut lines: Vec<String> = at
        .iter()
        .take(10)
        .map(|&b| line_of(text, b).to_string())
        .collect();
    if at.len() > 10 {
        lines.push("more".into());
    }
    format!(
        "{name} matches {} places in {shown} (lines {}). It must match exactly one: include \
         more of the surrounding lines so it's unique.",
        at.len(),
        and_list(&lines)
    )
}

/// Pi's words for an oldText that isn't in the file.
fn pi_not_found(which: &str, many: bool, shown: &str) -> String {
    let old = if many { "The oldText" } else { "The old text" };
    format!(
        "Could not find {which} in {shown}. {old} must match exactly including all whitespace \
         and newlines."
    )
}

/// Pi's words for an oldText in more than one place.
fn pi_duplicates(n: usize, which: &str, many: bool, shown: &str) -> String {
    let rule = if many {
        "Each oldText must be unique"
    } else {
        "The text must be unique"
    };
    format!(
        "Found {n} occurrences of {which} in {shown}. {rule}. Please provide more context to \
         make it unique."
    )
}

const SNIPPET_LINES: usize = 20;
const SNIPPET_BYTES: usize = 2048;
/// With `edit_context`, a file this short is shown whole when oldText isn't
/// in it: a small model copies from what it sees better than it remembers.
const SMALL_LINES: usize = 200;
const SMALL_BYTES: usize = 16 * 1024;

/// Where oldText nearly matched: its first line, once whitespace is ignored,
/// or failing that the line most like it.
enum Near {
    /// The file line its first line matches, and the span of lines that
    /// oldText would cover there.
    First(usize, usize, usize),
    Closest(usize),
}

fn near(file: &[&str], old: &str) -> Option<Near> {
    let want: Vec<&str> = old.lines().collect();
    let (first_i, first) = want
        .iter()
        .enumerate()
        .find(|(_, l)| !l.trim().is_empty())?;
    let first = first.trim();
    match file.iter().position(|l| l.trim() == first) {
        Some(n) => {
            let start = n.saturating_sub(first_i);
            let end = (start + want.len() + 2)
                .min(file.len())
                .min(start + SNIPPET_LINES);
            Some(Near::First(n, start, end))
        }
        None => closest(file, first).map(|(n, _)| Near::Closest(n)),
    }
}

fn not_found(text: &str, old: &str, name: &str, shown: &str, context: bool) -> String {
    let mut msg = format!(
        "{name} was not found in {shown}. It must match the file exactly, including whitespace, \
         indentation and newlines."
    );
    let file: Vec<&str> = text.lines().collect();
    if context {
        let (hint, lines) = nearby(text, old, shown);
        msg.push_str(&hint);
        msg.push_str(&lines);
        return msg;
    }
    let hint = match near(&file, old) {
        Some(Near::First(n, start, end)) => {
            let snippet =
                crate::truncate::start_within(&file[start..end].join("\n"), SNIPPET_BYTES)
                    .to_string();
            format!(
                "\n\nIts first line matches line {} once whitespace is ignored, but what follows \
                 differs. Lines {}-{end} of the file are:\n```\n{snippet}\n```",
                n + 1,
                start + 1
            )
        }
        Some(Near::Closest(n)) => format!(
            "\n\nThe closest line is {}:\n```\n{}\n```",
            n + 1,
            crate::truncate::start_within(file[n], 400)
        ),
        None if old.trim().is_empty() => return msg,
        None => String::new(),
    };
    msg.push_str(&hint);
    msg.push_str("\nRead the file again if you are unsure of its current text.");
    msg
}

/// For an oldText that isn't in the file: a sentence on where it nearly
/// matched, and the file with line numbers, all of it when it's small or
/// the lines around the near miss.  Small models given only "not found"
/// resend the same oldText, or edit blind instead of reading first.
fn nearby(text: &str, old: &str, shown: &str) -> (String, String) {
    let file: Vec<&str> = text.lines().collect();
    let near = near(&file, old);
    let hint = match near {
        Some(Near::First(n, ..)) => format!(
            "\n\nIts first line matches line {} once whitespace is ignored, but what follows \
             differs.",
            n + 1
        ),
        Some(Near::Closest(n)) => format!("\n\nThe closest line is {}.", n + 1),
        None => String::new(),
    };
    let copy = "\nCopy oldText from these lines exactly, without the line numbers.";
    if file.len() <= SMALL_LINES && text.len() <= SMALL_BYTES {
        let all = numbered(&file, 0, file.len());
        return (
            hint,
            format!(
                "\n\n{shown} as it is now (line numbers are not part of the file):\n```\n{all}\n```{copy}"
            ),
        );
    }
    let (from, to) = match near {
        Some(Near::First(_, start, end)) => (start.saturating_sub(2), end + 2),
        Some(Near::Closest(n)) => (n.saturating_sub(5), n + 6),
        None => {
            return (
                hint,
                "\nRead the file again to see its current text.".into(),
            );
        }
    };
    let to = to.min(file.len());
    let lines = crate::truncate::start_within(&numbered(&file, from, to), SMALL_BYTES).to_string();
    (
        hint,
        format!(
            "\n\nLines {}-{to} of {shown} (line numbers are not part of the file):\n```\n{lines}\n```{copy}",
            from + 1
        ),
    )
}

/// For an oldText in more than one place: the lines around each, numbered,
/// so the model can see what tells them apart.
fn around_each(text: &str, at: &[usize], old: &str, shown: &str) -> String {
    const SHOWN: usize = 5;
    const PAD: usize = 2;
    let file: Vec<&str> = text.lines().collect();
    let tall = old.trim_end_matches('\n').lines().count().max(1);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for &b in at.iter().take(SHOWN) {
        let n = line_of(text, b) - 1;
        let span = (n.saturating_sub(PAD), (n + tall + PAD).min(file.len()));
        match spans.last_mut() {
            Some(last) if span.0 <= last.1 => last.1 = last.1.max(span.1),
            _ => spans.push(span),
        }
    }
    let blocks: Vec<String> = spans
        .iter()
        .map(|&(from, to)| numbered(&file, from, to))
        .collect();
    let more = if at.len() > SHOWN {
        format!(" (the first {SHOWN})")
    } else {
        String::new()
    };
    let blocks = crate::truncate::start_within(&blocks.join("\n...\n"), SMALL_BYTES).to_string();
    format!(
        "\n\nWhere it matches in {shown}{more} (line numbers are not part of the file):\n```\n{blocks}\n```\n\
         Add lines from around the one you mean to oldText, so it matches only there."
    )
}

/// Lines `from..to` of `file`, each with its 1-based number.
fn numbered(file: &[&str], from: usize, to: usize) -> String {
    (from..to.min(file.len()))
        .map(|i| format!("{:>4}  {}", i + 1, file[i]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The file line most like `want` by shared character pairs, if any is
/// close enough to be worth showing.
fn closest<'a>(file: &[&'a str], want: &str) -> Option<(usize, &'a str)> {
    let pairs = |s: &str| {
        let c: Vec<char> = s.trim().chars().collect();
        let mut v: Vec<(char, char)> = c.windows(2).map(|w| (w[0], w[1])).collect();
        v.sort();
        v
    };
    let a = pairs(want);
    if a.is_empty() {
        return None;
    }
    let mut best = (0.0, 0);
    for (n, line) in file.iter().enumerate() {
        let b = pairs(line);
        if b.is_empty() {
            continue;
        }
        let (mut i, mut j, mut shared) = (0, 0, 0);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    shared += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        let score = 2.0 * shared as f64 / (a.len() + b.len()) as f64;
        if score > best.0 {
            best = (score, n);
        }
    }
    (best.0 >= 0.6).then(|| (best.1, file[best.1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::fs;
    use std::path::Path;

    async fn run(dir: &Path, input: Value) -> ToolResult {
        Edit::default().call(cx(dir), input).await
    }

    async fn strict(dir: &Path, input: Value) -> ToolResult {
        Edit {
            mode: EditMode::Strict,
            ..Edit::default()
        }
        .call(cx(dir), input)
        .await
    }

    fn file(dir: &Path, text: &str) {
        fs::write(dir.join("f.rs"), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        fs::read_to_string(dir.join("f.rs")).unwrap()
    }

    #[tokio::test]
    async fn replaces_a_unique_match() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "fn a() {}\nfn b() {}\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "fn b() {}", "newText": "fn c() {}"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(
            r.content,
            "Successfully replaced 1 block in f.rs (at line 2)."
        );
        assert_eq!(read(d.path()), "fn a() {}\nfn c() {}\n");
    }

    #[tokio::test]
    async fn applies_several_edits_against_the_original() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "one\ntwo\nthree\nfour\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "edits": [
                {"oldText": "four", "newText": "4"},
                {"oldText": "one\n", "newText": "1\n1b\n"}
            ]}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "1\n1b\ntwo\nthree\n4\n");
        assert!(
            r.content.contains("2 blocks") && r.content.contains("lines 1 and 5"),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn accepts_edits_as_a_string_or_object_and_other_key_names() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c");
        let s = json!({"path": "f.rs", "edits": "[{\"oldText\":\"a\",\"newText\":\"A\"}]"});
        assert!(run(d.path(), s).await.ok);
        let o = json!({"path": "f.rs", "edits": {"oldText": "b", "newText": "B"}});
        assert!(run(d.path(), o).await.ok);
        let cc = json!({"path": "f.rs", "old_string": "c", "new_string": "C"});
        assert!(run(d.path(), cc).await.ok);
        assert_eq!(read(d.path()), "A B C");
    }

    #[tokio::test]
    async fn several_matches_name_their_lines() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "x = 1\ny = 2\nx = 1\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "x = 1", "newText": "x = 3"}),
        )
        .await;
        assert!(!r.ok);
        assert!(
            r.content.contains("matches 2 places") && r.content.contains("lines 1 and 3"),
            "{}",
            r.content
        );
        assert_eq!(read(d.path()), "x = 1\ny = 2\nx = 1\n");
    }

    #[tokio::test]
    async fn not_found_shows_the_near_miss() {
        let d = tempfile::tempdir().unwrap();
        file(
            d.path(),
            "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
        );
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "fn main() {\n  let x = 1;", "newText": "z"}),
        )
        .await;
        assert!(!r.ok);
        assert!(r.content.contains("was not found"), "{}", r.content);
        assert!(
            r.content.contains("matches line 1") && r.content.contains("    let x = 1;"),
            "{}",
            r.content
        );

        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "printn!(\"{x}\");", "newText": "z"}),
        )
        .await;
        assert!(r.content.contains("closest line is 3"), "{}", r.content);

        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "nothing like it", "newText": "z"}),
        )
        .await;
        assert!(!r.content.contains("closest"), "{}", r.content);
    }

    #[tokio::test]
    async fn falls_back_to_a_loose_match() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "let s = \u{201C}hi\u{201D};   \nnext\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "let s = \"hi\";\nnext", "newText": "done"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "done\n");
    }

    #[tokio::test]
    async fn ignores_spaces_inside_a_line_but_not_indentation() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "def f(c):\n    out.append(\"\".join(c))\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "    out.append(\"\" .join(c))", "newText": "    pass"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "def f(c):\n    pass\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "  pass", "newText": "x"}),
        )
        .await;
        assert!(
            r.ok,
            "a substring at any depth still matches: {}",
            r.content
        );
        file(d.path(), "if a:\n    b = 1\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "if a:\nb = 1", "newText": "x"}),
        )
        .await;
        assert!(!r.ok, "a block at the wrong depth must not match");
    }

    #[tokio::test]
    async fn a_renamed_list_of_edits_still_applies() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c");
        for (key, from, to) in [("edit_items", "a", "x"), ("edit", "b", "y")] {
            let r = run(
                d.path(),
                json!({"path": "f.rs", key: [{"oldText": from, "newText": to}]}),
            )
            .await;
            assert!(r.ok, "{key}: {}", r.content);
        }
        assert_eq!(read(d.path()), "x y c");
        let r = run(d.path(), json!({"path": "f.rs", "edit": []})).await;
        assert!(r.content.contains("\"edits\": ["), "{}", r.content);
    }

    #[tokio::test]
    async fn new_text_alone_points_to_write_and_an_inner_path_is_used() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c");
        let r = run(
            d.path(),
            json!({"edit": [{"newText": "whole file", "path": "f.rs"}]}),
        )
        .await;
        assert!(r.content.contains("call write"), "{}", r.content);
        let r = run(d.path(), json!({"path": "f.rs", "newText": "whole file"})).await;
        assert!(r.content.contains("call write"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "", "edits": [{"oldText": "b", "newText": "y", "path": "f.rs"}]}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "a y c");
    }

    #[tokio::test]
    async fn a_missing_path_is_the_one_file_holding_the_old_text() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "fn a() {}\n");
        fs::create_dir(d.path().join("src")).unwrap();
        fs::write(d.path().join("src/other.rs"), "fn b() {}\n").unwrap();
        let r = run(
            d.path(),
            json!({"edits": [{"oldText": "fn b()", "newText": "fn c()"}]}),
        )
        .await;
        assert!(r.ok && r.content.contains("src/other.rs"), "{}", r.content);
        assert_eq!(
            fs::read_to_string(d.path().join("src/other.rs")).unwrap(),
            "fn c() {}\n"
        );
        let r = run(
            d.path(),
            json!({"edits": [{"oldText": "fn ", "newText": "x"}]}),
        )
        .await;
        assert!(!r.ok, "two files match, so no guess: {}", r.content);
    }

    #[tokio::test]
    async fn a_missing_path_shows_the_whole_call() {
        let d = tempfile::tempdir().unwrap();
        let r = run(
            d.path(),
            json!({"edits": [{"oldText": "a", "newText": "b"}]}),
        )
        .await;
        assert!(!r.ok);
        assert!(r.content.contains("\"path\": \"<file>\""), "{}", r.content);
    }

    #[tokio::test]
    async fn strict_takes_only_the_schema_and_answers_as_pi_does() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c\nx = 1\nx = 1\ns = \u{201C}q\u{201D}   \n");
        let ok = json!({"path": "f.rs", "edits": [{"oldText": "a b", "newText": "A B"}]});
        assert!(strict(d.path(), ok).await.ok);
        for bad in [
            json!({"path": "f.rs", "oldText": "c", "newText": "C"}),
            json!({"path": "f.rs", "edit": [{"oldText": "c", "newText": "C"}]}),
            json!({"path": "f.rs", "edits": {"oldText": "c", "newText": "C"}}),
            json!({"edits": [{"oldText": "c", "newText": "C", "path": "f.rs"}]}),
            json!({"path": "f.rs", "edits": [{"newText": "C"}]}),
        ] {
            let r = strict(d.path(), bad.clone()).await;
            assert!(!r.ok, "{bad}");
            assert!(
                r.content
                    .starts_with("Validation failed for tool \"edit\":\n  - ")
                    && r.content.contains("\n\nReceived arguments:\n{"),
                "{}",
                r.content
            );
        }
        let r = strict(
            d.path(),
            json!({"path": "f.rs", "edits": [{"newText": "C"}]}),
        )
        .await;
        assert!(
            r.content
                .contains("edits/0: must have required property 'oldText'")
        );
        let r = strict(d.path(), json!({"edits": []})).await;
        assert!(r.content.contains("must have required property 'path'"));
        let one = |old: &str| json!({"path": "f.rs", "edits": [{"oldText": old, "newText": "z"}]});
        let r = strict(d.path(), one("A  B")).await;
        assert_eq!(
            r.content,
            "Could not find the text in f.rs. The old text must match exactly including all \
             whitespace and newlines.",
            "no squeezed match and no near miss"
        );
        let r = strict(d.path(), one("x = 1")).await;
        assert_eq!(
            r.content,
            "Found 2 occurrences of the text in f.rs. The text must be unique. Please provide \
             more context to make it unique."
        );
        let two = json!({"path": "f.rs", "edits": [
            {"oldText": "A B", "newText": "a"}, {"oldText": "nope", "newText": "b"}
        ]});
        let r = strict(d.path(), two).await;
        assert!(
            r.content
                .starts_with("Could not find edits[1] in f.rs. The oldText")
        );
        assert!(
            strict(d.path(), one("s = \"q\"")).await.ok,
            "Pi's fuzzy match is kept"
        );
        assert_eq!(read(d.path()), "A B c\nx = 1\nx = 1\nz   \n");
    }

    #[test]
    fn squeeze_keeps_indentation_and_maps_back() {
        let l = Loose::new("  a  =  b\n", true);
        assert_eq!(l.text, "  a=b\n");
        assert_eq!(l.original_span(2, 3), (2, 9));
    }

    #[tokio::test]
    async fn keeps_crlf_and_bom() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "\u{feff}a\r\nb\r\nc\r\n");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "a\nb", "newText": "a\nB\nb2"}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(read(d.path()), "\u{feff}a\r\nB\r\nb2\r\nc\r\n");
    }

    #[tokio::test]
    async fn rejects_overlap_empty_noop_and_missing_files() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "abcdef");
        let r = run(
            d.path(),
            json!({"path": "f.rs", "edits": [{"oldText": "abcd", "newText": "x"}, {"oldText": "cdef", "newText": "y"}]}),
        )
        .await;
        assert!(r.content.contains("overlap"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "", "newText": "x"}),
        )
        .await;
        assert!(r.content.contains("empty"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "f.rs", "oldText": "abc", "newText": "abc"}),
        )
        .await;
        assert!(r.content.contains("No changes"), "{}", r.content);
        let r = run(
            d.path(),
            json!({"path": "nope.rs", "oldText": "a", "newText": "b"}),
        )
        .await;
        assert!(
            r.content.contains("File not found") && r.content.contains("write"),
            "{}",
            r.content
        );
        let r = run(d.path(), json!({"path": "f.rs"})).await;
        assert!(r.content.starts_with("No changes given"), "{}", r.content);
        let r = run(d.path(), json!({"path": "f.rs", "oldText": "a"})).await;
        assert!(r.content.contains("`newText`"), "{}", r.content);
        assert_eq!(read(d.path()), "abcdef");
    }

    fn with(mode: EditMode) -> Edit {
        Edit::new(&Builtins {
            edit: mode,
            ..Builtins::default()
        })
    }

    #[tokio::test]
    async fn an_edit_made_before_succeeds_without_writing() {
        let d = tempfile::tempdir().unwrap();
        file(
            d.path(),
            "def f():\n    x = 0\n    return 2\n\ndef g():\n    pass\n",
        );
        let resend = json!({"path": "f.rs", "edits": [
            {"oldText": "    x = 0\n    return 1\n", "newText": "    x = 0\n    return 2\n"}
        ]});
        for mode in [EditMode::Lenient, EditMode::Strict] {
            let r = with(mode).call(cx(d.path()), resend.clone()).await;
            assert!(r.ok, "{}", r.content);
            assert!(
                r.content.contains("already in the file at line 2"),
                "{}",
                r.content
            );
            assert_eq!(r.effect, Effect::None);
        }
        assert!(
            !run(d.path(), resend).await.ok,
            "off, it's an error as before"
        );
        let insert =
            json!({"path": "f.rs", "oldText": "def g():\n", "newText": "def g():\n    y = 1\n"});
        let r = with(EditMode::Lenient)
            .call(cx(d.path()), insert.clone())
            .await;
        assert!(r.ok && r.effect == Effect::Changed, "{}", r.content);
        let r = with(EditMode::Lenient).call(cx(d.path()), insert).await;
        assert!(r.ok && r.content.contains("line 5"), "{}", r.content);
        assert_eq!(
            read(d.path()),
            "def f():\n    x = 0\n    return 2\n\ndef g():\n    y = 1\n    pass\n"
        );
        let r = with(EditMode::Lenient)
            .call(
                cx(d.path()),
                json!({"path": "f.rs", "edits": [
                    {"oldText": "    x = 0\n    return 1", "newText": "    x = 0\n    return 2"},
                    {"oldText": "    pass", "newText": "    return 3"}
                ]}),
            )
            .await;
        assert!(r.ok && r.effect == Effect::Changed, "{}", r.content);
        assert!(
            r.content.contains("skipped: edits[0] at line 2"),
            "{}",
            r.content
        );
        assert!(read(d.path()).ends_with("    y = 1\n    return 3\n"));
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_is_still_an_error() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "def g():\n    pass\n");
        let same = json!({"path": "f.rs", "edits": [
            {"oldText": "def g():\n    pass", "newText": "def g():\n    pass"}
        ]});
        for tool in [
            with(EditMode::Lenient),
            with(EditMode::Strict),
            Edit::default(),
        ] {
            let r = tool.call(cx(d.path()), same.clone()).await;
            assert!(
                !r.ok && r.content.contains("No changes made"),
                "{}",
                r.content
            );
        }
    }

    /// A false "made before" sends the model on from an edit that never
    /// landed, so only whole lines found once count.
    #[tokio::test]
    async fn new_text_found_by_chance_is_not_taken_as_made() {
        let d = tempfile::tempdir().unwrap();
        let src = "def f(xs):\n    total = 0  \n    for x in xs:\n        total += x\n    return total\n\ndef g():\n    return None\n    return None\n";
        let lenient = with(EditMode::Lenient);
        let strict = with(EditMode::Strict);
        for (tool, old, new) in [
            (&lenient, "    return Nil", "    return total"),
            (&lenient, "    return totl", "    return tot"),
            (&strict, "    retrun total", "    return total"),
            (
                &lenient,
                "        total += y\n    return total",
                "total += x\n    return total",
            ),
            (
                &strict,
                "    total = 1",
                "    total = 0  \n    for x in xs:",
            ),
        ] {
            file(d.path(), src);
            let r = tool
                .call(
                    cx(d.path()),
                    json!({"path": "f.rs", "oldText": old, "newText": new}),
                )
                .await;
            assert!(!r.ok, "{old:?} -> {new:?}: {}", r.content);
        }
        file(d.path(), src);
        let r = lenient
            .call(
                cx(d.path()),
                json!({"path": "f.rs", "oldText": "    total = 0\n    for x in xs:", "newText": "    return None"}),
            )
            .await;
        assert!(r.ok && r.effect == Effect::Changed, "{}", r.content);
        assert!(
            read(d.path()).starts_with("def f(xs):\n    return None\n        total"),
            "a whitespace-only miss is applied, not taken as made: {}",
            read(d.path())
        );
    }

    #[tokio::test]
    async fn json_text_with_alias_names_is_text() {
        let d = tempfile::tempdir().unwrap();
        for (src, old, new) in [
            ("{\"new\": 1}\n", "{\"new\": 1}", "{\"new\": 2}"),
            (
                "{\"search\": \"a\", \"replace\": \"b\"}\n",
                "{\"search\": \"a\", \"replace\": \"b\"}",
                "{\"search\": \"a\", \"replace\": \"c\"}",
            ),
            (
                "{\"oldText\": \"a\", \"newText\": \"b\"}\n",
                "{\"oldText\": \"a\", \"newText\": \"b\"}",
                "{}",
            ),
        ] {
            for tool in [with(EditMode::Lenient), Edit::default()] {
                file(d.path(), src);
                let r = tool
                    .call(
                        cx(d.path()),
                        json!({"path": "f.rs", "oldText": old, "newText": new}),
                    )
                    .await;
                assert!(r.ok, "{src}: {}", r.content);
                assert_eq!(read(d.path()), format!("{new}\n"));
            }
        }
    }

    #[tokio::test]
    async fn new_text_in_two_places_is_not_taken_as_made() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "x = 2\ny = 2\nx = 2\ny = 2\n");
        let r = with(EditMode::Lenient)
            .call(
                cx(d.path()),
                json!({"path": "f.rs", "oldText": "x = 1\ny = 1", "newText": "x = 2\ny = 2"}),
            )
            .await;
        assert!(!r.ok && r.content.contains("not found"), "{}", r.content);
    }

    #[tokio::test]
    async fn lenient_takes_other_names_for_path_and_texts() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "a b c d");
        for call in [
            json!({"input_file": "f.rs", "old_text": "a", "output_text": "A"}),
            json!({"file_path": "f.rs", "search": "b", "replace": "B"}),
            json!({"filename": "f.rs", "edits": [{"input_text": "c", "replacement": "C"}]}),
            json!({"file": "f.rs", "old": "d", "new": "D"}),
        ] {
            let r = with(EditMode::Lenient)
                .call(cx(d.path()), call.clone())
                .await;
            assert!(r.ok, "{call}: {}", r.content);
        }
        assert_eq!(read(d.path()), "A B C D");
        let r = run(
            d.path(),
            json!({"input_file": "f.rs", "old_text": "A", "output_text": "a"}),
        )
        .await;
        assert!(!r.ok, "off, as before");
        let r = with(EditMode::Strict)
            .call(
                cx(d.path()),
                json!({"path": "f.rs", "edits": [{"old_text": "A", "new_text": "a"}]}),
            )
            .await;
        assert!(
            r.content.starts_with("Validation failed"),
            "strict ignores aliases"
        );
    }

    #[tokio::test]
    async fn context_shows_a_small_file_whole_and_a_big_one_near_the_miss() {
        let d = tempfile::tempdir().unwrap();
        file(d.path(), "def total(b):\n    return 0\n");
        let miss = json!({"path": "f.rs", "edits": [
            {"oldText": "def total(b):\n    return 1", "newText": "z"}
        ]});
        for mode in [EditMode::Lenient, EditMode::Strict] {
            let r = with(mode).call(cx(d.path()), miss.clone()).await;
            assert!(!r.ok);
            assert!(
                r.content.contains("f.rs as it is now")
                    && r.content
                        .contains("   1  def total(b):\n   2      return 0\n```"),
                "{}",
                r.content
            );
        }
        let big: String = (1..=300).map(|i| format!("line_{i} = {i}\n")).collect();
        file(d.path(), &big);
        let r = with(EditMode::Lenient)
            .call(
                cx(d.path()),
                json!({"path": "f.rs", "oldText": "line_150 = 151", "newText": "z"}),
            )
            .await;
        assert!(r.content.contains("Lines 145-155 of f.rs"), "{}", r.content);
        assert!(r.content.contains(" 150  line_150 = 150"), "{}", r.content);
        assert!(!r.content.contains("line_1 = 1\n"), "{}", r.content);
    }

    #[tokio::test]
    async fn context_shows_each_match_with_its_neighbours() {
        let d = tempfile::tempdir().unwrap();
        file(
            d.path(),
            "def a():\n    x = 1\n    y = 2\n    z = 3\n\n\ndef b():\n    x = 1\n",
        );
        let dup =
            json!({"path": "f.rs", "edits": [{"oldText": "    x = 1", "newText": "    x = 2"}]});
        for mode in [EditMode::Lenient, EditMode::Strict] {
            let r = with(mode).call(cx(d.path()), dup.clone()).await;
            assert!(!r.ok);
            assert!(
                r.content
                    .contains("   1  def a():\n   2      x = 1\n   3      y = 2\n   4  ")
                    && r.content.contains(
                        "   4      z = 3\n...\n   6  \n   7  def b():\n   8      x = 1\n```"
                    ),
                "{}",
                r.content
            );
            assert!(r.content.contains("Add lines from around"), "{}", r.content);
        }
        let r = run(d.path(), dup).await;
        assert!(!r.content.contains("..."), "off, as before: {}", r.content);
    }

    #[test]
    fn loose_maps_back_to_original_bytes() {
        let l = Loose::new("a\u{2014}b  \nc", false);
        assert_eq!(l.text, "a-b\nc");
        assert_eq!(l.original_span(1, 1), (1, 4));
        assert_eq!(l.original_span(0, 4), (0, 8));
    }
}
