//! Showing thumbs a site in the user's own browser.  `browser_teach` opens
//! Chrome on a page the node serves; the thumbs extension sees it, takes
//! over that tab, goes to the site and records it, with a card in the page
//! that says what to click and counts what it sees.  The user clicks Done
//! on the card and the builder starts on the capture.
//!
//! The user is usually signed in already.  The session their browser sends
//! (an `Authorization` header, or the cookies) goes to the vault as the
//! adapter's token as the exchanges arrive, so the adapter can act as them
//! with no login recipe and no password asked for (rule 28: the value never
//! reaches the model, a trace or a file).

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;
use tokio::sync::Notify;

use crate::auth::Vault;
use crate::capture::{Exchange, Store};
use crate::learn::{Learn, spec, word};
use crate::map::{open_chrome, status};

/// How long a lesson waits for Done.
const LONGEST: Duration = Duration::from_secs(20 * 60);
/// How long before saying the extension hasn't picked the lesson up.
const NO_EXTENSION: Duration = Duration::from_secs(12);

/// One site the user is showing thumbs.
#[derive(Clone, Debug)]
pub struct Lesson {
    pub capture: String,
    pub url: String,
    pub goal: String,
    pub steps: Vec<String>,
    /// Exchanges kept so far.
    pub seen: usize,
    /// The extension took the lesson and opened the site.
    pub begun: bool,
    pub done: bool,
}

/// The lessons under way, shared by the tool and the node's HTTP routes.
#[derive(Default)]
pub struct Desk {
    lessons: Mutex<BTreeMap<String, Lesson>>,
    /// Where the node serves HTTP, once it does: `http://127.0.0.1:7878`.
    base: Mutex<Option<String>>,
    changed: Notify,
}

static DESK: LazyLock<Arc<Desk>> = LazyLock::new(Arc::default);

impl Desk {
    /// The process's one desk.
    pub fn global() -> Arc<Desk> {
        DESK.clone()
    }

    pub fn set_base(&self, base: &str) {
        *self.base.lock().unwrap() = Some(base.trim_end_matches('/').to_string());
    }

    pub fn base(&self) -> Option<String> {
        self.base.lock().unwrap().clone()
    }

    fn open(&self, lesson: Lesson) {
        self.lessons
            .lock()
            .unwrap()
            .insert(lesson.capture.clone(), lesson);
        self.changed.notify_waiters();
    }

    pub fn get(&self, capture: &str) -> Option<Lesson> {
        self.lessons.lock().unwrap().get(capture).cloned()
    }

    fn update(&self, capture: &str, f: impl FnOnce(&mut Lesson)) -> Option<Lesson> {
        let out = {
            let mut all = self.lessons.lock().unwrap();
            let l = all.get_mut(capture)?;
            f(l);
            l.clone()
        };
        self.changed.notify_waiters();
        Some(out)
    }

    /// The lesson for the extension, which takes it: where to go and what
    /// to tell the user.
    pub fn take(&self, capture: &str) -> Option<Json> {
        let l = self.update(capture, |l| l.begun = true)?;
        Some(json!({
            "capture": l.capture,
            "url": l.url,
            "site": host_of(&l.url),
            "goal": l.goal,
            "steps": l.steps,
            "done": l.done,
        }))
    }

    /// One more exchange kept for `capture`.
    pub fn saw(&self, capture: &str) {
        self.update(capture, |l| l.seen += 1);
    }

    /// The user clicked Done.
    pub fn finish(&self, capture: &str) -> Result<String, String> {
        // A card left from an earlier lesson on this site can't end one the
        // extension hasn't begun.
        let l = self
            .update(capture, |l| l.done = l.begun)
            .filter(|l| l.done)
            .ok_or_else(|| format!("no lesson {capture} under way"))?;
        Ok(format!(
            "thumbs has {} requests from {}; it builds the tool now",
            l.seen,
            host_of(&l.url)
        ))
    }

    fn close(&self, capture: &str) {
        self.lessons.lock().unwrap().remove(capture);
    }
}

