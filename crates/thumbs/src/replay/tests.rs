//! A replay end to end on a trace written here, with a fake model.

use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;
use thumbs_core::{ChatMessage, Role, ToolCall, Usage};

use super::*;

struct Fake {
    seen: Mutex<Vec<ChatRequest>>,
    reply: ToolCall,
}

#[async_trait]
impl Model for Fake {
    fn name(&self) -> String {
        "fake".into()
    }
    async fn complete(
        &self,
        req: &ChatRequest,
        _: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        self.seen.lock().unwrap().push(req.clone());
        Ok(reply(vec![self.reply.clone()]))
    }
}

fn reply(tool_calls: Vec<ToolCall>) -> ChatResponse {
    ChatResponse {
        text: String::new(),
        tool_calls,
        usage: Usage {
            prompt: 100,
            completion: 7,
            cached: 0,
        },
        finish: "tool_calls".into(),
        ttft_ms: 1,
        reasoning: String::new(),
    }
}

fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.to_string(),
    }
}

/// Writes a trace of session `S`, which ran in `/orig/w`: a read of a.py,
/// an edit to it, a shell command that wrote a file, then a write.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let f = Fixture { root };
        std::fs::create_dir_all(f.traces().join("blobs")).unwrap();
        std::fs::create_dir_all(f.stubs().join("S")).unwrap();
        std::fs::write(f.stubs().join("S/a.py"), "x = 1\n").unwrap();
        std::fs::write(f.path("empty.toml"), "").unwrap();
        std::fs::write(f.path("lines.toml"), "[builtins]\nedit = \"lines\"\n").unwrap();
        f.write_trace();
        f
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.path().join(p)
    }
    fn traces(&self) -> PathBuf {
        self.path("traces")
    }
    fn stubs(&self) -> PathBuf {
        self.path("stubs")
    }

    fn blob(&self, v: &impl Serialize) -> String {
        self.raw(&serde_json::to_string(v).unwrap())
    }

    fn raw(&self, text: &str) -> String {
        let hex = thumbs_core::trace::sha256_hex(text.as_bytes());
        std::fs::write(self.traces().join("blobs").join(&hex), text).unwrap();
        format!("blob:{hex}")
    }

    fn write_trace(&self) {
        let sys = ChatMessage::new(Role::System, "recorded prompt");
        let user = ChatMessage::new(Role::User, "fix a.py");
        let read = call("c1", "read", json!({"path": "a.py"}));
        let edit = call(
            "c2",
            "edit",
            json!({"path": "/orig/w/a.py", "edits": [{"oldText": "x = 1", "newText": "x = 2"}]}),
        );
        let bash = call("c3", "bash", json!({"command": "echo y > b.py"}));
        let write = call("c4", "write", json!({"path": "a.py", "content": "x = 4\n"}));
        let mut asked = ChatMessage::new(Role::Assistant, "");
        asked.tool_calls = vec![read.clone()];
        let mut answer = ChatMessage::new(Role::Tool, "x = 1");
        answer.tool_call_id = Some("c1".into());
        let req1 = ChatRequest {
            messages: vec![sys.clone(), user.clone()],
            tools: vec![],
        };
        let req2 = ChatRequest {
            messages: vec![sys, user, asked, answer],
            tools: vec![],
        };
        let mut lines = vec![json!({"seq": 1, "parent": null, "s": "S",
            "at": "2026-12-05T00:00:00.000Z", "kind": "session.opened", "cwd": "/orig/w",
            "model": "m", "prompt_hash": "p", "tools_hash": "t", "config": {}})];
        let mut seq = 1;
        let mut ev = |parent: Option<u64>, body: Value| {
            seq += 1;
            let mut e =
                json!({"seq": seq, "parent": parent, "s": "S", "at": "2026-12-05T00:00:01.000Z"});
            e.as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            lines.push(e);
            seq
        };
        let turn = ev(None, json!({"kind": "turn.started"}));
        let steps = [
            (&read, "x = 1", req1.clone()),
            (&edit, "ok", req2.clone()),
            (&bash, "", req2.clone()),
            (&write, "ok", req2),
        ];
        let mut parent = turn;
        for (c, out, req) in steps {
            let m = ev(
                Some(parent),
                json!({"kind": "model.called", "model": "m",
                "req": self.blob(&req), "resp": self.blob(&reply(vec![c.clone()])),
                "tokens_in": 50, "tokens_out": 9, "ms": 3, "finish": "tool_calls"}),
            );
            let input: Value = serde_json::from_str(&c.arguments).unwrap();
            let t = ev(
                Some(m),
                json!({"kind": "tool.called", "call_id": c.id, "tool": c.name,
                "version": 1, "args": "", "input": self.blob(&input)}),
            );
            parent = ev(
                Some(t),
                json!({"kind": "tool.returned", "call_id": c.id, "tool": c.name,
                "ok": true, "ms": 1, "preview": "", "output": self.raw(out), "bytes": 1}),
            );
        }
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(self.traces().join("S.jsonl"), text.join("\n") + "\n").unwrap();
    }

    fn flags(&self) -> ConfigFlags {
        ConfigFlags {
            config: Some(self.path("empty.toml")),
            profile: None,
            trace_dir: Some(self.traces()),
        }
    }

    fn select(&self, first_change_only: bool) -> Select {
        Select {
            tool: FILE_TOOLS.map(String::from).to_vec(),
            first_change_only,
            pure_only: false,
            session: None,
            point: vec![],
            limit: None,
        }
    }
}

