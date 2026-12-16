//! The real network and programs, for live runs.

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;

use crate::connect::{Exit, HttpRequest, HttpResponse, Net};

/// Cap each stream returned to Lantern so a noisy command stays well inside
/// the VM's memory budget.
const MAX_CLI_OUTPUT: usize = 4 << 20;

fn cap_utf8(bytes: &[u8]) -> String {
    if bytes.len() <= MAX_CLI_OUTPUT {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let head = String::from_utf8_lossy(&bytes[..MAX_CLI_OUTPUT]);
    format!("{head}\n... [truncated, {} bytes total]", bytes.len())
}

/// The header a response gets when its body is base64 of bytes that
/// weren't text.
pub const BINARY: (&str, &str) = ("x-thumbs-body", "base64");

/// Whether a body of this content type is bytes, not text.
fn is_binary(ct: &str) -> bool {
    let t = ct.split(';').next().unwrap_or("").trim();
    (["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|p| t.starts_with(p))
        && !t.contains("svg"))
        || matches!(
            t,
            "application/octet-stream" | "application/pdf" | "application/zip"
        )
}

/// reqwest with redirects off, since `Connect` checks every hop itself, and
/// the programs the node's config allows.
pub struct RealNet(reqwest::Client, Vec<String>, crate::connect::Writes);

impl RealNet {
    pub fn new() -> Result<RealNet, String> {
        let mut b = reqwest::Client::builder();
        // A proxy that re-signs TLS, as corporate ones do, names its CA here;
        // the built-in roots still apply.
        if let Some(path) = std::env::var_os("SSL_CERT_FILE")
            && let Ok(pem) = std::fs::read(&path)
        {
            for cert in reqwest::Certificate::from_pem_bundle(&pem).unwrap_or_default() {
                b = b.add_root_certificate(cert);
            }
        }
        b.redirect(reqwest::redirect::Policy::none())
            // GitHub refuses a request with no User-Agent, and others log it.
            .user_agent(concat!("opposablethumbs/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map(|c| RealNet(c, Vec::new(), Default::default()))
            .map_err(|e| e.to_string())
    }

    /// Allows these programs to run, each a name or a path.  A path allows
    /// its file name too, so a manifest says `git` and the node runs the
    /// `/usr/bin/git` its config names, whatever the PATH.
    pub fn programs(mut self, programs: Vec<String>) -> RealNet {
        self.1 = programs;
        self
    }

    /// What to do when a script makes a write; asking, unless told.
    pub fn writes(mut self, writes: crate::connect::Writes) -> RealNet {
        self.2 = writes;
        self
    }
}

#[async_trait]
impl Net for RealNet {
    fn writes(&self) -> crate::connect::Writes {
        self.2
    }
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let method =
            reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|e| e.to_string())?;
        let mut b = self.0.request(method, &req.url);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        match &req.body {
            Some(body) => b = b.body(body.clone()),
            // A POST with no body still says so: some servers and proxies
            // wait for one, or answer oddly, without a Content-Length.
            None if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") => {
                b = b.body(String::new())
            }
            None => {}
        }
        let resp = b.send().await.map_err(|e| {
            // reqwest's own message is "error sending request"; why is in
            // its sources.
            let e = e.without_url();
            let mut msg = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                msg.push_str(&format!(": {s}"));
                src = s.source();
            }
            msg
        })?;
        let status = resp.status().as_u16();
        let mut headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        // Text decodes by its charset as ever; an image, a font or a file
        // would be mangled as a string, so it comes base64 and says so.
        let ct = headers
            .iter()
            .find(|(k, _)| k == "content-type")
            .map(|(_, v)| v.to_ascii_lowercase())
            .unwrap_or_default();
        let body = if is_binary(&ct) {
            use base64::Engine;
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| e.without_url().to_string())?;
            headers.push((BINARY.0.into(), BINARY.1.into()));
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        } else {
            resp.text().await.map_err(|e| e.without_url().to_string())?
        };
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    async fn run(&self, argv: &[String]) -> Result<Exit, String> {
        self.run_stdin(argv, None).await
    }

    async fn run_stdin(&self, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        let name = argv.first().ok_or("an empty command")?;
        let Some(program) = self
            .1
            .iter()
            .find(|p| *p == name || Path::new(p).file_name().is_some_and(|f| f == name.as_str()))
        else {
            return Err(format!(
                "{name} can't run: it isn't in `programs` in the node's config"
            ));
        };
        // A cancelled run drops this future, which kills the program.
        let out = match stdin {
            None => tokio::process::Command::new(program)
                .args(&argv[1..])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|e| format!("could not start {name}: {e}"))?,
            Some(bytes) => {
                let mut child = tokio::process::Command::new(program)
                    .args(&argv[1..])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| format!("could not start {name}: {e}"))?;
                // Write stdin alongside draining stdout and stderr so a large
                // payload cannot fill both pipe buffers and deadlock the child.
                let stdin_pipe = child.stdin.take();
                let write_stdin = async move {
                    if let Some(mut pipe) = stdin_pipe {
                        let _ = pipe.write_all(bytes).await;
                    }
                };
                let ((), out) = tokio::join!(write_stdin, child.wait_with_output());
                out.map_err(|e| format!("could not wait for {name}: {e}"))?
            }
        };
        Ok(Exit {
            code: out.status.code().unwrap_or(-1),
            stdout: cap_utf8(&out.stdout),
            stderr: cap_utf8(&out.stderr),
        })
    }
}
