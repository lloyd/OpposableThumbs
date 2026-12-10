//! Sign in with ChatGPT, for an open-source app on the user's own machine:
//! OAuth with PKCE in their browser, back to a loopback port, and tokens that
//! spend their plan.  https://developers.openai.com/siwc

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use thumbs_proto::{Account, Hidden};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::{Accounts, CHATGPT, message, now};

const NAME: &str = "OpposableThumbs";
/// Not a client: what a first sign-in says in place of one.
const FIRST: &str = "dynamic_agent_client";
const RESOURCE: &str = "https://api.openai.com/v1";
const SPEND: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// How long a sign-in waits on the browser.
const PATIENCE: Duration = Duration::from_secs(600);
/// How long before a token expires to renew it.
const EARLY: u64 = 300;

/// What OpenAI calls this app for the account that approved it.
#[derive(Serialize, Deserialize, Clone)]
pub struct Registration {
    client_id: String,
    subject: String,
    email: String,
}

#[derive(Serialize, Deserialize)]
struct Tokens {
    access: String,
    refresh: String,
    id: String,
    expires: u64,
}

/// What a sign-in remembers until the browser comes back.
struct Pending {
    client_id: Option<String>,
    redirect: String,
    state: String,
    nonce: String,
    verifier: String,
}

impl Accounts {
    pub(super) async fn connect_chatgpt(&self) -> anyhow::Result<u64> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let host = self.host_id()?;
        let known = self.state().saved.chatgpt.clone();
        let p = Pending {
            client_id: known.as_ref().map(|r| r.client_id.clone()),
            redirect: format!("http://127.0.0.1:{port}/auth/callback"),
            state: random()?,
            nonce: random()?,
            verifier: random()?,
        };
        let digest = ring::digest::digest(&ring::digest::SHA256, p.verifier.as_bytes());
        let challenge = B64.encode(digest);
        let mut q = vec![
            ("client_id", p.client_id.as_deref().unwrap_or(FIRST)),
            ("ext_agent_host_id", &host),
            ("response_type", "code"),
            ("redirect_uri", &p.redirect),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", &p.state),
            ("nonce", &p.nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        match &known {
            Some(r) => q.push(("login_hint", &r.email)),
            None => q.push(("agent_name_hint", NAME)),
        }
        let at = format!("{}/api/accounts/authorize", self.urls.auth);
        let url = reqwest::Url::parse_with_params(&at, &q)?;
        let id = self.state().attempts;
        self.attempt(id, |a| {
            a.state = "browser".into();
            a.url = Some(url.to_string());
        });
        let (code, client_id) = tokio::time::timeout(PATIENCE, callback(&listener, &p))
            .await
            .map_err(|_| anyhow!("nobody finished signing in. Try again when you're ready"))??;
        drop(listener);
        self.attempt(id, |a| {
            a.state = "checking".into();
            a.url = None;
        });

        let v = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &p.verifier),
                ("redirect_uri", &p.redirect),
                ("resource", RESOURCE),
            ])
            .await?
            .map_err(|(_, why)| anyhow!("ChatGPT didn't finish the sign-in: {why}"))?;
        let tokens = tokens(&v, None)?;
        let who = self.identity(&tokens.id, &client_id, &p.nonce).await?;
        let subject = who["sub"].as_str().unwrap_or_default().to_string();
        if known.is_some_and(|r| r.subject != subject) {
            bail!("that's a different ChatGPT account. Disconnect the first one to use it");
        }
        let granted = v["scope"].as_str().unwrap_or_default();
        if !granted.split(' ').any(|s| s == SPEND) {
            bail!(
                "you signed in, but didn't let thumbs use your plan. Try again and allow plan usage, or use an API key"
            );
        }
        let key = Hidden(tokens.access.clone());
        let models = self.models(CHATGPT, &key).await?;
        let (model, ms) = self.try_models(CHATGPT, &key, &models).await?;
        let email = who["email"].as_str().unwrap_or("ChatGPT").to_string();
        self.keep(CHATGPT, &serde_json::to_string(&tokens)?).await?;
        self.hold(&tokens);
        self.save(|s| {
            s.chatgpt = Some(Registration {
                client_id,
                subject,
                email: email.clone(),
            })
        })?;
        self.connected(Account {
            provider: CHATGPT.into(),
            label: email,
            model,
            models,
        })?;
        Ok(ms)
    }

    /// Makes sure the plan's token is good for a while.  Tokens rotate, so
    /// one renewal runs at a time, and a file lock holds off other processes.
    pub(super) async fn renew(&self) -> anyhow::Result<()> {
        let _one = self.renewing.lock().await;
        let good = |expires: u64| expires > now() + EARLY;
        if good(*self.expires.lock().unwrap_or_else(|e| e.into_inner())) {
            return Ok(());
        }
        let path = self.file.with_extension("lock");
        let lock = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            let f = std::fs::File::create(path)?;
            f.lock()?;
            Ok(f)
        })
        .await??;
        let kept = self.vaulted(CHATGPT).await?;
        let old: Tokens = serde_json::from_str(&kept.0).context("the saved ChatGPT sign-in")?;
        if good(old.expires) {
            self.hold(&old);
            return Ok(());
        }
        let client_id = self
            .state()
            .saved
            .chatgpt
            .as_ref()
            .map(|r| r.client_id.clone())
            .ok_or_else(|| anyhow!("ChatGPT isn't connected: sign in under Models"))?;
        let got = self
            .token(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", &old.refresh),
                ("resource", RESOURCE),
            ])
            .await?;
        let v = got.map_err(|(code, why)| match code.as_str() {
            "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused" => {
                anyhow!("your ChatGPT sign-in has ended: sign in again under Models")
            }
            _ => anyhow!("ChatGPT didn't renew the sign-in: {why}"),
        })?;
        let new = tokens(&v, Some(old))?;
        self.keep(CHATGPT, &serde_json::to_string(&new)?).await?;
        self.hold(&new);
        drop(lock);
        Ok(())
    }

    /// Ends the session at OpenAI.  The sign-in is forgotten here either way.
    pub(super) async fn revoke(&self) {
        let client_id = self
            .state()
            .saved
            .chatgpt
            .as_ref()
            .map(|r| r.client_id.clone());
        if let (Some(id), Ok(kept)) = (client_id, self.vaulted(CHATGPT).await)
            && let Ok(t) = serde_json::from_str::<Tokens>(&kept.0)
        {
            let sent = self
                .http
                .post(format!("{}/api/accounts/oauth/revoke", self.urls.auth))
                .form(&[
                    ("token", t.refresh.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", id.as_str()),
                ])
                .send()
                .await;
            if !sent.is_ok_and(|r| r.status().is_success()) {
                eprintln!(
                    "thumbs: ChatGPT didn't confirm the sign-out; check Apps in its settings"
                );
            }
        }
        *self.expires.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        *self.plan.write().unwrap_or_else(|e| e.into_inner()) = Hidden(String::new());
    }

    fn hold(&self, t: &Tokens) {
        *self.plan.write().unwrap_or_else(|e| e.into_inner()) = Hidden(t.access.clone());
        *self.expires.lock().unwrap_or_else(|e| e.into_inner()) = t.expires;
    }

    /// Posts to the token endpoint.  A refusal is its code and reason.
    async fn token(
        &self,
        form: &[(&str, &str)],
    ) -> anyhow::Result<Result<Value, (String, String)>> {
        let resp = self
            .http
            .post(format!("{}/api/accounts/oauth/token", self.urls.auth))
            .form(form)
            .send()
            .await
            .map_err(|e| anyhow!("couldn't reach ChatGPT: {}", e.without_url()))?;
        let ok = resp.status().is_success();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        if ok {
            return Ok(Ok(v));
        }
        let code = v["error"]["code"].as_str().or(v["error"].as_str());
        Ok(Err((code.unwrap_or_default().into(), message(&v))))
    }

    /// The ID token's claims, once it proves to be OpenAI's and for us.
    async fn identity(&self, jwt: &str, client_id: &str, nonce: &str) -> anyhow::Result<Value> {
        let url = format!("{}/.well-known/jwks.json", self.urls.auth);
        let keys = self.http.get(url).send().await?.text().await?;
        let claims = verify(jwt, &serde_json::from_str(&keys)?)?;
        let aud = match &claims["aud"] {
            Value::Array(a) => a.iter().any(|x| x == client_id),
            a => a == client_id,
        };
        let iss = claims["iss"] == self.urls.auth.as_str();
        let fresh = claims["exp"].as_u64().is_some_and(|e| e > now());
        if !aud || !iss || !fresh || claims["nonce"] != nonce {
            bail!("the sign-in that came back wasn't the one thumbs started");
        }
        Ok(claims)
    }

    /// This machine, to OpenAI: random, and the same from then on.
    fn host_id(&self) -> anyhow::Result<String> {
        let kept = self.state().saved.host_id.clone();
        if !kept.is_empty() {
            return Ok(kept);
        }
        let mut b = [0u8; 16];
        fill(&mut b)?;
        b[6] = b[6] & 0x0f | 0x40;
        b[8] = b[8] & 0x3f | 0x80;
        let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let id = format!(
            "urn:uuid:{}-{}-{}-{}-{}",
            &h[..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..]
        );
        self.save(|s| s.host_id = id.clone())?;
        Ok(id)
    }
}

