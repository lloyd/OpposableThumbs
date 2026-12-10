//! The real network and programs, for live runs.

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;

use crate::connect::{Exit, HttpRequest, HttpResponse, Net};

/// reqwest with redirects off, since `Connect` checks every hop itself, and
/// the programs the node's config allows.
pub struct RealNet(reqwest::Client, Vec<String>);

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
            .map(|c| RealNet(c, Vec::new()))
            .map_err(|e| e.to_string())
    }

    /// Allows these programs to run, each a name or a path.  A path allows
    /// its file name too, so a manifest says `git` and the node runs the
    /// `/usr/bin/git` its config names, whatever the PATH.
    pub fn programs(mut self, programs: Vec<String>) -> RealNet {
        self.1 = programs;
        self
    }
}

#[async_trait]
impl Net for RealNet {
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
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = resp.text().await.map_err(|e| e.without_url().to_string())?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    async fn run(&self, argv: &[String]) -> Result<Exit, String> {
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
        let out = tokio::process::Command::new(program)
            .args(&argv[1..])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("could not start {name}: {e}"))?;
        Ok(Exit {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}
