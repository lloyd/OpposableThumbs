//! `[builtins] text = "pi"`: read, write and edit answering in Pi's exact
//! bytes (bash does it in `bash.rs`, and the node words calls that never
//! reach a tool).  A small model reads its tool results
//! as prompt, so a pi-equiv run whose results differ from Pi's by a word, a
//! trailing newline or a coerced argument isn't the comparison it claims to
//! be.  So this follows Pi's tools and its argument validator closely, down
//! to the cases that look like bugs: an optional null is dropped, a required
//! one becomes the string "null", and a fuzzy edit match rewrites the lines
//! it touches in normalized form.  The short result strings are Pi's
//! behaviour, the way an exit code is, not its prompt text.
//!
//! Those strings come from Pi (https://github.com/badlogic/pi-mono), copyright
//! Mario Zechner, under the MIT license.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Effect, Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::files::image_error;
use crate::truncate::{self, MAX_BYTES, MAX_LINES};
use crate::{Edit, Read, Write, finish};

/// The parts of JSON schema Pi's four tools use.
pub(crate) enum Ty {
    Str,
    Num,
    Arr(&'static Ty),
    /// Properties in schema order, each saying whether it's required.
    Obj(&'static [(&'static str, Ty, bool)]),
}

const EDIT_ITEM: Ty = Ty::Obj(&[("oldText", Ty::Str, true), ("newText", Ty::Str, true)]);
const EDIT_ARGS: Ty = Ty::Obj(&[
    ("path", Ty::Str, true),
    ("edits", Ty::Arr(&EDIT_ITEM), true),
]);
const READ_ARGS: Ty = Ty::Obj(&[
    ("path", Ty::Str, true),
    ("offset", Ty::Num, false),
    ("limit", Ty::Num, false),
]);
const WRITE_ARGS: Ty = Ty::Obj(&[("path", Ty::Str, true), ("content", Ty::Str, true)]);
pub(crate) const BASH_ARGS: Ty =
    Ty::Obj(&[("command", Ty::Str, true), ("timeout", Ty::Num, false)]);

/// The arguments as Pi's validator leaves them, or its error, which lists
/// every problem and then echoes the arguments as they came.
pub(crate) fn validate(tool: &str, schema: &Ty, args: Value) -> Result<Value, String> {
    check(schema, &args).map_err(|p| failed(tool, &p, &pretty(&Echo::Raw(&args))))
}

/// Pi coerces before it checks: optional nulls are dropped, scalars become
/// the schema's type where JavaScript would convert them, and a lone value
/// where a list goes is wrapped in one.
fn check(schema: &Ty, args: &Value) -> Result<Value, Vec<String>> {
    let mut v = args.clone();
    drop_nulls(&mut v, schema);
    let v = convert(v, schema);
    let mut problems = Vec::new();
    explain(&v, schema, "", &mut problems);
    if problems.is_empty() {
        Ok(v)
    } else {
        Err(problems)
    }
}

fn failed(tool: &str, problems: &[String], echo: &str) -> String {
    format!(
        "Validation failed for tool \"{tool}\":\n{}\n\nReceived arguments:\n{echo}",
        problems.join("\n")
    )
}

fn drop_nulls(v: &mut Value, schema: &Ty) {
    match (schema, v) {
        (Ty::Arr(item), Value::Array(a)) => a.iter_mut().for_each(|x| drop_nulls(x, item)),
        (Ty::Obj(props), Value::Object(m)) => {
            for (key, ty, required) in props.iter() {
                if !required && m.get(*key).is_some_and(Value::is_null) {
                    m.remove(*key);
                } else if let Some(x) = m.get_mut(*key) {
                    drop_nulls(x, ty);
                }
            }
        }
        _ => {}
    }
}

fn convert(v: Value, schema: &Ty) -> Value {
    match schema {
        Ty::Str => match &v {
            Value::Bool(b) => Value::String(b.to_string()),
            Value::Number(n) => Value::String(js_num(n.as_f64().unwrap_or(0.0))),
            Value::Null => Value::String("null".into()),
            _ => v,
        },
        Ty::Num => match to_number(&v).and_then(serde_json::Number::from_f64) {
            Some(n) => Value::Number(n),
            None => v,
        },
        Ty::Arr(item) => match v {
            Value::Array(a) => Value::Array(a.into_iter().map(|x| convert(x, item)).collect()),
            v => Value::Array(vec![convert(v, item)]),
        },
        Ty::Obj(props) => match v {
            Value::Object(m) => Value::Object(
                m.into_iter()
                    .map(|(k, x)| match props.iter().find(|p| p.0 == k) {
                        Some(p) => (k, convert(x, &p.1)),
                        None => (k, x),
                    })
                    .collect(),
            ),
            v => v,
        },
    }
}

/// A number as Pi's coercion finds one: JavaScript's `+value`, then the
/// words true and false, then a BigInt literal such as `12n`.
fn to_number(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::Null => Some(0.0),
        Value::String(s) => js_number(s)
            .filter(|n| n.is_finite())
            .or_else(|| match s.to_lowercase().as_str() {
                "false" => Some(0.0),
                "true" => Some(1.0),
                _ => None,
            })
            .or_else(|| {
                let digits = s.strip_suffix('n')?;
                let body = digits.strip_prefix('-').unwrap_or(digits);
                let plain = body == "0" || (!body.starts_with('0') && !body.is_empty());
                let n: f64 = digits.parse().ok()?;
                (plain
                    && body.bytes().all(|b| b.is_ascii_digit())
                    && n.abs() <= 9_007_199_254_740_991.0)
                    .then_some(n)
            }),
        _ => None,
    }
}