/// The signed-in session an exchange carries, when it worked: the header
/// that sent it and its value.  `Authorization` wins over cookies.
pub fn session_of(ex: &Exchange) -> Option<(&'static str, String)> {
    if !(200..300).contains(&ex.status) {
        return None;
    }
    let find = |name: &str| {
        ex.request_headers
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.trim().is_empty())
            .map(|(_, v)| v.clone())
    };
    if let Some(v) = find("authorization") {
        return Some(("Authorization", v));
    }
    find("cookie").map(|v| ("Cookie", v))
}

/// Keeps the session `ex` carries as `capture`'s token, the newest winning.
/// The value goes to the vault; which header it rides in goes beside the
/// capture, since every vault value is scrubbed from what tools print.
pub fn keep_session(
    store: &Store,
    vault: &dyn Vault,
    capture: &str,
    site: Option<&str>,
    ex: &Exchange,
) -> Result<bool, String> {
    let Some((header, value)) = session_of(ex) else {
        return Ok(false);
    };
    // Cookies are for the site that set them, not the analytics in its pages.
    if header == "Cookie" && site.is_some_and(|s| !same_site(s, &ex.url)) {
        return Ok(false);
    }
    // A bearer token is better than cookies once seen; cookies don't
    // replace it.
    if header == "Cookie" && store.session(capture).as_deref() == Some("Authorization") {
        return Ok(false);
    }
    vault.set(capture, "token", &value)?;
    store.set_session(capture, header)?;
    Ok(true)
}

/// Whether two urls are of one registered domain, near enough: the last two
/// labels, or three under the likes of co.uk.
fn same_site(a: &str, b: &str) -> bool {
    let base = |url: &str| {
        let host = host_of(url).to_ascii_lowercase();
        let host = host.split(':').next().unwrap_or("").to_string();
        let parts: Vec<&str> = host.split('.').collect();
        let n = parts.len();
        let keep = match n {
            n if n >= 3 && parts[n - 1].len() == 2 && parts[n - 2].len() <= 3 => 3,
            n if host.parse::<std::net::IpAddr>().is_ok() => n,
            _ => 2,
        };
        parts[n.saturating_sub(keep)..].join(".")
    };
    base(a) == base(b)
}

/// What `capture_read` says about the kept session, so the builder writes
/// the matching `auth`.
pub fn session_note(store: &Store, capture: &str) -> Option<String> {
    let header = store.session(capture)?;
    Some(format!(
        "The user's signed-in browser session is kept in the vault as this adapter's token, \
         sent as the whole {header} header. Use auth = {{send = {{header = \"{header}\"}}}} \
         with no login and no prefix; the harness adds it to every request.\n"
    ))
}

