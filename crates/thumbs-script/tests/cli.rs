//! Adapters whose operations run a program: the harness builds each argv
//! from the manifest and the options a script gives, runs only programs the
//! node allows, and traces every run.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Host, Tool, ToolCx, ToolResult};
use thumbs_proto::{BlobRef, EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::adapter::Adapter;
use thumbs_script::auth::MemVault;
use thumbs_script::connect::{Exit, HttpRequest, HttpResponse, Net, Writes};
use thumbs_script::fake::FakeNet;
use thumbs_script::net::RealNet;
use thumbs_script::tool::{Adapters, saved, tools};
use tokio_util::sync::CancellationToken;

const MANIFEST: &str = r#"
return {
  name = "club",
  description = "A made-up club's command-line tool",
  hosts = {},
  operations = {
    games = {
      command = {"club", "games", "list", "--json"},
      description = "A team's games",
      options = {
        team = {type = "string", required = true, description = "The team, such as u17"},
        limit = {type = "integer"},
        home_only = {type = "boolean"},
        fields = {type = "array", flag = "--columns"},
      },
    },
    roster = {command = {"club", "roster"}, options = {}},
  },
}
"#;

/// Answers every run with `stdout` and `stderr`, keeping each argv it was
/// asked to run.
struct Prog {
    argvs: Mutex<Vec<Vec<String>>>,
    stdout: String,
    stderr: String,
    code: i32,
}

impl Prog {
    fn new(stdout: &str, code: i32) -> Arc<Prog> {
        Prog::saying(stdout, if code == 0 { "" } else { "no such team" }, code)
    }

    fn saying(stdout: &str, stderr: &str, code: i32) -> Arc<Prog> {
        Arc::new(Prog {
            argvs: Mutex::new(Vec::new()),
            stdout: stdout.into(),
            stderr: stderr.into(),
            code,
        })
    }
}

#[async_trait]
impl Net for Prog {
    async fn send(&self, _: &HttpRequest) -> Result<HttpResponse, String> {
        Err("no network".into())
    }
    async fn run(&self, argv: &[String]) -> Result<Exit, String> {
        self.argvs.lock().unwrap().push(argv.to_vec());
        Ok(Exit {
            code: self.code,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        })
    }
}

fn write(dir: &Path, manifest: &str) {
    std::fs::write(dir.join("adapter.lua"), manifest).unwrap();
}

async fn load(net: Arc<dyn Net>) -> (tempfile::TempDir, Arc<Adapter>) {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), MANIFEST);
    let a = Adapter::load(d.path(), net, Arc::new(MemVault::default()))
        .await
        .unwrap();
    (d, Arc::new(a))
}

#[derive(Default)]
struct Rec {
    events: Mutex<Vec<EventKind>>,
    blobs: Mutex<Vec<String>>,
}

#[async_trait]
impl Host for Rec {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, kind: EventKind) -> Seq {
        let mut e = self.events.lock().unwrap();
        e.push(kind);
        e.len() as Seq
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        anyhow::bail!("no agents")
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        vec![]
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![]
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
    fn put_blob(&self, bytes: &[u8]) -> BlobRef {
        self.blobs
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(bytes).into());
        BlobRef::new()
    }
}

fn cx(host: Arc<Rec>) -> ToolCx {
    ToolCx {
        session: "s".into(),
        cwd: "/tmp".into(),
        call_seq: 7,
        host,
        cancel: CancellationToken::new(),
    }
}

