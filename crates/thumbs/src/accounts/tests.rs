use super::*;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::json;
use thumbs_script::auth::MemVault;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const CLAUDE_KEY: &str = "sk-ant-api03-good-AbQx";
const GEMINI_KEY: &str = "AIzaSyGoodGeminiKey-Xy9z";
const RATINGS_KEY: &str = "aa_good_key_0001";

/// Anthropic, OpenAI and its sign-in, all at one address.
async fn services(rsa: Option<Arc<Rsa>>) -> (Urls, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let (seen, issuer) = (log.clone(), base.clone());
    let nonce = Arc::new(Mutex::new(String::new()));
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (seen, issuer, rsa, nonce) =
                (seen.clone(), issuer.clone(), rsa.clone(), nonce.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let text = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length: ")?
                                    .parse()
                                    .ok()
                            })
                            .unwrap_or(0);
                        if body.len() >= len {
                            break text;
                        }
                    }
                };
                seen.lock().unwrap().push(text.clone());
                let line = text.lines().next().unwrap().to_string();
                let path = line.split(' ').nth(1).unwrap();
                let (status, body) = if path.starts_with("/api/v2/language/models/free") {
                    if !text.contains(&format!("x-api-key: {RATINGS_KEY}")) {
                        (
                            "401 Unauthorized",
                            json!({"error": "invalid api key"}).to_string(),
                        )
                    } else if path.ends_with("page=2") {
                        ("200 OK", json!({"pagination": {"has_more": false}, "data": [
                            {"name": "Claude Haiku 5.5 (Max)", "evaluations": {"artificial_analysis_intelligence_index": 40},
                             "pricing": {"price_1m_input_tokens": 1.0, "price_1m_output_tokens": 5.0}},
                        ]}).to_string())
                    } else {
                        ("200 OK", json!({"intelligence_index_version": 5.1, "pagination": {"has_more": true}, "data": [
                            {"name": "Claude Opus 5.5 (Max)", "evaluations": {"artificial_analysis_intelligence_index": 57},
                             "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": 11.5}}},
                        ]}).to_string())
                    }
                } else if path == "/v1beta/openai/models" {
                    if text.contains(&format!("Bearer {GEMINI_KEY}")) {
                        (
                            "200 OK",
                            json!({"object": "list", "data": [
                                {"id": "models/gemini-3-flash"},
                                {"id": "models/gemini-3.5-flash-lite"},
                                {"id": "models/gemini-3.5-pro"},
                                {"id": "models/gemini-3.5-flash"},
                                {"id": "models/gemini-embedding-2"},
                                {"id": "models/gemini-2.5-flash-preview-09-2025"},
                                {"id": "models/imagen-4.0-generate-001"},
                            ]})
                            .to_string(),
                        )
                    } else {
                        ("400 Bad Request", json!([{"error": {"code": 400, "message": "API key not valid. Please pass a valid API key.", "status": "INVALID_ARGUMENT"}}]).to_string())
                    }
                } else if path == "/v1beta/openai/chat/completions"
                    && text.contains("gemini-3.5-pro")
                {
                    ("429 Too Many Requests", json!([{"error": {"code": 429, "message": "You exceeded your current quota.\n* Quota exceeded for metric: generate_content_free_tier_requests, limit: 0, model: gemini-3.5-pro", "status": "RESOURCE_EXHAUSTED"}}]).to_string())
                } else if path == "/v1beta/openai/chat/completions"
                    && text.contains("\"gemini-3-flash\"")
                {
                    ("404 Not Found", json!([{"error": {"code": 404, "message": "This model models/gemini-3-flash is no longer available to new users.", "status": "NOT_FOUND"}}]).to_string())
                } else if path == "/v1beta/openai/chat/completions" {
                    ("200 OK", [
                        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "from gemini"}}]}).to_string(),
                        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}).to_string(),
                        "[DONE]".to_string(),
                    ].iter().map(|e| format!("data: {e}\n\n")).collect())
                } else if path.starts_with("/v1/models") && text.contains("x-api-key") {
                    if text.contains(CLAUDE_KEY) {
                        (
                            "200 OK",
                            json!({"data": [
                                {"id": "claude-haiku-5-5", "display_name": "Claude Haiku 5.5"},
                                {"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5"},
                            ]})
                            .to_string(),
                        )
                    } else {
                        (
                            "401 Unauthorized",
                            json!({"error": {"message": "invalid x-api-key"}}).to_string(),
                        )
                    }
                } else if path.starts_with("/v1/models") {
                    ("200 OK", json!({"models": [
                        {"slug": "hidden", "visibility": "hide"},
                        {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "visibility": "list"},
                    ]}).to_string())
                } else if path == "/v1/messages" {
                    ("200 OK", [
                        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1, "output_tokens": 1}}}),
                        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "from claude"}}),
                        json!({"type": "content_block_stop", "index": 0}),
                        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
                        json!({"type": "message_stop"}),
                    ].iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect())
                } else if path == "/v1/responses" {
                    (
                        "200 OK",
                        [
                            json!({"type": "response.output_text.delta", "delta": "from the plan"}),
                            json!({"type": "response.completed", "response": {}}),
                        ]
                        .iter()
                        .map(|e| format!("data: {e}\n\n"))
                        .collect(),
                    )
                } else if let Some(n) = path.strip_prefix("/nonce/") {
                    *nonce.lock().unwrap() = n.to_string();
                    ("200 OK", String::new())
                } else if path == "/api/accounts/oauth/token" {
                    let again = text.contains("grant_type=refresh_token");
                    let claims = json!({
                        "iss": issuer, "aud": "oaiapp_1", "sub": "u1", "exp": now() + 600,
                        "nonce": *nonce.lock().unwrap(), "email": "me@example.com",
                    });
                    (
                        "200 OK",
                        json!({
                            "access_token": if again { "access-2" } else { "access-1" },
                            "refresh_token": if again { "refresh-2" } else { "refresh-1" },
                            "id_token": rsa.as_ref().unwrap().sign(&claims),
                            "expires_in": 3600,
                            "scope": "openid chatgpt.tokens.use.direct",
                        })
                        .to_string(),
                    )
                } else if path == "/.well-known/jwks.json" {
                    ("200 OK", rsa.as_ref().unwrap().jwks().to_string())
                } else {
                    ("200 OK", "{}".into())
                };
                let kind = if body.contains("data: ") {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
            });
        }
    });
    let urls = Urls {
        anthropic: base.clone(),
        openai: format!("{base}/v1"),
        gemini: base.clone(),
        ratings: Some(base.clone()),
        auth: base,
        local: "http://127.0.0.1:9/v1".into(),
    };
    (urls, log)
}