/// JavaScript's `Number(s)`.
fn js_number(s: &str) -> Option<f64> {
    let t = s.trim_matches(js_space);
    if t.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(d) = t.strip_prefix(prefix) {
            return (!d.is_empty() && d.chars().all(|c| c.is_digit(radix))).then(|| {
                d.chars().fold(0.0, |n, c| {
                    n * radix as f64 + c.to_digit(radix).unwrap_or(0) as f64
                })
            });
        }
    }
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    if body == "Infinity" {
        return Some(if t.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let ok_mantissa = match mantissa.split_once('.') {
        Some((a, b)) => {
            (digits(a) || a.is_empty())
                && (digits(b) || b.is_empty())
                && !(a.is_empty() && b.is_empty())
        }
        None => digits(mantissa),
    };
    let ok_exp = exp.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    if !(ok_mantissa && ok_exp) {
        return None;
    }
    t.parse().ok()
}

/// What `String.prototype.trim` counts as space, which isn't quite Rust's
/// `char::is_whitespace`: JavaScript adds U+FEFF and leaves out U+0085.
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The validator's problems, each as Pi words it: a dotted path, then
/// `missing` or `expected T, got U`.
fn explain(v: &Value, schema: &Ty, at: &str, out: &mut Vec<String>) {
    let (want, fits) = match schema {
        Ty::Str => ("string", v.is_string()),
        Ty::Num => ("number", v.is_number()),
        Ty::Arr(_) => ("array", v.is_array()),
        Ty::Obj(_) => ("object", v.is_object()),
    };
    if !fits {
        out.push(problem(
            at,
            &format!("expected {want}, got {}", type_name(v)),
        ));
        return;
    }
    match (schema, v) {
        (Ty::Obj(props), Value::Object(m)) => {
            for (key, _, required) in props.iter() {
                if *required && !m.contains_key(*key) {
                    out.push(problem(&format!("{at}/{key}"), "missing"));
                }
            }
            for (key, ty, _) in props.iter() {
                if let Some(x) = m.get(*key) {
                    explain(x, ty, &format!("{at}/{key}"), out);
                }
            }
        }
        (Ty::Arr(item), Value::Array(a)) => {
            for (i, x) in a.iter().enumerate() {
                explain(x, item, &format!("{at}/{i}"), out);
            }
        }
        _ => {}
    }
}

fn problem(pointer: &str, message: &str) -> String {
    let path = match pointer.strip_prefix('/') {
        None => "root".to_string(),
        Some(p) => p.replace('/', "."),
    };
    format!("  - {path}: {message}")
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// A JSON value with its key order spelled out where it isn't serde_json's
/// sorted one, for echoing arguments as Pi does.
enum Echo<'a> {
    Raw(&'a Value),
    Obj(Vec<(&'a str, Echo<'a>)>),
    Arr(Vec<Echo<'a>>),
}

/// `JSON.stringify(v, null, 2)`.  serde_json's pretty printer agrees except
/// on numbers (`1.0` where JavaScript writes `1`).
fn pretty(e: &Echo) -> String {
    let mut out = String::new();
    print(e, 0, &mut out);
    out
}

fn print(e: &Echo, depth: usize, out: &mut String) {
    let pad = |d: usize| "  ".repeat(d);
    match e {
        Echo::Raw(Value::Object(m)) => print(
            &Echo::Obj(m.iter().map(|(k, v)| (k.as_str(), Echo::Raw(v))).collect()),
            depth,
            out,
        ),
        Echo::Raw(Value::Array(a)) => {
            print(&Echo::Arr(a.iter().map(Echo::Raw).collect()), depth, out)
        }
        Echo::Raw(Value::Number(n)) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) if i.unsigned_abs() < 1 << 53 => out.push_str(&i.to_string()),
            _ => out.push_str(&js_num(n.as_f64().unwrap_or(0.0))),
        },
        Echo::Raw(v) => out.push_str(&v.to_string()),
        Echo::Obj(items) if items.is_empty() => out.push_str("{}"),
        Echo::Arr(items) if items.is_empty() => out.push_str("[]"),
        Echo::Obj(items) => {
            out.push_str("{\n");
            for (i, (k, v)) in items.iter().enumerate() {
                out.push_str(&format!("{}{}: ", pad(depth + 1), Value::from(*k)));
                print(v, depth + 1, out);
                out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&format!("{}}}", pad(depth)));
        }
        Echo::Arr(items) => {
            out.push_str("[\n");
            for (i, v) in items.iter().enumerate() {
                out.push_str(&pad(depth + 1));
                print(v, depth + 1, out);
                out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&format!("{}]", pad(depth)));
        }
    }
}

/// JavaScript's `String(n)`.
pub(crate) fn js_num(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if n == 0.0 {
        "0".into()
    } else if n.abs() >= 1e21 || n.abs() < 1e-6 {
        let s = format!("{n:e}");
        match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => s,
        }
    } else {
        format!("{n}")
    }
}

/// Pi's `formatSize`: one decimal, a tie rounded up as `toFixed` does.
pub(crate) fn size(bytes: usize) -> String {
    let tenths = |unit: usize| {
        let t = (bytes as u128 * 10 + unit as u128 / 2) / unit as u128;
        format!("{}.{}", t / 10, t % 10)
    };
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{}KB", tenths(1024))
    } else {
        format!("{}MB", tenths(1024 * 1024))
    }
}