fn tool(a: &Arc<Adapter>, name: &str) -> Arc<dyn Tool> {
    tools(Adapters::new([]))
        .into_iter()
        .chain(thumbs_script::tool::adapter_tools(a))
        .find(|t| t.spec().name == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

fn steps(host: &Rec) -> Vec<String> {
    host.events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|k| match k {
            EventKind::ScriptStep { what, text, .. } => Some(format!("{what}: {text}")),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_operation_runs_its_command_with_one_flag_per_option() {
    let prog = Prog::new(r#"{"games": ["vs Rovers"]}"#, 0);
    let (_d, a) = load(prog.clone()).await;
    let host = Arc::new(Rec::default());
    let r = tool(&a, "club_games")
        .call(
            cx(host.clone()),
            json!({"team": "u17 --evil", "limit": 3, "home_only": true, "fields": ["when", "where"]}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(v, json!({"code": 0, "body": {"games": ["vs Rovers"]}}));
    let argvs = prog.argvs.lock().unwrap();
    assert_eq!(
        argvs[0],
        [
            "club",
            "games",
            "list",
            "--json",
            "--columns=when,where",
            "--home-only",
            "--limit=3",
            "--team=u17 --evil",
        ],
        "a value stays inside its own flag"
    );
    let s = steps(&host);
    assert!(
        s[0].starts_with("cli: club games list --json --columns=when,where --home-only --limit=3 --team=u17 --evil -> 0"),
        "{s:?}"
    );
    assert!(host.blobs.lock().unwrap()[0].contains("vs Rovers"));
}

#[tokio::test]
async fn a_run_that_worked_still_says_what_it_put_on_stderr() {
    let prog = Prog::saying(
        r#"["vs Rovers"]"#,
        "showing 1 of 9; use --limit for more",
        0,
    );
    let (_d, a) = load(prog).await;
    let r = tool(&a, "club_games")
        .call(cx(Arc::new(Rec::default())), json!({"team": "u17"}))
        .await;
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(
        v,
        json!({"code": 0, "body": ["vs Rovers"], "stderr": "showing 1 of 9; use --limit for more"})
    );
}

#[tokio::test]
async fn options_the_manifest_does_not_name_are_refused_before_anything_runs() {
    let prog = Prog::new("{}", 0);
    let (_d, a) = load(prog.clone()).await;
    let games = tool(&a, "club_games");
    let r = games
        .call(
            cx(Arc::new(Rec::default())),
            json!({"team": "u17", "sandbox": "x"}),
        )
        .await;
    assert!(!r.ok);
    assert!(
        r.content
            .contains("no option sandbox; it takes fields, home_only, limit, team"),
        "{}",
        r.content
    );
    let r = games
        .call(cx(Arc::new(Rec::default())), json!({"limit": 2}))
        .await;
    assert!(!r.ok);
    assert!(r.content.contains("games: missing team"), "{}", r.content);
    assert!(prog.argvs.lock().unwrap().is_empty());
}

fn blank(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        input_schema: Json::Null,
        version: 1,
        source: String::new(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    }
}

/// A tool saved on the club adapter, loaded on `net`.
async fn saved_on(net: Arc<Prog>, name: &str, source: &str) -> (tempfile::TempDir, Arc<dyn Tool>) {
    let (d, _) = load(net.clone()).await;
    let set = Adapters::default();
    set.insert(
        Adapter::load(d.path(), net, Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let t = saved(&set, blank(name), "club", source.into()).unwrap();
    (d, t)
}

#[tokio::test]
async fn a_script_can_run_only_the_manifests_commands() {
    let prog = Prog::new("{}", 0);
    let (_d, t) = saved_on(
        prog.clone(),
        "club_escape",
        r#"return cli.run("rm", {rf = "/"})"#,
    )
    .await;
    let host = Arc::new(Rec::default());
    let r = t.call(cx(host.clone()), json!({})).await;
    assert!(!r.ok);
    assert!(
        r.content
            .contains("no command rm in the club adapter's manifest"),
        "{}",
        r.content
    );
    assert!(
        steps(&host)[0].starts_with("denied: RUN rm"),
        "{:?}",
        steps(&host)
    );
    assert!(prog.argvs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_saved_tool_calls_commands_as_ops_and_sees_failures() {
    let (_d, t) = saved_on(
        Prog::new("not json", 2),
        "club_first_game",
        "local r = ops.games{team = args.team} return {code = r.code, body = r.body, why = r.stderr}",
    )
    .await;
    let r = t
        .call(cx(Arc::new(Rec::default())), json!({"team": "u9"}))
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(
        v,
        json!({"code": 2, "body": "not json", "why": "no such team"})
    );
}

#[tokio::test]
async fn options_become_the_tools_input_schema() {
    let (_d, a) = load(Prog::new("{}", 0)).await;
    let s = tool(&a, "club_games").spec();
    assert_eq!(s.description, "A team's games");
    assert_eq!(s.chest.as_deref(), Some("club"));
    assert_eq!(s.input_schema["required"], json!(["team"]));
    assert_eq!(
        s.input_schema["properties"]["team"],
        json!({"type": "string", "description": "The team, such as u17"})
    );
    assert_eq!(
        s.input_schema["properties"]["fields"],
        json!({"type": "array", "items": {"type": "string"}})
    );
    assert_eq!(
        tool(&a, "club_roster").spec().description,
        "club roster on club"
    );
}

#[tokio::test]
async fn an_operation_is_a_call_or_a_run_not_both() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        r#"return {name = "x", hosts = {}, operations = {
            both = {path = "/a", command = {"club"}},
        }}"#,
    );
    let e = Adapter::load(d.path(), Prog::new("", 0), Arc::new(MemVault::default()))
        .await
        .err()
        .unwrap();
    assert!(
        e.contains("operation both needs a path or a command"),
        "{e}"
    );
}

#[tokio::test]
async fn a_node_runs_only_the_programs_its_config_names() {
    let fake = Arc::new(FakeNet::new(vec![]));
    let (_d, a) = load(fake).await;
    let r = tool(&a, "club_roster")
        .call(cx(Arc::new(Rec::default())), json!({}))
        .await;
    assert!(!r.ok);
    assert!(
        r.content.contains("this node runs no programs"),
        "{}",
        r.content
    );

    let real = Arc::new(RealNet::new().unwrap().programs(vec!["/bin/echo".into()]));
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        r#"return {name = "e", hosts = {}, operations = {
            say = {command = {"echo", "said"}, options = {word = {type = "string"}}},
            other = {command = {"club"}},
        }}"#,
    );
    let a = Arc::new(
        Adapter::load(d.path(), real, Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let r = tool(&a, "e_say")
        .call(cx(Arc::new(Rec::default())), json!({"word": "hi there"}))
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(v, json!({"code": 0, "body": "said --word=hi there\n"}));
    let r = tool(&a, "e_other")
        .call(cx(Arc::new(Rec::default())), json!({}))
        .await;
    assert!(!r.ok);
    assert!(
        r.content.contains("club can't run: it isn't in `programs`"),
        "{}",
        r.content
    );
}

#[tokio::test]
async fn known_secrets_never_leave_a_run() {
    let prog = Prog::new(r#"{"token": "s3cret-value"}"#, 0);
    let d = tempfile::tempdir().unwrap();
    write(d.path(), MANIFEST);
    let mut a = Adapter::load(d.path(), prog, Arc::new(MemVault::default()))
        .await
        .unwrap();
    a.connect.secrets = vec!["s3cret-value".into()];
    let a = Arc::new(a);
    let host = Arc::new(Rec::default());
    let r = tool(&a, "club_roster")
        .call(cx(host.clone()), json!({}))
        .await;
    assert!(r.ok, "{}", r.content);
    assert!(!r.content.contains("s3cret"), "{}", r.content);
    assert!(
        host.blobs
            .lock()
            .unwrap()
            .iter()
            .all(|b| !b.contains("s3cret"))
    );
}

#[tokio::test]
async fn run_names_a_few_connections_and_counts_many() {
    let mut all = Vec::new();
    for i in 0..40 {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            &format!(r#"return {{name = "c{i:02}", hosts = {{}}, operations = {{}}}}"#),
        );
        all.push(
            Adapter::load(d.path(), Prog::new("", 0), Arc::new(MemVault::default()))
                .await
                .unwrap(),
        );
    }
    let run = tools(Adapters::new(all))
        .into_iter()
        .find(|t| t.spec().name == "run")
        .unwrap()
        .spec();
    assert!(
        run.description.contains("(40 of them)"),
        "{}",
        run.description
    );
    assert!(run.input_schema["properties"]["connection"]["enum"].is_null());
}

#[tokio::test]
async fn a_tool_saved_on_top_goes_beside_its_adapter_wherever_it_was_loaded() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let dir = elsewhere.path().join("club");
    std::fs::create_dir(&dir).unwrap();
    write(&dir, MANIFEST);
    let prog = Prog::new(r#"{"games": ["vs Rovers"]}"#, 0);
    let adapters = Adapters::default();
    adapters.insert(
        Adapter::load(&dir, prog.clone(), Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let learn = thumbs_script::learn::Learn {
        adapters: adapters.clone(),
        dir: home.path().join("adapters"),
        captures: Arc::new(thumbs_script::capture::Store::new(
            home.path().join("captures"),
        )),
        vault: Arc::new(MemVault::default()),
        net: prog,
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let save = thumbs_script::learn::tools(Arc::new(learn))
        .into_iter()
        .find(|t| t.spec().name == "tool_save")
        .unwrap();
    let r = save
        .call(
            cx(Arc::new(Rec::default())),
            json!({
                "adapter": "club", "name": "first_game",
                "description": "A team's first game",
                "source": "return ops.games{team = args.team}.body.games[1]"
            }),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    assert!(dir.join("tools/first_game.lua").is_file());
    assert!(!home.path().join("adapters/club").exists());
    let t = tool(&adapters.get("club").unwrap(), "club_first_game");
    let r = t
        .call(cx(Arc::new(Rec::default())), json!({"team": "u17"}))
        .await;
    assert_eq!(r.content, "\"vs Rovers\"");
}

#[tokio::test]
async fn positional_repeat_and_rest_options_build_the_expected_argv() {
    let prog = Prog::new("{}", 0);
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        r#"return {name = "ops", hosts = {}, operations = {
            cp = {
                command = {"ctl", "fs", "cp"},
                options = {
                    src = {type = "string", required = true, positional = 1},
                    dst = {type = "string", required = true, positional = 2},
                    tag = {type = "array", repeated = true},
                    extra = {type = "array", rest = true},
                },
            },
            mark = {
                command = {"ctl", "read"},
                options = {
                    ids = {type = "array", required = true, positional = 1},
                },
            },
            remote_find = {
                command = {"ctl", "exec"},
                rest_prefix = {"/usr/bin/find", "-maxdepth", "2"},
                options = {
                    host = {type = "string", required = true},
                    args = {type = "array", rest = true},
                },
            },
        }}"#,
    );
    let a = Arc::new(
        Adapter::load(d.path(), prog.clone(), Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let r = tool(&a, "ops_cp")
        .call(
            cx(Arc::new(Rec::default())),
            json!({
                "src": "host1:/a",
                "dst": "/tmp/a",
                "tag": ["x", "y"],
                "extra": ["--delete", "-v"],
            }),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let r = tool(&a, "ops_mark")
        .call(cx(Arc::new(Rec::default())), json!({"ids": ["s1", "s2"]}))
        .await;
    assert!(r.ok, "{}", r.content);
    let r = tool(&a, "ops_remote_find")
        .call(
            cx(Arc::new(Rec::default())),
            json!({"host": "host1", "args": ["/var/log", "-name", "*.log"]}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let argvs = prog.argvs.lock().unwrap();
    assert_eq!(
        argvs[0],
        [
            "ctl", "fs", "cp", "--tag=x", "--tag=y", "host1:/a", "/tmp/a", "--", "--delete", "-v"
        ]
    );
    assert_eq!(argvs[1], ["ctl", "read", "s1", "s2"]);
    assert_eq!(
        argvs[2],
        [
            "ctl",
            "exec",
            "--host=host1",
            "--",
            "/usr/bin/find",
            "-maxdepth",
            "2",
            "/var/log",
            "-name",
            "*.log",
        ]
    );
}

#[tokio::test]
async fn stdin_option_pipes_text_into_a_real_program() {
    let real = Arc::new(RealNet::new().unwrap().programs(vec!["/bin/cat".into()]));
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        r#"return {name = "io", hosts = {}, operations = {
            pipe = {
                command = {"cat"},
                options = {
                    body = {type = "string", required = true, stdin = true},
                },
            },
        }}"#,
    );
    let a = Arc::new(
        Adapter::load(d.path(), real, Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    // Larger than an OS pipe buffer, so writing stdin and draining stdout must overlap.
    let big = "hello from stdin\n".repeat(16_000);
    let r = tool(&a, "io_pipe")
        .call(cx(Arc::new(Rec::default())), json!({"body": big}))
        .await;
    assert!(r.ok, "{}", r.content);
    let v: Json = serde_json::from_str(&r.content).unwrap();
    assert_eq!(v["code"], 0);
    assert_eq!(v["body"], big);
}

struct WriteProg {
    writes: Writes,
    argvs: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl Net for WriteProg {
    async fn send(&self, _: &HttpRequest) -> Result<HttpResponse, String> {
        Err("no network".into())
    }
    async fn run(&self, argv: &[String]) -> Result<Exit, String> {
        self.argvs.lock().unwrap().push(argv.to_vec());
        Ok(Exit {
            code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        })
    }
    fn writes(&self) -> Writes {
        self.writes
    }
}

struct AskHost {
    allow: bool,
    asked: Mutex<Vec<(String, String)>>,
    rec: Rec,
}

#[async_trait]
impl Host for AskHost {
    async fn invoke(&self, cx: &ToolCx, name: &str, args: Json) -> ToolResult {
        self.rec.invoke(cx, name, args).await
    }
    fn emit(&self, s: &SessionId, p: Option<Seq>, k: EventKind) -> Seq {
        self.rec.emit(s, p, k)
    }
    async fn spawn_agent(
        &self,
        s: &SessionId,
        n: &str,
        t: &str,
        b: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        self.rec.spawn_agent(s, n, t, b).await
    }
    async fn send(&self, s: &SessionId, t: &str, m: &str) -> anyhow::Result<()> {
        self.rec.send(s, t, m).await
    }
    async fn confirm(&self, _: &SessionId, connection: &str, what: &str) -> anyhow::Result<bool> {
        self.asked
            .lock()
            .unwrap()
            .push((connection.into(), what.into()));
        Ok(self.allow)
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        vec![]
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![]
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
    fn put_blob(&self, bytes: &[u8]) -> BlobRef {
        self.rec.put_blob(bytes)
    }
}

#[tokio::test]
async fn command_marked_write_honors_the_nodes_writes_policy() {
    let manifest = r#"return {name = "ctl", hosts = {}, operations = {
        list = {command = {"ctl", "list"}, options = {}},
        del = {command = {"ctl", "delete"}, write = true, options = {id = {type = "string", required = true}}},
    }}"#;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), manifest);

    // Deny blocks writes and still runs reads.
    let net = Arc::new(WriteProg {
        writes: Writes::Deny,
        argvs: Mutex::default(),
    });
    let a = Arc::new(
        Adapter::load(d.path(), net.clone(), Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let r = tool(&a, "ctl_list")
        .call(cx(Arc::new(Rec::default())), json!({}))
        .await;
    assert!(r.ok, "{}", r.content);
    let r = tool(&a, "ctl_del")
        .call(cx(Arc::new(Rec::default())), json!({"id": "abc"}))
        .await;
    assert!(!r.ok);
    assert!(r.content.contains("refuses writes"), "{}", r.content);
    assert_eq!(net.argvs.lock().unwrap().len(), 1);

    // Ask confirms with the watching client.
    let net = Arc::new(WriteProg {
        writes: Writes::Ask,
        argvs: Mutex::default(),
    });
    let a = Arc::new(
        Adapter::load(d.path(), net.clone(), Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let deny_host = Arc::new(AskHost {
        allow: false,
        asked: Mutex::default(),
        rec: Rec::default(),
    });
    let r = tool(&a, "ctl_del")
        .call(
            ToolCx {
                session: "s".into(),
                cwd: "/tmp".into(),
                call_seq: 1,
                host: deny_host.clone(),
                cancel: CancellationToken::new(),
            },
            json!({"id": "abc"}),
        )
        .await;
    assert!(!r.ok);
    assert!(r.content.contains("wasn't allowed"), "{}", r.content);
    assert_eq!(
        *deny_host.asked.lock().unwrap(),
        vec![("ctl".into(), "ctl delete --id=abc".into())]
    );
    assert!(net.argvs.lock().unwrap().is_empty());

    let allow_host = Arc::new(AskHost {
        allow: true,
        asked: Mutex::default(),
        rec: Rec::default(),
    });
    let r = tool(&a, "ctl_del")
        .call(
            ToolCx {
                session: "s".into(),
                cwd: "/tmp".into(),
                call_seq: 2,
                host: allow_host,
                cancel: CancellationToken::new(),
            },
            json!({"id": "abc"}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    assert_eq!(net.argvs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn operation_timeout_s_overrides_the_wall_budget() {
    let real = Arc::new(RealNet::new().unwrap().programs(vec!["/bin/sleep".into()]));
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        r#"return {name = "t", hosts = {}, operations = {
            nap = {
                command = {"sleep"},
                timeout_s = 1,
                options = {secs = {type = "string", required = true, positional = 1}},
            },
        }}"#,
    );
    let a = Arc::new(
        Adapter::load(d.path(), real, Arc::new(MemVault::default()))
            .await
            .unwrap(),
    );
    let r = tool(&a, "t_nap")
        .call(cx(Arc::new(Rec::default())), json!({"secs": "5"}))
        .await;
    assert!(!r.ok);
    assert!(r.content.contains("out of budget: wall"), "{}", r.content);
}
