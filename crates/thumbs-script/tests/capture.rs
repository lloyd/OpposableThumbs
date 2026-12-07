//! A captured login and the calls after it: every secret leaves before the
//! capture is written, and the placeholders say where each one was.

use serde_json::json;
use thumbs_script::capture::{Exchange, Put, Store};

const EMAIL: &str = "parent@example.com";
const PASSWORD: &str = "hunter2-Correct-Horse";
const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI0MiIsImV4cCI6MTc2NX0.c2lnbmF0dXJlLWJ5dGVz";
const SID: &str = "s%3Aq8Zf1bX7Lr0p";
const REFRESH: &str = "rt_5b0c9d1e7f";
const CSRF: &str = "c5rf-91aa0b";

fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn session() -> Vec<Exchange> {
    vec![
        Exchange {
            method: "POST".into(),
            url: "https://app.example.com/api/login".into(),
            status: 200,
            request_headers: h(&[
                ("Content-Type", "application/json"),
                ("X-CSRF-Token", CSRF),
                ("User-Agent", "Mozilla/5.0"),
                ("sec-ch-ua", "\"Chromium\";v=\"158\""),
            ]),
            request_body: Some(json!({"email": EMAIL, "password": PASSWORD, "remember": true}).to_string()),
            response_headers: h(&[("Set-Cookie", &format!("sid={SID}; Path=/; HttpOnly; Secure"))]),
            response_body: Some(json!({"user": {"name": "Sam"}, "auth": {"access_token": JWT, "refresh_token": REFRESH, "expires_in": 3600}}).to_string()),
            mime: "application/json".into(),
        },
        Exchange {
            method: "GET".into(),
            url: format!("https://app.example.com/api/teams/7/events?from=2026-12-01&access_token={JWT}"),
            status: 200,
            request_headers: h(&[("Authorization", &format!("Bearer {JWT}")), ("Cookie", &format!("sid={SID}; theme=dark"))]),
            request_body: None,
            response_headers: h(&[("Content-Type", "application/json")]),
            response_body: Some(json!({"events": [{"title": "vs Real Salt Lake", "start": "2026-12-12T15:00:00Z"}], "echo": REFRESH}).to_string()),
            mime: "application/json".into(),
        },
        Exchange {
            method: "POST".into(),
            url: "https://app.example.com/session".into(),
            status: 302,
            request_headers: h(&[("Content-Type", "application/x-www-form-urlencoded")]),
            request_body: Some(format!("username=parent%40example.com&password={}&next=%2Fhome", PASSWORD.replace('-', "%2D"))),
            response_headers: h(&[("Location", "/home")]),
            response_body: None,
            mime: String::new(),
        },
    ]
}