/// Pi's path: unicode spaces made plain, one leading `@` dropped, `~`
/// expanded, a file:// URL taken as its path, then Node's `path.resolve`.
/// Unlike thumbs' own `resolve` it doesn't trim.
fn resolve(input: &str, cwd: &Path) -> PathBuf {
    let plain: String = input
        .chars()
        .map(|c| match c {
            '\u{A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect();
    let p = plain.strip_prefix('@').unwrap_or(&plain);
    let home = std::env::var("HOME").unwrap_or_default();
    let p = if p == "~" {
        home
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else if let Some(rest) = p.strip_prefix("file://") {
        percent_decode(rest.strip_prefix("localhost").unwrap_or(rest))
    } else {
        p.to_string()
    };
    let joined = if p.starts_with('/') {
        p
    } else {
        format!("{}/{p}", cwd.display())
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    PathBuf::from(format!("/{}", parts.join("/")))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) if b[i] == b'%' => {
                out.push(byte);
                i += 3;
            }
            _ => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// read also tries the names a file might really have: macOS screenshot
/// names with a narrow space before AM or PM, the decomposed form, and a
/// curly apostrophe.
fn read_path(path: PathBuf) -> PathBuf {
    if path.exists() {
        return path;
    }
    let s = path.to_string_lossy().into_owned();
    let am_pm = regex::Regex::new(r"(?i) (AM|PM)\.")
        .map(|r| r.replace_all(&s, "\u{202F}$1.").into_owned())
        .unwrap_or_else(|_| s.clone());
    let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
        .normalize(&s)
        .into_owned();
    let curly = |t: &str| t.replace('\'', "\u{2019}");
    [am_pm, nfd.clone(), curly(&s), curly(&nfd)]
        .into_iter()
        .find(|v| *v != s && Path::new(v).exists())
        .map_or(path, PathBuf::from)
}

/// Node's code and libuv's words for an errno, for every errno a file
/// call here can plausibly hit.
fn errno(e: &io::Error) -> Option<(&'static str, &'static str)> {
    Some(match e.raw_os_error()? {
        libc::ENOENT => ("ENOENT", "no such file or directory"),
        libc::EACCES => ("EACCES", "permission denied"),
        libc::EISDIR => ("EISDIR", "illegal operation on a directory"),
        libc::ENOTDIR => ("ENOTDIR", "not a directory"),
        libc::EPERM => ("EPERM", "operation not permitted"),
        libc::EEXIST => ("EEXIST", "file already exists"),
        libc::ENAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        libc::ELOOP => ("ELOOP", "too many symbolic links encountered"),
        libc::EROFS => ("EROFS", "read-only file system"),
        libc::ENOSPC => ("ENOSPC", "no space left on device"),
        libc::ETXTBSY => ("ETXTBSY", "text file is busy"),
        libc::EBUSY => ("EBUSY", "resource busy or locked"),
        libc::EINVAL => ("EINVAL", "invalid argument"),
        libc::EIO => ("EIO", "i/o error"),
        libc::EFAULT => ("EFAULT", "bad address in system call argument"),
        libc::ENOMEM => ("ENOMEM", "not enough memory"),
        libc::EMFILE => ("EMFILE", "too many open files"),
        libc::ENFILE => ("ENFILE", "file table overflow"),
        libc::EAGAIN => ("EAGAIN", "resource temporarily unavailable"),
        libc::EINTR => ("EINTR", "interrupted system call"),
        libc::EFBIG => ("EFBIG", "file too large"),
        libc::EXDEV => ("EXDEV", "cross-device link not permitted"),
        libc::ENOTEMPTY => ("ENOTEMPTY", "directory not empty"),
        libc::EBADF => ("EBADF", "bad file descriptor"),
        libc::ENXIO => ("ENXIO", "no such device or address"),
        libc::ENODEV => ("ENODEV", "no such device"),
        libc::EPIPE => ("EPIPE", "broken pipe"),
        libc::ESPIPE => ("ESPIPE", "invalid seek"),
        libc::EOVERFLOW => ("EOVERFLOW", "value too large for defined data type"),
        libc::EILSEQ => ("EILSEQ", "illegal byte sequence"),
        libc::ECANCELED => ("ECANCELED", "operation canceled"),
        _ => return None,
    })
}

/// A Node fs error's message: `ENOENT: no such file or directory, access
/// '/abs/path'`.  Reads through an open file name no path.
fn node_error(e: &io::Error, syscall: &str, path: Option<&Path>) -> String {
    let Some((code, what)) = errno(e) else {
        return e.to_string();
    };
    match path {
        Some(p) => format!("{code}: {what}, {syscall} '{}'", p.display()),
        None => format!("{code}: {what}, {syscall}"),
    }
}

/// access(2), as Pi checks a file before it reads or edits it.  A directory
/// passes, and fails later at the read.
fn access(path: &Path, mode: libc::c_int) -> io::Result<()> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::ENOENT))?;
    // SAFETY: access(2) reads the NUL-terminated path and keeps no pointer.
    if unsafe { libc::access(c.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The file's bytes, failing as Node's readFile does: opening names the
/// path, reading (a directory) doesn't.
async fn read_bytes(path: &Path) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| node_error(&e, "open", Some(path)))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)
        .await
        .map_err(|e| node_error(&e, "read", None))?;
    Ok(bytes)
}

pub struct PiRead;

#[async_trait]
impl Tool for PiRead {
    fn spec(&self) -> ToolSpec {
        Read.spec()
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        finish(read(&cx, input).await)
    }
}

/// JavaScript's `slice` bounds: fractions cut toward zero, negatives count
/// from the end.
fn js_index(x: f64, len: usize) -> usize {
    let x = x.trunc();
    if x < 0.0 {
        (len as f64 + x).max(0.0) as usize
    } else {
        x.min(len as f64) as usize
    }
}

async fn read(cx: &ToolCx, input: Value) -> Result<String, String> {
    let v = validate("read", &READ_ARGS, input)?;
    let shown = v["path"].as_str().unwrap_or_default();
    let offset = v.get("offset").and_then(Value::as_f64);
    let limit = v.get("limit").and_then(Value::as_f64);
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = read_path(resolve(shown, &cx.cwd));
    access(&path, libc::R_OK).map_err(|e| node_error(&e, "access", Some(&path)))?;
    let bytes = read_bytes(&path).await?;
    // Pi sends images as attachments, which thumbs can't, so they keep
    // thumbs' own refusal.  But what counts as one is Pi's call.
    if is_image(&bytes[..bytes.len().min(4100)]) {
        return Err(image_error(shown, bytes.len()));
    }
    let text = String::from_utf8_lossy(&bytes);
    // Pi splits on every newline, so a file that ends in one has an empty
    // last line, counted and shown.
    let all: Vec<&str> = text.split('\n').collect();
    let total = all.len() as f64;
    let start = match offset {
        Some(o) if o != 0.0 => (o - 1.0).max(0.0),
        _ => 0.0,
    };
    if start >= total {
        return Err(format!(
            "Offset {} is beyond end of file ({total} lines total)",
            js_num(offset.unwrap_or(0.0))
        ));
    }
    let end = limit.map_or(total, |l| (start + l).min(total));
    let (from, to) = (js_index(start, all.len()), js_index(end, all.len()));
    let picked = all.get(from..to.max(from)).unwrap_or_default().join("\n");
    let t = truncate::head(&picked, MAX_LINES, MAX_BYTES);
    let first = js_num(start + 1.0);
    if t.first_line_too_long {
        return Ok(format!(
            "[Line {first} is {}, exceeds {} limit. Use bash: sed -n '{first}p' {shown} | head -c {MAX_BYTES}]",
            size(all.get(from).map_or(0, |l| l.len())),
            size(MAX_BYTES)
        ));
    }
    if let Some(by) = t.by {
        let last = start + 1.0 + t.output_lines as f64 - 1.0;
        let why = match by {
            truncate::By::Lines => String::new(),
            truncate::By::Bytes => format!(" ({} limit)", size(MAX_BYTES)),
        };
        return Ok(format!(
            "{}\n\n[Showing lines {first}-{} of {total}{why}. Use offset={} to continue.]",
            t.content,
            js_num(last),
            js_num(last + 1.0)
        ));
    }
    match limit.map(|l| (start + l).min(total) - start) {
        Some(shown_lines) if start + shown_lines < total => Ok(format!(
            "{}\n\n[{} more lines in file. Use offset={} to continue.]",
            t.content,
            js_num(total - (start + shown_lines)),
            js_num(start + shown_lines + 1.0)
        )),
        _ => Ok(t.content),
    }
}

/// Pi's `detectSupportedImageMimeType`: an image is what its first bytes
/// say, whatever the file is called.  An animated PNG, or a BMP whose
/// header doesn't add up, is read as text.
fn is_image(b: &[u8]) -> bool {
    let at = |i: usize, s: &[u8]| b.get(i..i + s.len()) == Some(s);
    let int = |i: usize, n: usize, big: bool| -> u64 {
        let mut bytes = b.get(i..i + n).unwrap_or_default().to_vec();
        if !big {
            bytes.reverse();
        }
        bytes.iter().fold(0, |v, &x| v << 8 | u64::from(x))
    };
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return b.get(3) != Some(&0xF7);
    }
    if at(0, b"\x89PNG\r\n\x1a\n") {
        if b.len() < 16 || int(8, 4, true) != 13 || !at(12, b"IHDR") {
            return false;
        }
        let mut chunk = 8;
        while chunk + 8 <= b.len() {
            if at(chunk + 4, b"acTL") {
                return false;
            }
            if at(chunk + 4, b"IDAT") {
                break;
            }
            chunk += 12 + int(chunk, 4, true) as usize;
        }
        return true;
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") || (at(0, b"RIFF") && at(8, b"WEBP")) {
        return true;
    }
    if !at(0, b"BM") || b.len() < 26 {
        return false;
    }
    let (size, pixels, dib) = (int(2, 4, false), int(10, 4, false), int(14, 4, false));
    if (size != 0 && (size < 26 || pixels >= size)) || pixels < 14 + dib {
        return false;
    }
    let (planes, bits) = match dib {
        12 => (int(22, 2, false), int(24, 2, false)),
        40..=124 if b.len() >= 30 => (int(26, 2, false), int(28, 2, false)),
        _ => return false,
    };
    planes == 1 && [1, 4, 8, 16, 24, 32].contains(&bits)
}