fn fill(b: &mut [u8]) -> anyhow::Result<()> {
    ring::rand::SystemRandom::new()
        .fill(b)
        .map_err(|_| anyhow!("no random numbers"))
}

fn random() -> anyhow::Result<String> {
    let mut b = [0u8; 32];
    fill(&mut b)?;
    Ok(B64.encode(b))
}

/// A token response.  A renewal may leave out what hasn't changed.
fn tokens(v: &Value, old: Option<Tokens>) -> anyhow::Result<Tokens> {
    let s = |k: &str| v[k].as_str().map(str::to_string);
    let (refresh, id) = old.map(|o| (o.refresh, o.id)).unzip();
    let missing = |what| move || anyhow!("ChatGPT sent no {what} token");
    Ok(Tokens {
        access: s("access_token").ok_or_else(missing("access"))?,
        refresh: s("refresh_token")
            .or(refresh)
            .ok_or_else(missing("refresh"))?,
        id: s("id_token").or(id).ok_or_else(missing("ID"))?,
        expires: now() + v["expires_in"].as_u64().unwrap_or(3600),
    })
}

/// Checks an RS256 JWT against a key set, and returns its claims.
fn verify(jwt: &str, keys: &Value) -> anyhow::Result<Value> {
    let bad = || anyhow!("the sign-in's ID token isn't valid");
    let (signed, sig) = jwt.rsplit_once('.').ok_or_else(bad)?;
    let (head, body) = signed.split_once('.').ok_or_else(bad)?;
    let json =
        |part: &str| -> anyhow::Result<Value> { Ok(serde_json::from_slice(&B64.decode(part)?)?) };
    let head = json(head)?;
    if head["alg"] != "RS256" {
        return Err(bad());
    }
    let key = keys["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["kid"] == head["kid"] && k["kty"] == "RSA")
        .ok_or_else(bad)?;
    let part = |k: &str| B64.decode(key[k].as_str().unwrap_or_default());
    let (n, e) = (part("n")?, part("e")?);
    ring::signature::RsaPublicKeyComponents { n, e }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &B64.decode(sig)?,
        )
        .map_err(|_| bad())?;
    json(body)
}

