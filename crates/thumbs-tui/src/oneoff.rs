//! `thumbs -p`: one job through the node, then out, after `claude -p`.  The
//! session opens on the shared node like any other, so it reuses warm tools
//! and shows up in `/resume`, and its answer goes to stdout.

use std::io::Write;

use anyhow::bail;
use serde_json::{Value, json};
use thumbs_proto::{ClientMsg, EventKind, ServerMsg};
use tokio::sync::mpsc::unbounded_channel;

use crate::Options;
use crate::app::NetEvent;
use crate::net;

/// How the answer is printed, as `claude -p --output-format` names them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    /// The final answer alone.
    Text,
    /// One JSON object with the answer and its numbers.
    Json,
    /// Every event of the turn, one JSON object a line.
    StreamJson,
}

/// What a run came to.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub session: String,
    pub text: String,
}

/// Runs `o.prompt` in a session and prints what it came to on `out`.
pub async fn run(o: Options, format: Format, out: &mut dyn Write) -> anyhow::Result<Outcome> {
    let Some(prompt) = o.prompt.clone().filter(|p| !p.trim().is_empty()) else {
        bail!("nothing to do: give a prompt, or pipe one in");
    };
    let (out_tx, out_rx) = unbounded_channel();
    let (tx, mut rx) = unbounded_channel();
    tokio::spawn(net::run(
        o.url.clone(),
        Some(o.open()),
        String::new(),
        false,
        out_rx,
        tx,
    ));
    let mut session = String::new();
    let mut model = String::new();
    let mut said: Option<u64> = None;
    let mut last = String::new();
    let mut errors: Vec<String> = Vec::new();
    while let Some(ev) = rx.recv().await {
        let msg = match ev {
            NetEvent::Msg(m) => m,
            NetEvent::Disconnected(why) => bail!("lost the node: {why}"),
            _ => continue,
        };
        match &msg {
            ServerMsg::Opened { session: s } if session.is_empty() => {
                session = s.id.clone();
                model = s.model.clone();
            }
            ServerMsg::Live {
                session: s, seq, ..
            } if *s == session && said.is_none() => {
                said = Some(*seq);
                let _ = out_tx.send(ClientMsg::Say {
                    session: session.clone(),
                    text: prompt.clone(),
                });
            }
            ServerMsg::Error { message } if said.is_none() => bail!("{message}"),
            ServerMsg::Error { message } => errors.push(message.clone()),
            ServerMsg::Event(e)
                if e.session == session && said.is_some_and(|s| e.seq > s || !e.kind.traced()) =>
            {
                if format == Format::StreamJson {
                    writeln!(out, "{}", serde_json::to_string(&msg)?)?;
                    out.flush()?;
                }
                match &e.kind {
                    EventKind::Message { role, text, .. } if role == "assistant" => {
                        last = text.clone();
                    }
                    EventKind::ModelCalled { model: m, .. } if !m.is_empty() => model = m.clone(),
                    EventKind::Error { message } => errors.push(message.clone()),
                    EventKind::TurnEnded {
                        reason,
                        ms,
                        steps,
                        tokens_in,
                        tokens_out,
                        cached,
                    } => {
                        let ok = reason == "done";
                        match format {
                            Format::Text => {
                                if !last.is_empty() {
                                    writeln!(out, "{}", last.trim_end())?;
                                }
                            }
                            Format::Json => {
                                let v = result(&ResultParts {
                                    ok,
                                    reason,
                                    text: &last,
                                    session: &session,
                                    model: &model,
                                    ms: *ms,
                                    steps: *steps,
                                    tokens: (*tokens_in, *tokens_out, *cached),
                                    errors: &errors,
                                });
                                writeln!(out, "{v}")?;
                            }
                            Format::StreamJson => {}
                        }
                        out.flush()?;
                        if !ok && format == Format::Text {
                            let why = errors.last().cloned().unwrap_or_else(|| reason.clone());
                            eprintln!("thumbs: the turn ended: {why}");
                        }
                        drop(out_tx);
                        return Ok(Outcome {
                            ok,
                            session,
                            text: last,
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    bail!("lost the node before the turn ended")
}

struct ResultParts<'a> {
    ok: bool,
    reason: &'a str,
    text: &'a str,
    session: &'a str,
    model: &'a str,
    ms: u64,
    steps: u32,
    tokens: (u64, u64, u64),
    errors: &'a [String],
}

/// The result in the fields `claude -p --output-format json` uses, where
/// thumbs has the number.
fn result(p: &ResultParts) -> Value {
    let (input, output, cached) = p.tokens;
    let mut v = json!({
        "type": "result",
        "subtype": if p.ok { "success" } else { "error_during_execution" },
        "is_error": !p.ok,
        "result": p.text,
        "session_id": p.session,
        "model": p.model,
        "duration_ms": p.ms,
        "num_turns": p.steps,
        "stop_reason": p.reason,
        "usage": {
            "input_tokens": input,
            "output_tokens": output,
            "cache_read_input_tokens": cached,
        },
    });
    if !p.errors.is_empty() {
        v["errors"] = json!(p.errors);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_json_result_uses_claudes_fields() {
        let v = result(&ResultParts {
            ok: true,
            reason: "done",
            text: "hi",
            session: "s1",
            model: "m",
            ms: 12,
            steps: 2,
            tokens: (100, 5, 40),
            errors: &[],
        });
        assert_eq!(v["type"], "result");
        assert_eq!(v["subtype"], "success");
        assert_eq!(v["is_error"], false);
        assert_eq!(v["result"], "hi");
        assert_eq!(v["session_id"], "s1");
        assert_eq!(v["usage"]["cache_read_input_tokens"], 40);
        assert!(v.get("errors").is_none());
    }
}