pub struct PiWrite;

#[async_trait]
impl Tool for PiWrite {
    fn spec(&self) -> ToolSpec {
        Write.spec()
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let r = finish(write(&cx, input).await);
        if r.ok { r.with(Effect::Changed) } else { r }
    }
}

async fn write(cx: &ToolCx, input: Value) -> Result<String, String> {
    let v = validate("write", &WRITE_ARGS, input)?;
    let shown = v["path"].as_str().unwrap_or_default();
    let content = v["content"].as_str().unwrap_or_default();
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let path = resolve(shown, &cx.cwd);
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| node_error(&e, "mkdir", Some(dir)))?;
    }
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| node_error(&e, "open", Some(&path)))?;
    Ok(format!("Successfully wrote to {shown}"))
}

pub struct PiEdit;

#[async_trait]
impl Tool for PiEdit {
    fn spec(&self) -> ToolSpec {
        Edit::default().spec()
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        match edit(&cx, input).await {
            Ok(text) => ToolResult::ok(text).with(Effect::Changed),
            Err(text) => ToolResult::err(text),
        }
    }
}

/// How Pi's `prepareArguments` reshaped the call, for echoing it in Pi's
/// key order when it then fails validation.
struct Prepared {
    args: Value,
    /// A top-level oldText/newText pair went to the end of `edits`, and
    /// whether `edits` was there before (if not, it goes last).
    merged: Option<bool>,
}

/// Pi takes `edits` as a JSON string of the list or of one edit, or as one
/// edit object, and adds a top-level oldText/newText pair to the end of the
/// list, all before it validates.
fn prepare(input: Value) -> Prepared {
    let Value::Object(mut a) = input else {
        return Prepared {
            args: input,
            merged: None,
        };
    };
    let single = |v: &Value| v.is_object() && v["oldText"].is_string() && v["newText"].is_string();
    let edits = match a.get("edits") {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(p) if p.is_array() => Some(p),
            Ok(p) if single(&p) => Some(Value::Array(vec![p])),
            _ => None,
        },
        Some(e) if single(e) => Some(Value::Array(vec![e.clone()])),
        _ => None,
    };
    if let Some(e) = edits {
        a.insert("edits".into(), e);
    }
    let mut merged = None;
    if a.get("oldText").is_some_and(Value::is_string)
        && a.get("newText").is_some_and(Value::is_string)
    {
        let pair = json!({"oldText": a.remove("oldText"), "newText": a.remove("newText")});
        merged = Some(a.contains_key("edits"));
        let mut list = match a.remove("edits") {
            Some(Value::Array(list)) => list,
            _ => Vec::new(),
        };
        list.push(pair);
        a.insert("edits".into(), Value::Array(list));
    }
    Prepared {
        args: Value::Object(a),
        merged,
    }
}

