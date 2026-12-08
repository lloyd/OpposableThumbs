//! A club schedule site for teaching and testing the builder, with no real
//! account behind it.  `thumbs node --test-site` serves it on loopback at
//! `/site/`.  It has a JSON login that hands out a bearer token and a
//! session cookie, and an API that takes either:
//!
//! ```text
//! POST /api/login                   {email, password} -> {user, auth: {access_token, expires_in}}
//! GET  /api/me                      the account and its teams
//! GET  /api/teams/{id}/events       ?from=YYYY-MM-DD&to=YYYY-MM-DD, both optional
//! POST /api/expire                  makes every token stale, for tests
//! ```
//!
//! The account and its password are fixed and public: they're test data.

use std::sync::Mutex;

use serde_json::{Value as Json, json};

use crate::connect::{HttpRequest, HttpResponse};

pub const EMAIL: &str = "sam.parent@example.com";
pub const PASSWORD: &str = "correct-horse-7";

/// (team, start, title, place)
const EVENTS: &[(&str, &str, &str, &str)] = &[
    (
        "u17",
        "2026-12-01T23:30:00Z",
        "Training",
        "Dick's Sporting Goods Park, field 4",
    ),
    (
        "u17",
        "2026-12-08T23:30:00Z",
        "Training",
        "Dick's Sporting Goods Park, field 4",
    ),
    (
        "u17",
        "2026-12-12T17:00:00Z",
        "vs Real Salt Lake U17",
        "Zions Bank Training Center",
    ),
    (
        "u17",
        "2026-12-19T18:00:00Z",
        "vs LA Galaxy U17",
        "Dick's Sporting Goods Park, field 1",
    ),
    (
        "u15",
        "2026-12-09T23:00:00Z",
        "Training",
        "Dick's Sporting Goods Park, field 6",
    ),
    (
        "u15",
        "2026-12-13T16:00:00Z",
        "vs Sporting KC U15",
        "Dick's Sporting Goods Park, field 2",
    ),
];

#[derive(Default)]
pub struct Site {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    issued: u32,
    /// The tokens and cookies that work now.  Expiring clears them.
    tokens: Vec<String>,
    cookies: Vec<String>,
    logins: u32,
}

impl Site {
    /// Makes every token and cookie stale, as time would.
    pub fn expire(&self) {
        let mut s = self.state.lock().unwrap();
        s.tokens.clear();
        s.cookies.clear();
    }

    pub fn logins(&self) -> u32 {
        self.state.lock().unwrap().logins
    }