/// A key made for the test by the system's openssl.
struct Rsa(tempfile::TempDir);

impl Rsa {
    fn openssl(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let out = std::process::Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }
    fn new() -> Rsa {
        let dir = tempfile::tempdir().unwrap();
        Rsa::openssl(dir.path(), &["genrsa", "-out", "k.pem", "2048"]);
        Rsa(dir)
    }
    fn jwks(&self) -> Value {
        let out = Rsa::openssl(
            self.0.path(),
            &["rsa", "-in", "k.pem", "-noout", "-modulus"],
        );
        let hex = String::from_utf8(out).unwrap();
        let hex = hex.trim().trim_start_matches("Modulus=");
        let n: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        json!({"keys": [{"kty": "RSA", "kid": "k1", "n": B64.encode(n), "e": "AQAB"}]})
    }
    fn sign(&self, claims: &Value) -> String {
        let head = json!({"alg": "RS256", "kid": "k1"});
        let signed = format!(
            "{}.{}",
            B64.encode(head.to_string()),
            B64.encode(claims.to_string())
        );
        std::fs::write(self.0.path().join("m"), &signed).unwrap();
        let sig = Rsa::openssl(self.0.path(), &["dgst", "-sha256", "-sign", "k.pem", "m"]);
        format!("{signed}.{}", B64.encode(sig))
    }
}

type Told = UnboundedReceiver<ServerMsg>;