/// The prepared call as Pi prints it: its own new edit keeps oldText
/// before newText, and a list it made goes after the keys that were there.
fn echo(p: &Prepared) -> String {
    let (Some(had_edits), Value::Object(m)) = (p.merged, &p.args) else {
        return pretty(&Echo::Raw(&p.args));
    };
    fn edits(v: &Value) -> Echo<'_> {
        let list = v.as_array().map(Vec::as_slice).unwrap_or_default();
        let Some((pair, rest)) = list.split_last() else {
            return Echo::Raw(v);
        };
        let mut items: Vec<Echo> = rest.iter().map(Echo::Raw).collect();
        items.push(Echo::Obj(vec![
            ("oldText", Echo::Raw(&pair["oldText"])),
            ("newText", Echo::Raw(&pair["newText"])),
        ]));
        Echo::Arr(items)
    }
    let mut items: Vec<(&str, Echo)> = m
        .iter()
        .filter(|(k, _)| had_edits || *k != "edits")
        .map(|(k, v)| {
            (
                k.as_str(),
                if k == "edits" { edits(v) } else { Echo::Raw(v) },
            )
        })
        .collect();
    if !had_edits {
        items.push(("edits", edits(&m["edits"])));
    }
    pretty(&Echo::Obj(items))
}

async fn edit(cx: &ToolCx, input: Value) -> Result<String, String> {
    let prepared = prepare(input);
    let v = check(&EDIT_ARGS, &prepared.args).map_err(|p| failed("edit", &p, &echo(&prepared)))?;
    let shown = v["path"].as_str().unwrap_or_default();
    let edits: Vec<(String, String)> = v["edits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| (text_of(&e["oldText"]), text_of(&e["newText"])))
        .collect();
    if edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    }
    let path = resolve(shown, &cx.cwd);
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    access(&path, libc::R_OK | libc::W_OK).map_err(|e| {
        let code = errno(&e).map_or("UNKNOWN", |c| c.0);
        format!("Could not edit file: {shown}. Error code: {code}.")
    })?;
    let raw = String::from_utf8_lossy(&read_bytes(&path).await?).into_owned();
    let (bom, content) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw.as_str()),
    };
    let lf = to_lf(content);
    let (new, replacements) = apply_edits(&lf, &edits, shown)?;
    let out = if lf == content {
        new
    } else {
        onto_original(content, &replacements)
    };
    if cx.cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    tokio::fs::write(&path, format!("{bom}{out}"))
        .await
        .map_err(|e| node_error(&e, "open", Some(&path)))?;
    Ok(format!(
        "Successfully replaced {} block(s) in {shown}.",
        edits.len()
    ))
}