    /// Answers one request; `path` is from the site's root, query included.
    pub fn handle(&self, req: &HttpRequest, path: &str) -> HttpResponse {
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        let json_resp = |status: u16, body: Json| HttpResponse {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string(),
        };
        // The web app: sign in, then the schedule, all through the API with
        // the session cookie, the way a real site's front end works.
        if req.method == "GET" && matches!(route, "" | "/" | "/app") {
            return HttpResponse {
                status: 200,
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body: APP.into(),
            };
        }
        if req.method == "POST" && route == "/api/expire" {
            self.expire();
            return json_resp(200, json!({"expired": true}));
        }
        if req.method == "POST" && route == "/api/login" {
            let body: Json = req
                .body
                .as_deref()
                .and_then(|b| serde_json::from_str(b).ok())
                .unwrap_or_default();
            if body["email"] != EMAIL || body["password"] != PASSWORD {
                return json_resp(401, json!({"error": "wrong email or password"}));
            }
            let mut s = self.state.lock().unwrap();
            s.logins += 1;
            s.issued += 1;
            // Different each time, and long enough to look like a real one.
            let n = s.issued;
            let token = format!(
                "tw_{:08x}{:08x}",
                n.wrapping_mul(2_654_435_761),
                n ^ 0x5bd1_e995
            );
            let cookie = format!(
                "sess{:012x}",
                u64::from(n).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 16
            );
            s.tokens.push(token.clone());
            s.cookies.push(cookie.clone());
            let mut r = json_resp(
                200,
                json!({"user": {"name": "Sam's parent"}, "auth": {"access_token": token, "expires_in": 3600}}),
            );
            r.headers.push((
                "Set-Cookie".into(),
                format!("sid={cookie}; Path=/; HttpOnly"),
            ));
            return r;
        }
        if !self.signed_in(req) {
            return json_resp(401, json!({"error": "sign in"}));
        }
        let parts: Vec<&str> = route.trim_matches('/').split('/').collect();
        match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["api", "me"]) => json_resp(
                200,
                json!({"name": "Sam's parent", "teams": [{"id": "u17", "name": "U17 Boys"}, {"id": "u15", "name": "U15 Boys"}]}),
            ),
            ("GET", ["api", "teams", team, "events"]) => {
                let arg = |k: &str| {
                    query
                        .split('&')
                        .find_map(|p| p.strip_prefix(&format!("{k}=")[..]).map(str::to_string))
                };
                let (from, to) = (arg("from"), arg("to"));
                let events: Vec<Json> = EVENTS
                    .iter()
                    .filter(|(t, start, _, _)| {
                        t == team
                            && from.as_deref().is_none_or(|f| &start[..10] >= f)
                            && to.as_deref().is_none_or(|t| &start[..10] <= t)
                    })
                    .map(|(_, start, title, place)| json!({"start": start, "title": title, "place": place}))
                    .collect();
                if !EVENTS.iter().any(|(t, ..)| t == team) {
                    return json_resp(404, json!({"error": "no such team"}));
                }
                json_resp(200, json!({"events": events}))
            }
            _ => json_resp(404, json!({"error": "not found"})),
        }
    }

    fn signed_in(&self, req: &HttpRequest) -> bool {
        let s = self.state.lock().unwrap();
        req.headers.iter().any(|(k, v)| {
            (k.eq_ignore_ascii_case("authorization")
                && v.strip_prefix("Bearer ")
                    .is_some_and(|t| s.tokens.iter().any(|x| x == t)))
                || (k.eq_ignore_ascii_case("cookie")
                    && v.split(';').any(|c| {
                        c.trim()
                            .strip_prefix("sid=")
                            .is_some_and(|c| s.cookies.iter().any(|x| x == c))
                    }))
        })
    }
}

/// The club's web app, a page that calls the API as a browser would.
const APP: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Club schedule</title>
<style>body{font:15px system-ui,sans-serif;max-width:560px;margin:40px auto;color:#222}
input,button{font:inherit;padding:6px 10px;margin:4px 0;display:block}li{margin:6px 0}</style></head>
<body><h1>Club schedule</h1>
<form id="login" hidden><input id="email" type="email" placeholder="Email"><input id="password" type="password" placeholder="Password"><button>Sign in</button></form>
<div id="app" hidden><p id="who"></p><div id="teams"></div><ul id="events"></ul></div>
<script>
const api = (p, o) => fetch("api/" + p, Object.assign({credentials: "same-origin"}, o)).then(r => r.ok ? r.json() : Promise.reject(r.status));
async function show() {
  try {
    const me = await api("me");
    document.getElementById("login").hidden = true;
    document.getElementById("app").hidden = false;
    document.getElementById("who").textContent = "Signed in as " + me.name;
    const teams = document.getElementById("teams");
    teams.innerHTML = "";
    for (const t of me.teams) {
      const b = document.createElement("button");
      b.textContent = "Calendar: " + t.name;
      b.onclick = async () => {
        const ev = await api("teams/" + t.id + "/events");
        document.getElementById("events").innerHTML = ev.events.map(e => "<li>" + e.start + " " + e.title + " at " + e.place + "</li>").join("");
      };
      teams.appendChild(b);
    }
  } catch (_) {
    document.getElementById("login").hidden = false;
  }
}
document.getElementById("login").onsubmit = async (e) => {
  e.preventDefault();
  await api("login", {method: "POST", headers: {"Content-Type": "application/json"},
    body: JSON.stringify({email: document.getElementById("email").value, password: document.getElementById("password").value})});
  show();
};
show();
</script></body></html>"#;