#[test]
fn points_are_file_changes_with_what_came_before() {
    let f = Fixture::new();
    let found = select(&f.traces(), &f.select(false));
    let ps = &found[0].1;
    assert_eq!(ps.len(), 2);
    assert_eq!((ps[0].id.as_str(), ps[0].tool.as_str()), ("S-6", "edit"));
    assert_eq!(ps[0].path, "/orig/w/a.py");
    assert_eq!((ps[0].earlier_changes, ps[0].attempt), (0, 1));
    assert!(ps[0].impure.is_empty());
    assert_eq!(ps[0].recorded_ok, Some(true));
    assert_eq!(
        (
            ps[1].tool.as_str(),
            ps[1].earlier_changes,
            ps[1].earlier_calls
        ),
        ("write", 1, 1)
    );
    assert_eq!(ps[1].impure, ["echo y > b.py"]);
    assert_eq!(select(&f.traces(), &f.select(true))[0].1.len(), 1);
}

#[tokio::test]
async fn a_run_rebuilds_files_reshapes_the_request_and_scores_the_call() {
    let f = Fixture::new();
    let fake = Arc::new(Fake {
        seen: Mutex::new(Vec::new()),
        reply: call(
            "r1",
            "edit_lines",
            json!({"path": "a.py", "start": 1, "end": 1, "newText": "x = 3"}),
        ),
    });
    let out = f.path("out");
    let args = RunArgs {
        select: f.select(false),
        stub_root: f.stubs(),
        design: vec![f.path("lines.toml")],
        samples: 2,
        out: out.clone(),
        jobs: 2,
        temperature: None,
        dry_run: false,
        model: ModelFlags::default(),
    };
    run(&f.flags(), args, Some(fake.clone())).await.unwrap();
    let read = |p: &str| std::fs::read_to_string(out.join(p)).unwrap();
    assert_eq!(read("S-6/base/a.py"), "x = 1\n");
    assert_eq!(
        read("S-12/base/a.py"),
        "x = 2\n",
        "the earlier edit is replayed"
    );
    assert!(!out.join("S-12/base/b.py").exists());
    assert_eq!(read("S-6/recorded/a.py"), "x = 2\n");
    assert_eq!(read("S-6/lines-1/a.py"), "x = 3\n");
    assert_eq!(read("S-12/lines-2/a.py"), "x = 3\n");
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    let req = &seen[0];
    assert!(
        req.messages[0]
            .content
            .contains("Current working directory: /orig/w")
    );
    assert_eq!(
        req.messages[3].content, "1|x = 1",
        "reads are shown as the design shows them"
    );
    let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tools, ["bash", "edit_lines", "read", "write"]);
    let rows: Vec<Value> = read("results.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 6);
    let recorded: Vec<&Value> = rows.iter().filter(|r| r["design"] == "recorded").collect();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["applied"], true);
    assert_eq!(recorded[0]["tokens_out"], 9);
    let s12 = rows
        .iter()
        .find(|r| r["point"] == "S-12" && r["design"] == "lines")
        .unwrap();
    assert_eq!(s12["impure"], true);
    assert_eq!(s12["first_change"], false);
    assert_eq!(s12["args_valid"], true);
    assert_eq!(s12["applied"], true);
    assert_eq!(s12["tokens_out"], 7);
    assert!(out.join("S-6/lines.request.json").exists());
    assert!(out.join("S-6/lines-1.json").exists());
}

#[tokio::test]
async fn a_dry_run_writes_requests_and_calls_nothing() {
    let f = Fixture::new();
    let out = f.path("dry");
    let args = RunArgs {
        select: f.select(true),
        stub_root: f.stubs(),
        design: vec![f.path("lines.toml"), f.path("empty.toml")],
        samples: 1,
        out: out.clone(),
        jobs: 1,
        temperature: None,
        dry_run: true,
        model: ModelFlags::default(),
    };
    run(&f.flags(), args, None).await.unwrap();
    let req: ChatRequest =
        serde_json::from_str(&std::fs::read_to_string(out.join("S-6/empty.request.json")).unwrap())
            .unwrap();
    assert_eq!(
        req.messages[3].content, "x = 1",
        "the plain read stays as recorded"
    );
    assert!(req.tools.iter().any(|t| t.name == "edit"));
    assert_eq!(
        std::fs::read_to_string(out.join("results.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}