#[test]
fn no_secret_reaches_the_stored_capture() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    let mut taken = Vec::new();
    for ex in session() {
        taken.extend(
            store
                .put(Put {
                    capture: "club".into(),
                    exchange: ex,
                })
                .unwrap(),
        );
    }
    let text = std::fs::read_to_string(d.path().join("club.jsonl")).unwrap();
    for secret in [
        EMAIL,
        PASSWORD,
        JWT,
        SID,
        REFRESH,
        CSRF,
        "parent%40example.com",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let got: Vec<_> = taken
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for want in [
        ("cred:email", EMAIL),
        ("cred:password", PASSWORD),
        ("secret:body.auth.access_token", JWT),
        ("secret:body.auth.refresh_token", REFRESH),
        ("secret:cookie.sid", SID),
        ("secret:header.x-csrf-token", CSRF),
    ] {
        assert!(got.contains(&want), "{want:?} not in {got:?}");
    }

    let ex = store.read("club").unwrap();
    assert_eq!(ex.len(), 3);
    let login: serde_json::Value =
        serde_json::from_str(ex[0].request_body.as_deref().unwrap()).unwrap();
    assert_eq!(
        login,
        json!({"email": "{{cred:email}}", "password": "{{cred:password}}", "remember": true})
    );
    assert_eq!(
        ex[0].request_headers.len(),
        2,
        "browser noise is dropped: {:?}",
        ex[0].request_headers
    );
    assert_eq!(
        ex[0].response_headers[0].1,
        "sid={{secret:cookie.sid}}; Path=/; HttpOnly; Secure"
    );
    let resp: serde_json::Value =
        serde_json::from_str(ex[0].response_body.as_deref().unwrap()).unwrap();
    assert_eq!(resp["user"]["name"], "Sam", "what isn't secret stays");
    assert_eq!(resp["auth"]["expires_in"], 3600);

    // The token is named for where it first came from, wherever it shows up.
    assert_eq!(
        ex[1].request_headers[0].1,
        "Bearer {{secret:body.auth.access_token}}"
    );
    assert_eq!(
        ex[1].request_headers[1].1,
        "sid={{secret:cookie.sid}}; theme={{secret:cookie.theme}}"
    );
    assert_eq!(
        ex[1].url,
        "https://app.example.com/api/teams/7/events?from=2026-12-01&access_token={{secret:body.auth.access_token}}"
    );
    assert!(
        ex[1]
            .response_body
            .as_deref()
            .unwrap()
            .contains("{{secret:body.auth.refresh_token}}")
    );
    assert!(
        ex[1]
            .response_body
            .as_deref()
            .unwrap()
            .contains("vs Real Salt Lake")
    );

    assert_eq!(
        ex[2].request_body.as_deref(),
        Some("username={{cred:email}}&password={{cred:password}}&next=%2Fhome")
    );
}

#[test]
fn a_bad_name_or_url_is_refused_and_bodies_are_cut() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    let ex = |url: &str| Exchange {
        method: "GET".into(),
        url: url.into(),
        ..Exchange::default()
    };
    assert!(
        store
            .put(Put {
                capture: "../x".into(),
                exchange: ex("https://a.example")
            })
            .is_err()
    );
    assert!(
        store
            .put(Put {
                capture: "x".into(),
                exchange: ex("file:///etc/passwd")
            })
            .is_err()
    );
    let mut big = ex("https://a.example/big");
    big.response_body = Some("é".repeat(200_000));
    store
        .put(Put {
            capture: "x".into(),
            exchange: big,
        })
        .unwrap();
    let body = store.read("x").unwrap()[0].response_body.clone().unwrap();
    assert!(body.len() <= thumbs_script::capture::MAX_BODY + 8 && body.ends_with("...[cut]"));
}

#[test]
fn the_host_and_an_author_stay_readable() {
    let mut store_dir = std::env::temp_dir();
    store_dir.push(format!("thumbs-capture-host-{}", std::process::id()));
    let store = Store::new(store_dir.clone());
    let ex = Exchange {
        method: "POST".into(),
        url: "https://api.example.com/api/v1/graphql".into(),
        status: 200,
        request_headers: h(&[
            (":authority", "api.example.com"),
            (":path", "/api/v1/graphql"),
            ("Origin", "https://app.example.com"),
            ("X-Auth-Token", "tok_5b0c9d1e7f"),
        ]),
        request_body: Some(json!({"query": "{ viewer { name } }"}).to_string()),
        response_headers: h(&[("Content-Type", "application/json")]),
        response_body: Some(json!({"author": "Sam Lee", "commits": 3}).to_string()),
        mime: "application/json".into(),
    };
    store
        .put(Put {
            capture: "host".into(),
            exchange: ex,
        })
        .unwrap();
    let kept = std::fs::read_to_string(store_dir.join("host.jsonl")).unwrap();
    let _ = std::fs::remove_dir_all(&store_dir);
    assert!(
        kept.contains("https://api.example.com/api/v1/graphql"),
        "{kept}"
    );
    assert!(kept.contains("api.example.com\""), "{kept}");
    assert!(kept.contains("Sam Lee"), "{kept}");
    assert!(!kept.contains("tok_5b0c9d1e7f"), "{kept}");
}