async fn until(
    rx: &mut Told,
    done: impl Fn(&thumbs_proto::Accounts) -> bool,
) -> thumbs_proto::Accounts {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match rx.recv().await.unwrap() {
                ServerMsg::Accounts(a) if done(&a) => return *a,
                ServerMsg::Error { message } => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("it never got there")
}

fn over(a: &thumbs_proto::Accounts) -> bool {
    a.attempt
        .as_ref()
        .is_some_and(|t| t.state == "done" || t.state == "failed")
}

struct Nobody;

#[async_trait]
impl Model for Nobody {
    fn name(&self) -> String {
        "nobody".into()
    }
    async fn complete(
        &self,
        _: &ChatRequest,
        _: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        bail!("nobody is home")
    }
}

async fn say(m: &Arc<dyn Model>) -> anyhow::Result<String> {
    let req = ChatRequest {
        messages: vec![ChatMessage::new(Role::User, "hi")],
        tools: vec![],
    };
    Ok(m.complete(&req, &mut |_| {}).await?.text)
}

#[tokio::test]
async fn a_key_that_works_is_kept_and_answers_the_session_already_open() {
    let (urls, _) = services(None).await;
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    let a = Accounts::at(dir.path().into(), vault.clone(), true, urls.clone()).unwrap();
    let m = a.model(Arc::new(Nobody), None);
    assert!(say(&m).await.is_err());
    let (tx, mut rx) = unbounded_channel();
    let key = |k: &str| AccountAsk::Key {
        provider: ANTHROPIC.into(),
        key: Hidden(k.into()),
    };
    a.ask(key("sk-ant-api03-wrong"), tx.clone());
    let got = until(&mut rx, over).await;
    let why = got.attempt.unwrap().error.unwrap();
    assert!(why.contains("didn't accept that key"), "{why}");
    assert!(got.connected.is_empty() && vault.get(SHELF, ANTHROPIC).is_none());

    a.ask(key(&format!(" {CLAUDE_KEY}\n")), tx.clone());
    let got = until(&mut rx, over).await;
    assert_eq!(got.attempt.unwrap().error, None);
    assert_eq!(got.active, ANTHROPIC);
    assert_eq!(got.connected[0].model, "claude-opus-5-5");
    assert_eq!(got.connected[0].models[0].name, "Opus 5.5");
    assert_eq!(say(&m).await.unwrap(), "from claude");
    // A session that names a model nobody serves is told so, and doesn't get
    // another model in its place.
    let wrong = a.model(Arc::new(Nobody), Some("nosuchmodel".into()));
    let why = say(&wrong).await.unwrap_err().to_string();
    assert!(why.contains("no provider serves"), "{why}");
    let file = std::fs::read_to_string(dir.path().join("accounts.json")).unwrap();
    assert!(!file.contains(CLAUDE_KEY));

    a.ask(
        AccountAsk::Use {
            provider: ANTHROPIC.into(),
            model: "claude-haiku-5-5".into(),
        },
        tx.clone(),
    );
    until(&mut rx, |a| a.connected[0].model == "claude-haiku-5-5").await;
    assert_eq!(m.name(), "claude-haiku-5-5");

    // The next process finds it.
    let b = Accounts::at(dir.path().into(), vault.clone(), true, urls).unwrap();
    assert_eq!(
        say(&b.model(Arc::new(Nobody), None)).await.unwrap(),
        "from claude"
    );

    let provider = ANTHROPIC.to_string();
    a.ask(AccountAsk::Remove { provider }, tx);
    until(&mut rx, |a| a.connected.is_empty()).await;
    assert!(vault.get(SHELF, ANTHROPIC).is_none() && say(&m).await.is_err());
}

#[tokio::test]
async fn signing_in_with_chatgpt_spends_the_plan_and_renews() {
    let rsa = Arc::new(Rsa::new());
    let (urls, log) = services(Some(rsa.clone())).await;
    let auth = urls.auth.clone();
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    let a = Accounts::at(dir.path().into(), vault.clone(), true, urls).unwrap();
    let (tx, mut rx) = unbounded_channel();
    a.ask(AccountAsk::SignIn, tx.clone());
    let got = until(&mut rx, |a| {
        a.attempt.as_ref().is_some_and(|t| t.url.is_some())
    })
    .await;
    let url = reqwest::Url::parse(&got.attempt.unwrap().url.unwrap()).unwrap();
    let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], "dynamic_agent_client");
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["ext_agent_host_id"].starts_with("urn:uuid:"));
    let get = |u: String| async move { reqwest::get(u).await.unwrap().status().as_u16() };
    get(format!("{auth}/nonce/{}", q["nonce"])).await;
    let back = &q["redirect_uri"];
    let wrong = format!("{back}?code=c&state=forged&client_id=oaiapp_evil");
    assert_eq!(get(wrong).await, 400);
    let right = format!("{back}?code=c1&state={}&client_id=oaiapp_1", q["state"]);
    assert_eq!(get(right).await, 200);
    let got = until(&mut rx, over).await;
    assert_eq!(got.attempt.unwrap().error, None);
    assert_eq!(got.connected[0].label, "me@example.com");
    assert_eq!(got.connected[0].model, "gpt-6.2-sol");
    let m = a.model(Arc::new(Nobody), None);
    assert_eq!(say(&m).await.unwrap(), "from the plan");

    // An expired token is renewed, and the new one spent.
    let mut kept: Value = serde_json::from_str(&vault.get(SHELF, CHATGPT).unwrap()).unwrap();
    kept["expires"] = json!(1);
    vault.set(SHELF, CHATGPT, &kept.to_string()).unwrap();
    *a.expires.lock().unwrap() = 0;
    assert_eq!(say(&m).await.unwrap(), "from the plan");
    let last = log.lock().unwrap().last().unwrap().to_lowercase();
    assert!(last.contains("authorization: bearer access-2"), "{last}");
    assert!(vault.get(SHELF, CHATGPT).unwrap().contains("refresh-2"));

    let provider = CHATGPT.to_string();
    a.ask(AccountAsk::Remove { provider }, tx);
    until(&mut rx, |a| a.connected.is_empty()).await;
    let log = log.lock().unwrap();
    assert!(
        log.iter()
            .any(|r| r.contains("/oauth/revoke") && r.contains("refresh-2"))
    );
}

