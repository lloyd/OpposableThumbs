//! The real network, for live runs.

use async_trait::async_trait;

use crate::connect::{HttpRequest, HttpResponse, Net};

/// reqwest with redirects off, since `Connect` checks every hop itself.
pub struct RealNet(reqwest::Client);

impl RealNet {
    pub fn new() -> Result<RealNet, String> {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map(RealNet)
            .map_err(|e| e.to_string())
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
        if let Some(body) = &req.body {
            b = b.body(body.clone());
        }
        let resp = b.send().await.map_err(|e| e.without_url().to_string())?;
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
}
