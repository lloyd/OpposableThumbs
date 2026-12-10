//! Sites' icons, so a client can show which sites its tools reach.  The node
//! reads them through the `web` connector like any other public page (rule
//! 34), once per host, and keeps them under `~/.thumbs/icons`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use thumbs_proto::ServerMsg;
use thumbs_script::connect::{HttpRequest, Net};
use tokio::sync::mpsc::UnboundedSender;

/// (MIME type, base64), or none for a site without one the node could read.
type Found = Option<(String, String)>;

pub struct Icons {
    web: Arc<dyn Net>,
    dir: PathBuf,
    known: Mutex<HashMap<String, Found>>,
}

impl Icons {
    pub fn new(net: Arc<dyn Net>, dir: PathBuf) -> Arc<Icons> {
        Arc::new(Icons {
            web: Arc::new(thumbs_script::packed::Web(net)),
            dir,
            known: Mutex::new(HashMap::new()),
        })
    }

    /// Answers `icon` for `host`, from memory, disk, or the site.
    pub fn ask(self: &Arc<Self>, host: String, client: UnboundedSender<ServerMsg>) {
        let me = self.clone();
        tokio::spawn(async move {
            let found = me.get(&host).await;
            let (mime, data) = found.unwrap_or_default();
            let _ = client.send(ServerMsg::Icon { host, mime, data });
        });
    }

    async fn get(&self, host: &str) -> Found {
        if !plain_host(host) {
            return None;
        }
        if let Some(f) = self.known.lock().unwrap().get(host) {
            return f.clone();
        }
        let file = self.dir.join(host);
        let found = match std::fs::read_to_string(&file) {
            Ok(s) => s
                .split_once('\n')
                .and_then(|(m, d)| (!m.is_empty()).then(|| (m.to_string(), d.trim().to_string()))),
            Err(_) => {
                let f = self.fetch(host).await;
                let (m, d) = f.clone().unwrap_or_default();
                let _ = std::fs::create_dir_all(&self.dir);
                let _ = std::fs::write(&file, format!("{m}\n{d}"));
                f
            }
        };
        self.known
            .lock()
            .unwrap()
            .insert(host.into(), found.clone());
        found
    }

    /// The site's own icon, else its parent domain's: an API host such as
    /// api.github.com has none, and github.com does.
    async fn fetch(&self, host: &str) -> Found {
        let mut hosts = vec![host.to_string()];
        let labels: Vec<&str> = host.split('.').collect();
        if labels.len() > 2 {
            hosts.push(labels[labels.len() - 2..].join("."));
        }
        for h in hosts {
            let page = format!("https://{h}/");
            let mut tries = match self.read(&page).await {
                Some((ct, Body::Text(html))) if ct.contains("html") => links(&page, &html),
                _ => Vec::new(),
            };
            tries.push(format!("https://{h}/favicon.ico"));
            for url in tries {
                if let Some(f) = self.image(&url).await {
                    return Some(f);
                }
            }
        }
        None
    }

    async fn image(&self, url: &str) -> Found {
        let (ct, body) = self.read(url).await?;
        let mime = ct.split(';').next().unwrap_or("").trim().to_string();
        if !mime.starts_with("image/") || body.is_empty() {
            return None;
        }
        Some(match body {
            Body::Base64(b) => (mime, b),
            Body::Text(t) => (mime, base64::engine::general_purpose::STANDARD.encode(t)),
        })
    }