pub fn host_of(url: &str) -> String {
    let s = url.split_once("://").map_or(url, |(_, r)| r);
    let host = s.split(['/', '?', '#']).next().unwrap_or(s);
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

fn site_url(site: &str) -> String {
    let s = site.trim();
    if s.starts_with("https://") || s.starts_with("http://") {
        s.to_string()
    } else {
        format!("https://{s}")
    }
}

/// The capture name for a site: `teamworksapp` for www.teamworksapp.com.
fn name_for(url: &str) -> String {
    let host = host_of(url);
    let parts: Vec<&str> = host.split('.').collect();
    let core = match parts.len() {
        0 | 1 => host.as_str(),
        n => parts[n - 2],
    };
    let name: String = core
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() { "site".into() } else { name }
}

pub(crate) struct BrowserTeach(pub Arc<Learn>);

#[async_trait]
impl Tool for BrowserTeach {
    fn spec(&self) -> ToolSpec {
        spec(
            "browser_teach",
            "Learn a site from the user's own browser, when it has no API you can use: opens \
             Chrome on the site and records what its web app calls while the user clicks \
             through, with a card in the page showing your steps. The user's signed-in session \
             is kept, so they don't sign in again. When they click Done, a builder writes and \
             tests the adapter from the recording and this returns what it made.",
            json!({
                "type": "object",
                "properties": {
                    "site": {"type": "string", "description": "Where to start, such as https://app.example.com/calendar"},
                    "goal": {"type": "string", "description": "What the tools should answer"},
                    "steps": {
                        "type": "array", "items": {"type": "string"},
                        "description": "What the user should click, in order, each under 60 characters: \"Open Calendar\", \"Go forward two weeks\", \"Open one game\""
                    },
                    "capture": {"type": "string", "description": "A short name; by default the site's"}
                },
                "required": ["site", "goal", "steps"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Json) -> ToolResult {
        let url = site_url(input["site"].as_str().unwrap_or(""));
        let goal = input["goal"].as_str().unwrap_or("").trim().to_string();
        let steps: Vec<String> = input["steps"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(8)
                    .collect()
            })
            .unwrap_or_default();
        let capture = input["capture"]
            .as_str()
            .filter(|c| word(c))
            .map(str::to_string)
            .unwrap_or_else(|| name_for(&url));
        if host_of(&url).is_empty() || goal.is_empty() {
            return ToolResult::err("browser_teach needs a site and a goal");
        }
        let desk = Desk::global();
        let Some(base) = desk.base() else {
            return ToolResult::err(
                "this node isn't serving HTTP, so the browser can't reach it; the user should \
                 run thumbs from the Mac app or `thumbs node`",
            );
        };
        let site = host_of(&url);
        // A lesson records from scratch: what an earlier one kept is stale.
        self.0.captures.clear(&capture);
        desk.open(Lesson {
            capture: capture.clone(),
            url: url.clone(),
            goal: goal.clone(),
            steps,
            seen: 0,
            begun: false,
            done: false,
        });
        let page = format!("{base}/teach?c={capture}");
        status(&cx, &format!("Opening {site} in Chrome"));
        let at = page.clone();
        let opened = tokio::task::spawn_blocking(move || open_chrome(&at)).await;
        if !opened.unwrap_or(false) {
            desk.close(&capture);
            return ToolResult::err(
                "Chrome isn't on this Mac, and the thumbs extension needs it; ask the user to \
                 install Chrome",
            );
        }

        let outcome = watch(&cx, &desk, &capture, &site).await;
        let lesson = desk.get(&capture);
        desk.close(&capture);
        let seen = lesson.as_ref().map_or(0, |l| l.seen);
        match outcome {
            Watch::Done => {}
            Watch::Cancelled => return ToolResult::err("stopped before the user clicked Done"),
            Watch::NeverBegan => {
                return ToolResult::err(format!(
                    "the thumbs extension never picked up the lesson. The page at {page} shows \
                     the user how to add it; ask them to add it, then call browser_teach again."
                ));
            }
            Watch::TimedOut => {
                return ToolResult::err(format!(
                    "the user didn't click Done within 20 minutes ({seen} requests recorded)"
                ));
            }
        }
        if seen == 0 {
            return ToolResult::err(format!(
                "the user clicked Done but {site} made no API requests while it recorded; ask \
                 them to click through the pages that show what the goal needs"
            ));
        }
        let signed_in = self.0.captures.session(&capture).is_some();
        status(
            &cx,
            &format!(
                "Recorded {} from {site}{}",
                requests(seen),
                if signed_in { ", signed in as you" } else { "" }
            ),
        );
        // Straight to the builder: the user has done their part.
        let built = cx
            .invoke("adapter_learn", json!({"capture": capture, "goal": goal}))
            .await;
        let session = if signed_in {
            "The user's signed-in session is kept for the adapter."
        } else {
            "No signed-in session was seen; the site's API may not need one."
        };
        let text = format!(
            "Recorded {seen} requests from {site} as capture {capture}. {session}\n{}",
            built.content
        );
        if built.ok {
            ToolResult::ok(text)
        } else {
            ToolResult::err(text)
        }
    }
}

enum Watch {
    Done,
    Cancelled,
    NeverBegan,
    TimedOut,
}

/// "1 request", "4 requests".
fn requests(n: usize) -> String {
    if n == 1 {
        "1 request".into()
    } else {
        format!("{n} requests")
    }
}

/// Waits for Done, with a status line when the extension takes over and
/// every so often as requests come in.
async fn watch(cx: &ToolCx, desk: &Desk, capture: &str, site: &str) -> Watch {
    let start = tokio::time::Instant::now();
    let (mut begun, mut told_missing, mut last_seen) = (false, false, 0usize);
    loop {
        let changed = desk.changed.notified();
        let Some(l) = desk.get(capture) else {
            return Watch::Cancelled;
        };
        if l.begun && !begun {
            begun = true;
            status(
                cx,
                &format!("Recording {site}: follow the card in the page"),
            );
        }
        if l.seen >= last_seen + 10 || (l.seen > 0 && last_seen == 0) {
            last_seen = l.seen;
            status(cx, &format!("Recording {site}: {}", requests(l.seen)));
        }
        if l.done {
            return Watch::Done;
        }
        let waited = start.elapsed();
        if !begun && waited >= NO_EXTENSION && !told_missing {
            told_missing = true;
            status(cx, "Waiting for the thumbs extension in Chrome");
        }
        if !begun && waited >= NO_EXTENSION * 10 {
            return Watch::NeverBegan;
        }
        if waited >= LONGEST {
            return Watch::TimedOut;
        }
        tokio::select! {
            _ = changed => {}
            _ = cx.cancel.cancelled() => return Watch::Cancelled,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

/// The page Chrome opens on.  With the extension it lasts a moment, while
/// the extension takes the tab; without it, it says how to add it.
pub fn page(capture: &str, extension_dir: &str) -> String {
    let desk = Desk::global();
    let (site, goal) = match desk.get(capture) {
        Some(l) => (host_of(&l.url), l.goal),
        None => (String::new(), String::new()),
    };
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let heading = if site.is_empty() {
        "Nothing to learn right now".to_string()
    } else {
        format!("Opening {}", esc(&site))
    };
    // Cut to its tile, whose margin is for a Mac's Dock.
    let cut = |svg: &str| svg.replace("0 0 1024 1024", "100 100 824 824");
    let small = cut(SMALL);
    let favicon = small
        .replace('#', "%23")
        .replace('"', "'")
        .replace('<', "%3C")
        .replace('>', "%3E")
        .replace('\n', " ");
    PAGE.replace("{{icon}}", &cut(ICON))
        .replace("{{small}}", &small)
        .replace("{{favicon}}", &format!("data:image/svg+xml,{favicon}"))
        .replace("{{heading}}", &heading)
        .replace("{{goal}}", &esc(&goal))
        .replace("{{dir}}", &esc(extension_dir))
}

const ICON: &str = include_str!("../../../extension/icon.svg");
const SMALL: &str = include_str!("../../../extension/icon-small.svg");

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>thumbs</title>
<link rel="icon" href="{{favicon}}">
<style>
body{margin:0;background:#F4F1E9;color:#202722;font:15px/23px -apple-system,BlinkMacSystemFont,"SF Pro Text",system-ui,sans-serif;display:flex;min-height:100vh;align-items:center;justify-content:center}
main{width:520px;padding:32px}
.mark{position:fixed;left:24px;top:20px;display:flex;align-items:center;gap:10px}
.mark svg{width:32px;height:32px}
.mark span{font:600 22px Fraunces,"New York",Georgia,serif;letter-spacing:-.01em}
.hero svg{display:block;width:220px;height:220px;margin:0 0 8px -24px}
h1{font:500 40px/46px Fraunces,"New York",Georgia,serif;letter-spacing:-.02em;margin:0 0 10px;overflow-wrap:anywhere}
p{color:#626E63;margin:0 0 14px}
.goal{color:#202722}
.card{background:#FFF;border:1px solid #D6DCD1;border-radius:18px;padding:20px 24px;margin-top:22px;display:none}
.card h2{font-size:12px;letter-spacing:.06em;text-transform:uppercase;color:#626E63;margin:0 0 10px;font-weight:500}
ol{margin:0;padding-left:20px}
li{margin:6px 0}
code{font:12px "SF Mono",ui-monospace,Menlo,monospace;background:#F4F1E9;border-radius:6px;padding:2px 6px;word-break:break-all}
.dot{display:inline-block;width:8px;height:8px;border-radius:99px;background:#355C3D;box-shadow:0 0 0 3px rgba(53,92,61,.15);margin-right:10px}
</style></head><body><main>
<div class="mark">{{small}}<span>thumbs</span></div>
<div class="hero">{{icon}}</div>
<h1>{{heading}}</h1>
<p><span class="dot"></span>thumbs will watch this tab while you click through the site. You stay signed in as you; your password and cookies go to your keychain, never to the model.</p>
<p class="goal">{{goal}}</p>
<div class="card" id="missing">
<h2>Add the thumbs extension</h2>
<ol>
<li>Open <code>chrome://extensions</code> in a new tab</li>
<li>Turn on <b>Developer mode</b>, top right</li>
<li>Click <b>Load unpacked</b> and choose <code>{{dir}}</code></li>
<li>Come back to this tab and reload it</li>
</ol>
</div>
</main>
<script>setTimeout(function(){document.getElementById("missing").style.display="block"},2500)</script>
</body></html>"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::MemVault;

    fn ex(status: u16, headers: &[(&str, &str)]) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: "https://api.example.com/v1/me".into(),
            status,
            request_headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Exchange::default()
        }
    }

    #[test]
    fn a_card_left_from_before_cannot_end_a_lesson() {
        let desk = Desk::default();
        desk.open(Lesson {
            capture: "club".into(),
            url: "https://club.example".into(),
            goal: String::new(),
            steps: vec![],
            seen: 0,
            begun: false,
            done: false,
        });
        assert!(desk.finish("club").is_err());
        assert!(!desk.get("club").unwrap().done);
        desk.take("club").unwrap();
        assert!(desk.finish("club").is_ok());
    }

    #[test]
    fn cookies_are_kept_only_for_the_site() {
        assert!(same_site("https://www.a.com/x", "https://api.a.com"));
        assert!(!same_site(
            "https://www.a.com",
            "https://us.i.posthog.com/e"
        ));
        assert!(!same_site("https://a.co.uk", "https://b.co.uk"));
        assert!(!same_site("http://127.0.0.1:1", "http://10.0.0.1:1"));
    }

    /// Chrome loads only what's in the extension's own folder, so it has a
    /// copy of the app's icons.
    #[test]
    fn the_extension_wears_the_apps_icon() {
        assert_eq!(ICON, include_str!("../../thumbs-mac/assets/icon.svg"));
        assert_eq!(
            SMALL,
            include_str!("../../thumbs-mac/assets/icon-small.svg")
        );
    }

    #[test]
    fn a_signed_in_request_leaves_its_session_in_the_vault() {
        let dir = std::env::temp_dir().join(format!("thumbs-teach-{}", std::process::id()));
        let store = Store::new(&dir);
        let v = MemVault::default();
        let keep = |e: &Exchange| {
            keep_session(&store, &v, "club", Some("https://www.example.com"), e).unwrap()
        };
        assert!(!keep(&ex(401, &[("Cookie", "sid=old")])));
        assert!(keep(&ex(200, &[("Cookie", "sid=abc; theme=dark")])));
        assert_eq!(
            v.get("club", "token").as_deref(),
            Some("sid=abc; theme=dark")
        );
        assert!(keep(&ex(200, &[("Authorization", "Bearer t1")])));
        // Once a bearer token is seen, cookies don't replace it.
        assert!(!keep(&ex(200, &[("Cookie", "sid=new")])));
        assert_eq!(v.get("club", "token").as_deref(), Some("Bearer t1"));
        // Only the secret is in the vault, so scrubbing it hides no words.
        assert_eq!(v.values("club"), vec!["Bearer t1".to_string()]);
        let note = session_note(&store, "club").unwrap();
        assert!(note.contains(r#"header = "Authorization""#));
        assert!(!note.contains("t1"));
        store.clear("club");
        assert!(session_note(&store, "club").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_site_names_its_capture() {
        assert_eq!(
            name_for("https://www.teamworksapp.com/calendar"),
            "teamworksapp"
        );
        assert_eq!(name_for("https://app.club-site.co/x"), "club_site");
        assert_eq!(
            host_of("https://www.teamworksapp.com/a?b"),
            "teamworksapp.com"
        );
    }

    #[test]
    fn a_lesson_counts_what_it_sees_until_done() {
        let desk = Desk::default();
        desk.open(Lesson {
            capture: "club".into(),
            url: "https://club.example/cal".into(),
            goal: "next game".into(),
            steps: vec!["Open Calendar".into()],
            seen: 0,
            begun: false,
            done: false,
        });
        let l = desk.take("club").unwrap();
        assert_eq!(l["site"], "club.example");
        assert_eq!(l["steps"][0], "Open Calendar");
        desk.saw("club");
        desk.saw("club");
        assert!(desk.finish("club").unwrap().contains("2 requests"));
        let got = desk.get("club").unwrap();
        assert!(got.begun && got.done);
        assert!(desk.finish("nope").is_err());
    }
}