fn text_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// Every line ending as `\n`, a lone `\r` included.
fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Pi's loose form of text: NFKC, trailing space off each line, and
/// typographic quotes, dashes and spaces made plain.
fn fuzzy(s: &str) -> String {
    let nfkc = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc().normalize(s);
    nfkc.split('\n')
        .map(|l| l.trim_end_matches(js_space))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

/// Where oldText is: exactly, or failing that in the loose form of both,
/// with the length of what matched and whether it took the loose form.
fn find(content: &str, old: &str) -> Option<(usize, usize, bool)> {
    if let Some(at) = content.find(old) {
        return Some((at, old.len(), false));
    }
    let want = fuzzy(old);
    fuzzy(content).find(&want).map(|at| (at, want.len(), true))
}

/// Pi counts copies in the loose form, with JavaScript's `split`, so an
/// oldText that loosens to nothing counts every UTF-16 unit.
fn occurrences(content: &str, old: &str) -> i64 {
    let (hay, want) = (fuzzy(content), fuzzy(old));
    if want.is_empty() {
        return hay.encode_utf16().count() as i64 - 1;
    }
    hay.matches(want.as_str()).count() as i64
}

#[derive(Debug)]
struct Replacement {
    at: usize,
    len: usize,
    index: usize,
    new: String,
}

/// Pi's `applyEditsToNormalizedContent`: every edit found in the original,
/// all in the loose form of the file if any one needed it, then widened to
/// whole lines so the lines no edit touched keep their bytes.
fn apply_edits(
    content: &str,
    edits: &[(String, String)],
    shown: &str,
) -> Result<(String, Vec<Replacement>), String> {
    let many = edits.len() > 1;
    let edits: Vec<(String, String)> = edits.iter().map(|(o, n)| (to_lf(o), to_lf(n))).collect();
    for (i, (old, _)) in edits.iter().enumerate() {
        if old.is_empty() {
            return Err(if many {
                format!("edits[{i}].oldText must not be empty in {shown}.")
            } else {
                format!("oldText must not be empty in {shown}.")
            });
        }
    }
    let loose = edits
        .iter()
        .any(|(o, _)| find(content, o).is_some_and(|f| f.2));
    let base = if loose {
        fuzzy(content)
    } else {
        content.to_string()
    };
    let mut matched = Vec::new();
    for (i, (old, new)) in edits.iter().enumerate() {
        let Some((at, len, _)) = find(&base, old) else {
            return Err(if many {
                format!(
                    "Could not find edits[{i}] in {shown}. The oldText must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find the exact text in {shown}. The old text must match exactly including all whitespace and newlines."
                )
            });
        };
        let n = occurrences(&base, old);
        if n > 1 {
            return Err(if many {
                format!(
                    "Found {n} occurrences of edits[{i}] in {shown}. Each oldText must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {n} occurrences of the text in {shown}. The text must be unique. Please provide more context to make it unique."
                )
            });
        }
        matched.push(Replacement {
            at,
            len,
            index: i,
            new: new.clone(),
        });
    }
    matched.sort_by_key(|r| r.at);
    for w in matched.windows(2) {
        if w[0].at + w[0].len > w[1].at {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {shown}. Merge them into one edit or target disjoint regions.",
                w[0].index, w[1].index
            ));
        }
    }
    let replacements = if loose {
        widen(content, &base, matched)?
    } else {
        matched
    };
    let new = replace(content, &replacements, 0);
    if new == content {
        return Err(if many {
            format!("No changes made to {shown}. The replacements produced identical content.")
        } else {
            format!(
                "No changes made to {shown}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        });
    }
    Ok((new, replacements))
}

/// Each replacement, back to front, `offset` being where `content` starts.
fn replace(content: &str, replacements: &[Replacement], offset: usize) -> String {
    let mut out = content.to_string();
    for r in replacements.iter().rev() {
        let at = r.at - offset;
        out.replace_range(at..at + r.len, &r.new);
    }
    out
}

/// Line spans as Pi splits them: each line with its newline, and a last
/// line without one if it has any text.
fn line_spans(s: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut at = 0;
    for line in s.split_inclusive('\n') {
        spans.push((at, at + line.len()));
        at += line.len();
    }
    spans
}

/// Replacements found in the loose form, as whole lines of the original:
/// the touched lines come out loose, the rest as they were.
fn widen(
    original: &str,
    base: &str,
    matched: Vec<Replacement>,
) -> Result<Vec<Replacement>, String> {
    let (orig, lines) = (line_spans(original), line_spans(base));
    if orig.len() != lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .into(),
        );
    }
    let outside = || "Replacement range is outside the base content.".to_string();
    let mut groups: Vec<(usize, usize, Vec<Replacement>)> = Vec::new();
    for r in matched {
        let start = lines
            .iter()
            .position(|&(s, e)| r.at >= s && r.at < e)
            .ok_or_else(outside)?;
        let mut end = start;
        while end < lines.len() && lines[end].1 < r.at + r.len {
            end += 1;
        }
        if end >= lines.len() {
            return Err(outside());
        }
        match groups.last_mut() {
            Some(g) if start < g.1 => {
                g.1 = g.1.max(end + 1);
                g.2.push(r);
            }
            _ => groups.push((start, end + 1, vec![r])),
        }
    }
    Ok(groups
        .into_iter()
        .map(|(start, end, reps)| {
            let (from, to) = (lines[start].0, lines[end - 1].1);
            Replacement {
                at: orig[start].0,
                len: orig[end - 1].1 - orig[start].0,
                index: reps[0].index,
                new: replace(&base[from..to], &reps, from),
            }
        })
        .collect())
}

/// Pi's `applyReplacementsToOriginal`: replacements found in the `\n` form
/// put into a file with `\r\n` endings, each newText taking the ending of
/// the line it lands on.
fn onto_original(original: &str, replacements: &[Replacement]) -> String {
    let crlfs: Vec<usize> = original.match_indices("\r\n").map(|(i, _)| i).collect();
    let mut seen = 0;
    let mut to_original = |offset: usize| {
        while seen < crlfs.len() && crlfs[seen] - seen < offset {
            seen += 1;
        }
        offset + seen
    };
    let mut out = String::with_capacity(original.len());
    let mut ends_with_cr = false;
    let mut push = |out: &mut String, part: &str| {
        if part.is_empty() {
            return;
        }
        if ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        ends_with_cr = part.ends_with('\r');
    };
    let mut pos = 0;
    for r in replacements {
        let start = to_original(r.at);
        push(&mut out, &original[pos..start]);
        let ending = line_ending_at(original, start);
        push(
            &mut out,
            &if ending == "\n" {
                r.new.clone()
            } else {
                r.new.replace('\n', ending)
            },
        );
        pos = to_original(r.at + r.len);
    }
    push(&mut out, &original[pos..]);
    out
}

