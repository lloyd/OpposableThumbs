//! `api_map` on a capture the extension recorded, outside the node:
//! `apimap NAME URL [check]`.  Writes to a folder of its own, given as
//! `OT_ADAPTERS`, and refuses to send anything but a read.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Host, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::connect::{HttpRequest, HttpResponse, Net};
use tokio_util::sync::CancellationToken;

struct Quiet;

#[async_trait]
impl Host for Quiet {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, kind: EventKind) -> Seq {
        eprintln!("{}", serde_json::to_string(&kind).unwrap_or_default());
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        n: &str,
        _: &str,
        _: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        Ok(n.into())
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
        std::env::temp_dir()
    }
}

/// Reads only: a GET, or a GraphQL query.  Every request is logged.
struct Reads {
    net: Arc<dyn Net>,
    sent: Mutex<Vec<String>>,
}

#[async_trait]
impl Net for Reads {
    async fn send(&self, r: &HttpRequest) -> Result<HttpResponse, String> {
        let body = r.body.as_deref().unwrap_or("");
        let query = serde_json::from_str::<Json>(body)
            .ok()
            .and_then(|b| b["query"].as_str().map(|q| q.trim_start().to_string()))
            .is_some_and(|q| q.starts_with("query") || q.starts_with('{'));
        let ok = r.method == "GET" || r.method == "POST" && r.url.contains("graphql") && query;
        let signed = r.headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("authorization")
                || v.len() > 40 && k.eq_ignore_ascii_case("cookie")
        });
        let line = format!(
            "{}{} {} {}",
            if signed { "signed " } else { "" },
            if ok { "sent" } else { "REFUSED" },
            r.method,
            r.url.split('?').next().unwrap_or("")
        );
        eprintln!("{line}");
        self.sent.lock().unwrap().push(line);
        if !ok {
            return Err("only reads are sent here".into());
        }
        self.net.send(r).await
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let home = PathBuf::from(std::env::var("HOME").map_err(|e| e.to_string())?).join(".thumbs");
    let dir = PathBuf::from(std::env::var("OT_ADAPTERS").map_err(|_| "set OT_ADAPTERS")?);
    let net = Arc::new(Reads {
        net: Arc::new(thumbs_script::net::RealNet::new()?),
        sent: Mutex::new(vec![]),
    });
    let learn = thumbs_script::learn::Learn {
        adapters: Default::default(),
        dir,
        captures: Arc::new(thumbs_script::capture::Store::new(home.join("captures"))),
        vault: Arc::new(thumbs_script::sealed::SealedVault::obfuscated(
            home.join("vault-dev.sealed"),
        )),
        net: net.clone(),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    let all = thumbs_script::learn::tools(Arc::new(learn));
    let map = all
        .iter()
        .find(|t| t.spec().name == "api_map")
        .ok_or("no api_map")?;
    let cx = ToolCx {
        session: "main".into(),
        cwd: "/tmp".into(),
        call_seq: 1,
        host: Arc::new(Quiet),
        cancel: CancellationToken::new(),
    };
    let r = map
        .call(
            cx,
            json!({"name": a[0], "url": a[1], "check": a.get(2).is_some_and(|c| c == "check")}),
        )
        .await;
    println!("{r:?}");
    Ok(())
}