    /// GETs `url`, following a few redirects: (content type, body).
    async fn read(&self, url: &str) -> Option<(String, Body)> {
        let mut url = url.to_string();
        for _ in 0..4 {
            let r = self
                .web
                .send(&HttpRequest {
                    method: "GET".into(),
                    url: url.clone(),
                    headers: Vec::new(),
                    body: None,
                })
                .await
                .ok()?;
            let header = |name: &str| {
                r.headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
            };
            if (300..400).contains(&r.status) {
                url = join(&url, &header("location")?)?;
                continue;
            }
            if r.status != 200 {
                return None;
            }
            let ct = header("content-type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let (k, v) = thumbs_script::net::BINARY;
            let body = if header(k).as_deref() == Some(v) {
                Body::Base64(r.body)
            } else {
                Body::Text(r.body)
            };
            return Some((ct, body));
        }
        None
    }
}

enum Body {
    Text(String),
    Base64(String),
}

impl Body {
    fn is_empty(&self) -> bool {
        match self {
            Body::Text(s) | Body::Base64(s) => s.is_empty(),
        }
    }
}

/// A host name and nothing else, so it can't reach a path or a port.
fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() < 254
        && host.contains('.')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// The icons a page's `<link rel="icon">` tags name, PNG and SVG first, as
/// absolute URLs.
fn links(page: &str, html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut found: Vec<(u8, String)> = Vec::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find("<link") {
        let start = at + i;
        let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
        let tag = &html[start..end];
        let tag_l = &lower[start..end];
        at = end;
        let Some(rel) = attr(tag, tag_l, "rel") else {
            continue;
        };
        if !rel
            .to_ascii_lowercase()
            .split_whitespace()
            .any(|r| r == "icon")
        {
            continue;
        }
        let Some(href) = attr(tag, tag_l, "href") else {
            continue;
        };
        let rank = match () {
            _ if tag_l.contains(".png") || tag_l.contains("image/png") => 0,
            _ if tag_l.contains(".svg") || tag_l.contains("svg+xml") => 1,
            _ => 2,
        };
        if let Some(url) = join(page, &href.replace("&amp;", "&")) {
            found.push((rank, url));
        }
    }
    found.sort_by_key(|(r, _)| *r);
    found.into_iter().map(|(_, u)| u).collect()
}

/// An attribute's value in a tag; `lower` is the tag in lowercase.
fn attr(tag: &str, lower: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        let before = lower[..at].chars().last();
        if !before.is_some_and(|c| c.is_whitespace()) {
            continue;
        }
        let rest = lower[from..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let off = tag.len() - rest.len();
        let rest = tag[off..].trim_start();
        let v = match rest.chars().next()? {
            q @ ('"' | '\'') => rest[1..].split(q).next()?,
            _ => rest.split(|c: char| c.is_whitespace() || c == '>').next()?,
        };
        return Some(v.to_string());
    }
    None
}

/// `href` against `base`: an absolute URL, `//host/..`, `/path` or a path
/// beside the page.  None for anything not over HTTPS.
fn join(base: &str, href: &str) -> Option<String> {
    let href = href.trim();
    let url = if href.starts_with("https://") {
        href.to_string()
    } else if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        let origin_end = base.find("://").map(|i| i + 3)?;
        let host_end = base[origin_end..]
            .find('/')
            .map_or(base.len(), |i| origin_end + i);
        let origin = &base[..host_end];
        if href.starts_with('/') {
            format!("{origin}{href}")
        } else if href.contains("://") || href.starts_with("data:") {
            return None;
        } else {
            let dir_end = base
                .rfind('/')
                .filter(|i| *i >= host_end)
                .unwrap_or(host_end);
            format!("{}/{href}", &base[..dir_end])
        }
    };
    url.starts_with("https://").then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_names_its_icons_png_first() {
        let html = r#"<head><link rel="stylesheet" href="/a.css">
            <LINK rel="shortcut icon" href="/favicon.ico">
            <link href="/static/icon-32.png" rel=icon type="image/png">
            <link rel="apple-touch-icon" href="/apple.png"></head>"#;
        assert_eq!(
            links("https://example.com/app/", html),
            [
                "https://example.com/static/icon-32.png",
                "https://example.com/favicon.ico"
            ]
        );
    }

    #[test]
    fn links_join_against_the_page() {
        let base = "https://example.com/app/page";
        assert_eq!(join(base, "/a.png").unwrap(), "https://example.com/a.png");
        assert_eq!(
            join(base, "a.png").unwrap(),
            "https://example.com/app/a.png"
        );
        assert_eq!(
            join(base, "//cdn.example.com/a.png").unwrap(),
            "https://cdn.example.com/a.png"
        );
        assert_eq!(join(base, "http://example.com/a.png"), None);
        assert_eq!(join(base, "data:image/png;base64,AAAA"), None);
    }

    #[test]
    fn only_a_plain_host_is_fetched() {
        assert!(plain_host("api.github.com"));
        assert!(!plain_host("github.com/evil"));
        assert!(!plain_host("localhost:8080"));
        assert!(!plain_host(""));
    }
}
