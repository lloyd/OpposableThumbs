//! Networks for tests and for recording.  `FakeNet` answers from fixtures
//! with no network at all.  `Recorder` wraps any network and keeps what it
//! saw as fixtures, with secrets and private headers redacted, so recordings
//! of a real account can be saved (outside the tree, rule 19) and replayed.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::connect::{HttpRequest, HttpResponse, Net, REDACTED, redact};

/// Request headers a fixture never keeps.
const PRIVATE: [&str; 3] = ["authorization", "cookie", "proxy-authorization"];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Fixture {
    pub request: HttpRequest,
    pub response: HttpResponse,
}

/// Answers each request with the first fixture of the same method and url
/// (and body, when the fixture has one).
pub struct FakeNet {
    pub fixtures: Vec<Fixture>,
}

impl FakeNet {
    pub fn new(fixtures: Vec<Fixture>) -> FakeNet {
        FakeNet { fixtures }
    }

    pub fn from_json(text: &str) -> Result<FakeNet, String> {
        serde_json::from_str(text)
            .map(FakeNet::new)
            .map_err(|e| format!("fixtures: {e}"))
    }
}

#[async_trait]
impl Net for FakeNet {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        self.fixtures
            .iter()
            .find(|f| {
                f.request.method == req.method
                    && f.request.url == req.url
                    && (f.request.body.is_none() || f.request.body == req.body)
            })
            .map(|f| f.response.clone())
            .ok_or_else(|| format!("no fixture for {} {}", req.method, req.url))
    }
}

/// Keeps every round trip through `inner` as a fixture.
pub struct Recorder {
    pub inner: Arc<dyn Net>,
    pub secrets: Vec<String>,
    pub seen: Mutex<Vec<Fixture>>,
}

impl Recorder {
    pub fn new(inner: Arc<dyn Net>, secrets: Vec<String>) -> Recorder {
        Recorder {
            inner,
            secrets,
            seen: Mutex::new(Vec::new()),
        }
    }

    pub fn fixtures(&self) -> Vec<Fixture> {
        self.seen.lock().unwrap().clone()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(&self.fixtures()).unwrap_or_default()
    }
}

#[async_trait]
impl Net for Recorder {
    async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let resp = self.inner.send(req).await?;
        let r = |s: &str| redact(s, &self.secrets);
        let request = HttpRequest {
            method: req.method.clone(),
            url: r(&req.url),
            headers: req
                .headers
                .iter()
                .map(|(k, v)| {
                    let private = PRIVATE.iter().any(|p| k.eq_ignore_ascii_case(p));
                    (k.clone(), if private { REDACTED.to_string() } else { r(v) })
                })
                .collect(),
            body: req.body.as_deref().map(r),
        };
        let response = HttpResponse {
            status: resp.status,
            headers: resp
                .headers
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("set-cookie"))
                .map(|(k, v)| (k.clone(), r(v)))
                .collect(),
            body: r(&resp.body),
        };
        self.seen
            .lock()
            .unwrap()
            .push(Fixture { request, response });
        Ok(resp)
    }
}