#[tokio::test]
async fn a_gemini_key_lists_its_chat_models_and_answers() {
    let (urls, _) = services(None).await;
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    let a = Accounts::at(dir.path().into(), vault.clone(), true, urls).unwrap();
    let m = a.model(Arc::new(Nobody), None);
    let (tx, mut rx) = unbounded_channel();
    let key = |k: &str| AccountAsk::Key {
        provider: GEMINI.into(),
        key: Hidden(k.into()),
    };
    a.ask(key("AIzaSyWrongKey"), tx.clone());
    let got = until(&mut rx, over).await;
    let why = got.attempt.unwrap().error.unwrap();
    assert!(why.contains("Gemini didn't accept that key"), "{why}");
    assert!(vault.get(SHELF, GEMINI).is_none());

    a.ask(key(GEMINI_KEY), tx.clone());
    let got = until(&mut rx, over).await;
    assert_eq!(got.attempt.unwrap().error, None);
    assert_eq!(got.active, GEMINI);
    let ids: Vec<&str> = got.connected[0]
        .models
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    // Pro has no quota on this key and 3 Flash is closed to new keys, so
    // neither is offered, and the first that answered answers.
    assert_eq!(ids, ["gemini-3.5-flash", "gemini-3.5-flash-lite"]);
    assert_eq!(got.connected[0].model, "gemini-3.5-flash");
    assert_eq!(got.connected[0].models[0].name, "Gemini 3.5 Flash");
    assert_eq!(got.connected[0].label, "key ends Xy9z");
    assert_eq!(say(&m).await.unwrap(), "from gemini");
    // Its name means the model it answers with, not the first it lists.
    a.ask(
        AccountAsk::Use {
            provider: GEMINI.into(),
            model: "gemini-3.5-flash-lite".into(),
        },
        tx,
    );
    until(&mut rx, |a| a.connected[0].model == "gemini-3.5-flash-lite").await;
    let named = a.model(Arc::new(Nobody), Some(GEMINI.into()));
    assert_eq!(named.name(), "gemini-3.5-flash-lite");
    assert_eq!(vault.get(SHELF, GEMINI).as_deref(), Some(GEMINI_KEY));
}