fn line_ending_at(content: &str, offset: usize) -> &'static str {
    let lf = content[offset.min(content.len())..]
        .find('\n')
        .map(|i| i + offset)
        .or_else(|| content.rfind('\n'));
    match lf {
        None if content.contains('\r') => "\r",
        None => "\n",
        Some(i) if i > 0 && content.as_bytes()[i - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::cx;
    use std::fs;

    async fn call(tool: &dyn Tool, dir: &Path, input: Value) -> ToolResult {
        tool.call(cx(dir), input).await
    }

    #[test]
    fn validation_names_paths_as_pi_does() {
        let e = validate("edit", &EDIT_ARGS, json!({"edits": [{"newText": "x"}]})).unwrap_err();
        assert_eq!(
            e,
            "Validation failed for tool \"edit\":\n  - path: missing\n  - edits.0.oldText: missing\n\n\
             Received arguments:\n{\n  \"edits\": [\n    {\n      \"newText\": \"x\"\n    }\n  ]\n}"
        );
        let e = validate("edit", &EDIT_ARGS, json!({"edit_list": []})).unwrap_err();
        assert!(e.contains("  - path: missing\n  - edits: missing\n"), "{e}");
        let e = validate("read", &READ_ARGS, json!({"path": [1], "offset": "x"})).unwrap_err();
        assert!(
            e.contains(
                "  - path: expected string, got array\n  - offset: expected number, got string\n"
            ),
            "{e}"
        );
    }

    #[test]
    fn coercion_follows_pi() {
        let v = validate(
            "read",
            &READ_ARGS,
            json!({"path": 7, "offset": "3", "limit": null}),
        )
        .unwrap();
        assert_eq!(v, json!({"path": "7", "offset": 3.0}));
        let v = validate("write", &WRITE_ARGS, json!({"path": null, "content": true})).unwrap();
        assert_eq!(v, json!({"path": "null", "content": "true"}));
        let v = validate(
            "bash",
            &BASH_ARGS,
            json!({"command": "ls", "timeout": "12n"}),
        )
        .unwrap();
        assert_eq!(v["timeout"], 12.0);
        let v = validate(
            "bash",
            &BASH_ARGS,
            json!({"command": "ls", "timeout": " 0x10 "}),
        )
        .unwrap();
        assert_eq!(v["timeout"], 16.0);
        let v = check(
            &EDIT_ARGS,
            &json!({"path": "f", "edits": {"oldText": "a", "newText": 1}}),
        )
        .unwrap();
        assert_eq!(v["edits"], json!([{"oldText": "a", "newText": "1"}]));
        let e = validate("edit", &EDIT_ARGS, json!({"path": "f", "edits": null})).unwrap_err();
        assert!(e.contains("  - edits.0: expected object, got null"), "{e}");
    }

    #[test]
    fn numbers_print_as_javascript_does() {
        assert_eq!(js_num(1.0), "1");
        assert_eq!(js_num(2.5), "2.5");
        assert_eq!(js_num(1e21), "1e+21");
        assert_eq!(js_num(1.5e-7), "1.5e-7");
        assert_eq!(
            pretty(&Echo::Raw(&json!({"a": 1.0, "b": []}))),
            "{\n  \"a\": 1,\n  \"b\": []\n}"
        );
        assert_eq!(size(1280), "1.3KB", "toFixed rounds a tie up");
        assert_eq!(size(50 * 1024), "50.0KB");
    }

    #[test]
    fn prepare_takes_strings_objects_and_a_top_level_pair() {
        let p = prepare(json!({"path": "f", "edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"}));
        assert_eq!(p.args["edits"], json!([{"oldText": "a", "newText": "b"}]));
        let p = prepare(json!({"path": "f", "edits": "{\"oldText\":\"a\",\"newText\":\"b\"}"}));
        assert_eq!(p.args["edits"], json!([{"oldText": "a", "newText": "b"}]));
        let p = prepare(json!({"path": "f", "edits": {"oldText": "a", "newText": "b"}}));
        assert_eq!(p.args["edits"], json!([{"oldText": "a", "newText": "b"}]));
        let p = prepare(json!({"zed": 1, "oldText": "a", "newText": "b"}));
        assert_eq!(
            p.args,
            json!({"zed": 1, "edits": [{"oldText": "a", "newText": "b"}]})
        );
        assert_eq!(
            echo(&p),
            "{\n  \"zed\": 1,\n  \"edits\": [\n    {\n      \"oldText\": \"a\",\n      \"newText\": \"b\"\n    }\n  ]\n}"
        );
    }

    #[tokio::test]
    async fn edit_answers_in_pis_words() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f.py"), "a = 1\nb = 2\nb = 2\n").unwrap();
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "f.py", "edits": [{"oldText": "a = 1", "newText": "a = 3"}]}),
        )
        .await;
        assert_eq!(
            (r.ok, r.content.as_str()),
            (true, "Successfully replaced 1 block(s) in f.py.")
        );
        assert_eq!(r.effect, Effect::Changed);
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "f.py", "oldText": "zz", "newText": "y"}),
        )
        .await;
        assert_eq!(
            r.content,
            "Could not find the exact text in f.py. The old text must match exactly including all whitespace and newlines."
        );
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "f.py", "edits": [{"oldText": "b = 2", "newText": "c"}]}),
        )
        .await;
        assert_eq!(
            r.content,
            "Found 2 occurrences of the text in f.py. The text must be unique. Please provide more context to make it unique."
        );
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "f.py", "edits": [{"oldText": "", "newText": "c"}]}),
        )
        .await;
        assert_eq!(r.content, "oldText must not be empty in f.py.");
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "f.py", "edits": [{"oldText": "a = 3", "newText": "a = 3"}]}),
        )
        .await;
        assert!(r.content.starts_with(
            "No changes made to f.py. The replacement produced identical content. This"
        ));
        let two = json!({"path": "f.py", "edits": [{"oldText": "a = 3\nb", "newText": "x"}, {"oldText": "3\nb = 2\nb", "newText": "y"}]});
        let r = call(&PiEdit, d.path(), two).await;
        assert_eq!(
            r.content,
            "edits[0] and edits[1] overlap in f.py. Merge them into one edit or target disjoint regions."
        );
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "nope.py", "edits": [{"oldText": "a", "newText": "b"}]}),
        )
        .await;
        assert_eq!(
            r.content,
            "Could not edit file: nope.py. Error code: ENOENT."
        );
        let r = call(&PiEdit, d.path(), json!({"path": "f.py", "edits": []})).await;
        assert_eq!(
            r.content,
            "Edit tool input is invalid. edits must contain at least one replacement."
        );
        let r = call(&PiEdit, d.path(), json!({"path": "f.py", "edits": [{"oldText": "zz", "newText": "y"}, {"oldText": "a", "newText": "b"}]})).await;
        assert!(
            r.content
                .starts_with("Could not find edits[0] in f.py. The oldText must"),
            "{}",
            r.content
        );
    }

    #[test]
    fn loose_matching_is_pis() {
        let edits = |o: &str, n: &str| vec![(o.to_string(), n.to_string())];
        let (out, _) = apply_edits(
            "x = \u{FF11}  \ny = “q”\nz\n",
            &edits("y = \"q\"", "y = 2"),
            "f",
        )
        .unwrap();
        assert_eq!(
            out, "x = \u{FF11}  \ny = 2\nz\n",
            "untouched lines keep their bytes"
        );
        let e = apply_edits("a  \na\n", &edits("a\n", "b\n"), "f").unwrap_err();
        assert!(
            e.starts_with("Found 2 occurrences"),
            "duplicates counted loose: {e}"
        );
        let (out, _) = apply_edits("ﬁle\n", &edits("file", "doc"), "f").unwrap();
        assert_eq!(out, "doc\n", "NFKC folds the ligature");
    }

    #[test]
    fn crlf_and_lone_cr_files_keep_their_endings() {
        let r = vec![Replacement {
            at: 2,
            len: 1,
            index: 0,
            new: "x\ny".into(),
        }];
        assert_eq!(onto_original("a\r\nb\r\nc", &r), "a\r\nx\r\ny\r\nc");
        assert_eq!(to_lf("a\rb\r\nc"), "a\nb\nc");
    }

    #[tokio::test]
    async fn edit_keeps_crlf_and_bom() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("w"), "\u{feff}one\r\ntwo\r\n").unwrap();
        let r = call(
            &PiEdit,
            d.path(),
            json!({"path": "w", "edits": [{"oldText": "two\n", "newText": "2\n3\n"}]}),
        )
        .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(
            fs::read_to_string(d.path().join("w")).unwrap(),
            "\u{feff}one\r\n2\r\n3\r\n"
        );
    }

    #[tokio::test]
    async fn read_keeps_the_last_newline_and_counts_its_line() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f"), "1\n2\n3\n").unwrap();
        let r = call(&PiRead, d.path(), json!({"path": "f"})).await;
        assert_eq!(r.content, "1\n2\n3\n");
        let r = call(&PiRead, d.path(), json!({"path": "f", "limit": 1})).await;
        assert_eq!(
            r.content,
            "1\n\n[3 more lines in file. Use offset=2 to continue.]"
        );
        let r = call(&PiRead, d.path(), json!({"path": "f", "offset": 3})).await;
        assert_eq!(r.content, "3\n");
        let r = call(&PiRead, d.path(), json!({"path": "f", "offset": 9})).await;
        assert_eq!(r.content, "Offset 9 is beyond end of file (4 lines total)");
        let r = call(&PiRead, d.path(), json!({"path": "f", "limit": -1})).await;
        assert_eq!(
            r.content,
            "1\n2\n3\n\n[5 more lines in file. Use offset=0 to continue.]"
        );
        fs::write(d.path().join("e"), "").unwrap();
        assert_eq!(
            call(&PiRead, d.path(), json!({"path": "e"})).await.content,
            ""
        );
        let big: String = (1..=2500).map(|i| format!("{i}\n")).collect();
        fs::write(d.path().join("big"), big).unwrap();
        let r = call(&PiRead, d.path(), json!({"path": "big"})).await;
        assert!(
            r.content.ends_with(
                "\n2000\n\n[Showing lines 1-2000 of 2501. Use offset=2001 to continue.]"
            )
        );
        let r = call(&PiRead, d.path(), json!({"path": "gone"})).await;
        let abs = d.path().canonicalize().unwrap().join("gone");
        assert!(!r.ok);
        assert!(
            r.content
                == format!(
                    "ENOENT: no such file or directory, access '{}'",
                    d.path().join("gone").display()
                )
                || r.content
                    == format!(
                        "ENOENT: no such file or directory, access '{}'",
                        abs.display()
                    ),
            "{}",
            r.content
        );
        fs::create_dir(d.path().join("sub")).unwrap();
        let r = call(&PiRead, d.path(), json!({"path": "sub"})).await;
        assert_eq!(r.content, "EISDIR: illegal operation on a directory, read");
    }

    #[tokio::test]
    async fn images_are_what_their_first_bytes_say() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("notes.png"), "just text\n").unwrap();
        let r = call(&PiRead, d.path(), json!({"path": "notes.png"})).await;
        assert_eq!((r.ok, r.content.as_str()), (true, "just text\n"));
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend([0; 17]);
        fs::write(d.path().join("shot"), &png).unwrap();
        let r = call(&PiRead, d.path(), json!({"path": "shot"})).await;
        assert!(
            !r.ok && r.content.starts_with("shot is an image"),
            "{}",
            r.content
        );
        let mut apng = png.clone();
        apng.extend(b"\0\0\0\x08acTL");
        assert!(!is_image(&apng), "Pi reads an animated PNG as text");
        assert!(is_image(b"GIF89a") && is_image(b"RIFF\0\0\0\0WEBP"));
        assert!(is_image(b"\xff\xd8\xff") && !is_image(b"\xff\xd8\xff\xf7"));
        let mut bmp = b"BM".to_vec();
        for v in [0u32, 0, 54, 40, 1, 1] {
            bmp.extend(v.to_le_bytes());
        }
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        assert!(is_image(&bmp));
        bmp[28] = 3;
        assert!(!is_image(&bmp), "3 bits a pixel isn't a BMP Pi knows");
    }

    #[tokio::test]
    async fn write_says_only_where() {
        let d = tempfile::tempdir().unwrap();
        let r = call(
            &PiWrite,
            d.path(),
            json!({"path": "a/b.txt", "content": "hi"}),
        )
        .await;
        assert_eq!(
            (r.ok, r.content.as_str()),
            (true, "Successfully wrote to a/b.txt")
        );
        assert_eq!(fs::read_to_string(d.path().join("a/b.txt")).unwrap(), "hi");
        let r = call(&PiWrite, d.path(), json!({"path": "a/b.txt"})).await;
        assert!(r.content.contains("  - content: missing"), "{}", r.content);
    }

    #[test]
    fn paths_resolve_as_node_does() {
        let cwd = Path::new("/w/x");
        assert_eq!(resolve("@a/../b/./c/", cwd), PathBuf::from("/w/x/b/c"));
        assert_eq!(resolve("/a//b/..", cwd), PathBuf::from("/a"));
        assert_eq!(resolve(" a", cwd), PathBuf::from("/w/x/ a"), "no trim");
        assert_eq!(resolve("a\u{A0}b", cwd), PathBuf::from("/w/x/a b"));
        assert_eq!(resolve("file:///t/a%20b", cwd), PathBuf::from("/t/a b"));
    }
}