/// Waits for the browser to come back, and returns the code and the client it
/// was issued to.  A request that isn't this sign-in's is turned away.
async fn callback(listener: &TcpListener, p: &Pending) -> anyhow::Result<(String, String)> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let read = tokio::time::timeout(Duration::from_secs(5), target(&mut sock)).await;
        let Ok(Some(target)) = read else {
            continue;
        };
        let url = reqwest::Url::parse(&format!("http://127.0.0.1{target}"));
        let Some(url) = url.ok().filter(|u| u.path() == "/auth/callback") else {
            answer(&mut sock, "404 Not Found", "Nothing here.").await;
            continue;
        };
        let get = |k: &str| {
            url.query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
        };
        if get("state").as_deref() != Some(&p.state) {
            answer(
                &mut sock,
                "400 Bad Request",
                "That isn't the sign-in thumbs started.",
            )
            .await;
            continue;
        }
        if let Some(e) = get("error") {
            answer(&mut sock, "200 OK", "Not connected. Go back to thumbs.").await;
            if e == "access_denied" {
                bail!("you didn't approve the sign-in");
            }
            bail!(
                "ChatGPT stopped the sign-in: {}",
                get("error_description").unwrap_or(e)
            );
        }
        let issued = get("client_id").filter(|c| c != FIRST);
        let client = match (&p.client_id, issued) {
            (Some(had), Some(got)) if *had != got => Err("ChatGPT answered for another app"),
            (Some(had), _) => Ok(had.clone()),
            (None, Some(got)) => Ok(got),
            (None, None) => Err("ChatGPT didn't finish registering thumbs"),
        };
        let (Some(code), Ok(client)) = (get("code"), &client) else {
            answer(&mut sock, "200 OK", "Not connected. Go back to thumbs.").await;
            bail!("{}", client.err().unwrap_or("ChatGPT sent no sign-in code"));
        };
        answer(&mut sock, "200 OK", "Signed in. Go back to thumbs.").await;
        return Ok((code, client.clone()));
    }
}

/// The path a browser asked for.
async fn target(sock: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
        match sock.read(&mut chunk).await.ok()? {
            0 => break,
            n => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut words = text.lines().next()?.split(' ');
    (words.next()? == "GET").then(|| words.next().map(str::to_string))?
}

async fn answer(sock: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>thumbs</title>\
         <body style=\"margin:20vh auto;text-align:center;background:#F4F1E9;color:#202722;font:20px -apple-system,sans-serif\">{text}"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all((head + &body).as_bytes()).await;
    let _ = sock.shutdown().await;
}