#[tokio::test]
async fn a_ratings_key_rates_the_models_and_is_kept() {
    let (urls, _) = services(None).await;
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(MemVault::default());
    let a = Accounts::at(dir.path().into(), vault.clone(), true, urls).unwrap();
    let (tx, mut rx) = unbounded_channel();
    a.ask(
        AccountAsk::Key {
            provider: ANTHROPIC.into(),
            key: Hidden(CLAUDE_KEY.into()),
        },
        tx.clone(),
    );
    let got = until(&mut rx, over).await;
    let rated = |a: &thumbs_proto::Accounts, id: &str| {
        let m = a.connected[0].models.iter().find(|m| m.id == id);
        m.and_then(|m| m.rating.clone())
    };
    // Before a key, the snapshot in the tree rates them.
    assert_eq!(rated(&got, "claude-opus-5-5").unwrap().intelligence, 55.0);

    let key = |k: &str| AccountAsk::Key {
        provider: ratings::CONNECTOR.into(),
        key: Hidden(k.into()),
    };
    a.ask(key("aa_wrong"), tx.clone());
    let got = until(&mut rx, over).await;
    let why = got.attempt.unwrap().error.unwrap();
    assert!(why.contains("didn't accept that key"), "{why}");
    assert!(vault.get(ratings::CONNECTOR, "token").is_none());

    a.ask(key(RATINGS_KEY), tx);
    let got = until(&mut rx, over).await;
    assert_eq!(got.attempt.as_ref().unwrap().error, None);
    let opus = rated(&got, "claude-opus-5-5").unwrap();
    assert_eq!((opus.intelligence, opus.cost_per_task), (57.0, Some(11.5)));
    let haiku = rated(&got, "claude-haiku-5-5").unwrap();
    assert_eq!((haiku.intelligence, haiku.output), (40.0, Some(5.0)));
    assert_eq!(
        vault.get(ratings::CONNECTOR, "token").as_deref(),
        Some(RATINGS_KEY)
    );
    assert!(dir.path().join("ratings.json").is_file());
}

#[test]
fn a_key_in_the_wrong_place_is_never_sent() {
    assert!(looks_right(GEMINI, GEMINI_KEY).is_ok());
    assert!(looks_right(GEMINI, "AQ.Ab8RN6-new-style-key").is_ok());
    assert!(looks_right(GEMINI, "ya29.an-oauth-token").is_err());
    assert!(looks_right(GEMINI, CLAUDE_KEY).is_err());
    assert!(looks_right(GEMINI, "sk-proj-abc").is_err());
    assert!(looks_right(OPENAI, GEMINI_KEY).is_err());
    assert!(looks_right(ANTHROPIC, CLAUDE_KEY).is_ok());
    assert!(looks_right(OPENAI, "sk-proj-abc").is_ok());
    assert!(looks_right(OPENAI, CLAUDE_KEY).is_err());
    assert!(looks_right(ANTHROPIC, "sk-proj-abc").is_err());
    assert!(looks_right(ANTHROPIC, "sk-ant-oat01-x").is_err());
    assert!(looks_right(ANTHROPIC, "sk-ant-a b").is_err());
}

#[test]
fn a_key_chats_with_its_newest_full_size_model() {
    let v = json!({"data": [
        {"id": "gpt-6-mini", "created": 30}, {"id": "gpt-5", "created": 10},
        {"id": "gpt-6", "created": 20}, {"id": "gpt-6-audio", "created": 40},
        {"id": "whisper-1", "created": 50}, {"id": "gpt-6-2026-08-01", "created": 20},
    ]});
    let ids: Vec<String> = gpt_models(&v).into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["gpt-6", "gpt-5", "gpt-6-mini"]);
}

#[test]
fn a_session_that_names_a_model_keeps_it() {
    let mut cfg = ModelConfig::default();
    assert!(!marked(&cfg));
    mark(&mut cfg);
    assert!(marked(&cfg));
    cfg.model = "qwen".into();
    assert!(!marked(&cfg));
}
