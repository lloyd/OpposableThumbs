//! JSON-RPC 2.0 over newline-delimited streams, the framing MCP's stdio
//! transport uses.  One reader task owns the server's output and routes each
//! response to the request waiting on its id, so calls can overlap.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// How a client talks to one MCP server, whatever carries the bytes.
#[async_trait]
pub(crate) trait Transport: Send + Sync {
    fn next_id(&self) -> u64;
    async fn request(&self, id: u64, method: &str, params: Value) -> Result<Value>;
    async fn notify(&self, method: &str, params: Value) -> Result<()>;
    /// Told the protocol version once `initialize` settles it, for transports
    /// that must repeat it on every message.
    fn negotiated(&self, _protocol: &str) {}
}

/// Resolves, once the server's output has ended, to a sentence saying why,
/// such as its exit status and the tail of its stderr.
pub(crate) type Closed = Pin<Box<dyn Future<Output = String> + Send>>;

type Reply = std::result::Result<Value, String>;
type Pending = Arc<Mutex<HashMap<u64, (String, oneshot::Sender<Reply>)>>>;
type Writer = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

pub(crate) struct LineClient {
    name: String,
    writer: Writer,
    pending: Pending,
    dead: watch::Receiver<Option<String>>,
    next: AtomicU64,
    reader: JoinHandle<()>,
    /// Whatever keeps the server alive, such as the handle that kills a child
    /// process when dropped.
    _keep: Option<Box<dyn Any + Send + Sync>>,
}

impl LineClient {
    pub(crate) fn new<R, W>(
        name: &str,
        reader: R,
        writer: W,
        closed: Option<Closed>,
        keep: Option<Box<dyn Any + Send + Sync>>,
    ) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let pending: Pending = Arc::default();
        let (dead_tx, dead) = watch::channel(None);
        let reader = tokio::spawn(read_loop(
            name.to_string(),
            reader,
            writer.clone(),
            pending.clone(),
            dead_tx,
            closed,
        ));
        LineClient {
            name: name.to_string(),
            writer,
            pending,
            dead,
            next: AtomicU64::new(1),
            reader,
            _keep: keep,
        }
    }
}

impl Drop for LineClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Takes a request out of the pending map when its caller stops waiting, so a
/// cancelled call doesn't leave its slot behind.
struct Forget<'a>(&'a Pending, u64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

#[async_trait]
impl Transport for LineClient {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    async fn request(&self, id: u64, method: &str, params: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if let Some(why) = self.dead.borrow().clone() {
                bail!(why);
            }
            pending.insert(id, (method.to_string(), tx));
        }
        let _forget = Forget(&self.pending, id);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = write_line(&self.writer, &msg).await {
            // A broken pipe means the server died, and the reader is about to
            // say why in more useful words than the write error.
            let mut dead = self.dead.clone();
            if let Ok(Ok(why)) =
                tokio::time::timeout(Duration::from_secs(2), dead.wait_for(Option::is_some)).await
            {
                bail!(why.clone().unwrap_or_default());
            }
            bail!("MCP server '{}' stopped reading its input: {e}", self.name);
        }
        match rx.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(why)) => Err(anyhow!(why)),
            Err(_) => bail!("MCP server '{}' connection closed", self.name),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        if let Some(why) = self.dead.borrow().clone() {
            bail!(why);
        }
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        write_line(&self.writer, &msg).await?;
        Ok(())
    }
}

async fn write_line(writer: &Writer, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = writer.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

async fn read_loop<R: AsyncRead + Unpin>(
    name: String,
    reader: R,
    writer: Writer,
    pending: Pending,
    dead: watch::Sender<Option<String>>,
    closed: Option<Closed>,
) {
    let mut lines = BufReader::new(reader).lines();
    let mut read_error = None;
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => route(&name, &line, &writer, &pending),
            Ok(None) => break,
            Err(e) => {
                read_error = Some(e);
                break;
            }
        }
    }
    let why = match (closed, read_error) {
        (_, Some(e)) => format!("sent output that isn't text ({e})"),
        (Some(closed), None) => closed.await,
        (None, None) => "closed the connection".to_string(),
    };
    let why = format!("MCP server '{name}' {why}");
    dead.send_replace(Some(why.clone()));
    for (_, (_, tx)) in pending.lock().unwrap().drain() {
        let _ = tx.send(Err(why.clone()));
    }
}

fn route(name: &str, line: &str, writer: &Writer, pending: &Pending) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    // Servers sometimes print banners to stdout by mistake.  Skipping lines
    // that aren't JSON keeps such a server usable.
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let msgs = match msg {
        Value::Array(batch) => batch,
        one => vec![one],
    };
    for msg in msgs {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            if let Some(id) = msg.get("id") {
                answer_server(writer.clone(), id.clone(), method);
            }
            continue;
        }
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some((method, tx)) = pending.lock().unwrap().remove(&id) else {
            continue;
        };
        let _ = tx.send(response(name, &method, msg));
    }
}

/// Turns a JSON-RPC response into its result, or an error naming the server
/// and method so the model can tell what failed.
pub(crate) fn response(name: &str, method: &str, mut msg: Value) -> Reply {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let text = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no message");
        let data = err
            .get("data")
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        return Err(format!(
            "MCP server '{name}' rejected {method}: {text}{data} [code {code}]"
        ));
    }
    Ok(msg
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
}

/// The answer to a request the server sends us.  We offer no client
/// capabilities, so only `ping` gets a real answer.
pub(crate) fn server_request_reply(id: Value, method: &str) -> Value {
    match method {
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        _ => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("client does not support {method}")}})
        }
    }
}

fn answer_server(writer: Writer, id: Value, method: &str) {
    let reply = server_request_reply(id, method);
    // Replying on its own task keeps the reader draining stdout even if the
    // server is slow to read its stdin.
    tokio::spawn(async move {
        let _ = write_line(&writer, &reply).await;
    });
}
