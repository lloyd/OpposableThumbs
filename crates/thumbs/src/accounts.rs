//! The model accounts a user connects: an Anthropic, OpenAI or Gemini API
//! key, or a ChatGPT plan.  Keys and tokens live in the vault (rule 28); which account
//! answers, and with which model, is in `~/.thumbs/accounts.json`.  A config
//! that names a model wins, and then none of this is used.

mod chatgpt;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thumbs_core::{ChatMessage, ChatRequest, ChatResponse, Model, ModelConfig, Role};
use thumbs_model::{ModelSettings, Responses, Token};
use thumbs_proto::{Account, AccountAsk, Attempt, FoundKey, Hidden, ModelChoice, ServerMsg};
use thumbs_script::auth::Vault;
use thumbs_script::connect::Net;
use thumbs_script::net::RealNet;

use crate::providers::{self, Offered, Provider};
use crate::ratings::{self, Ratings};
use tokio::sync::mpsc::UnboundedSender;

pub const ANTHROPIC: &str = "anthropic";
pub const OPENAI: &str = "openai";
pub const CHATGPT: &str = "chatgpt";
pub const GEMINI: &str = "gemini";

/// Marks a model config nobody chose, which a connected account answers for.
const MARK: &str = "account";
/// The vault's shelf for these.  No adapter can have this name, so no script
/// can spend a key.
const SHELF: &str = "@model";
/// How an API key's label starts; its last characters follow.
const KEY_ENDS: &str = "key ends ";
/// The Claude models to answer with, best first.  Others follow as listed.
const CLAUDE: &[&str] = &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];

/// Leaves the model to the connected account.
pub fn mark(cfg: &mut ModelConfig) {
    cfg.extra.insert(MARK.into(), true.into());
}

/// Whether the account answers for `cfg`: a session that names its own model
/// keeps it.
pub fn marked(cfg: &ModelConfig) -> bool {
    let d = ModelConfig::default();
    cfg.extra.get(MARK) == Some(&Value::Bool(true))
        && (&cfg.kind, &cfg.base_url, &cfg.model) == (&d.kind, &d.base_url, &d.model)
}

/// Where each service is, so a test can stand in for it.
#[derive(Clone)]
struct Urls {
    anthropic: String,
    openai: String,
    gemini: String,
    auth: String,
    local: String,
    /// Artificial Analysis, when a test stands in for it.
    ratings: Option<String>,
}

impl Default for Urls {
    fn default() -> Urls {
        Urls {
            anthropic: "https://api.anthropic.com".into(),
            openai: "https://api.openai.com/v1".into(),
            gemini: "https://generativelanguage.googleapis.com".into(),
            auth: "https://auth.openai.com".into(),
            local: ModelConfig::default().base_url,
            ratings: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Saved {
    active: String,
    accounts: Vec<Account>,
    /// Keys in the shell the user doesn't want offered, by provider.
    ignored: Vec<String>,
    /// This machine, to OpenAI.
    host_id: String,
    chatgpt: Option<chatgpt::Registration>,
    /// The model picked of each configured provider, by its name.
    picks: BTreeMap<String, String>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    /// Counts up as what answers changes, so sessions rebuild their model.
    turn: u64,
    /// Keys read from the vault, which may put up a dialog.
    keys: HashMap<String, Hidden>,
    attempt: Option<Attempt>,
    attempts: u64,
    task: Option<tokio::task::AbortHandle>,
    clients: Vec<UnboundedSender<ServerMsg>>,
    found: Option<Vec<(FoundKey, Hidden)>>,
    local: bool,
    /// What each configured provider serves, or why it couldn't say.
    offered: BTreeMap<String, Result<Vec<Offered>, String>>,
}

/// Takes a provider and how its key ends, if it has one.
type KeysHook = Box<dyn Fn(&str, Option<String>) + Send + Sync>;

pub struct Accounts {
    managed: bool,
    file: PathBuf,
    vault: Arc<dyn Vault>,
    http: reqwest::Client,
    /// What the connectors that check keys go out on.
    net: Arc<dyn Net>,
    /// Told each API key's last characters, so a question about spend knows
    /// which key is meant.
    keys_hook: Mutex<Option<KeysHook>>,
    urls: Urls,
    state: Mutex<State>,
    /// How Artificial Analysis rates each model, for `/model` to sort by.
    ratings: Mutex<Ratings>,
    /// The plan's access token, which is renewed under whoever uses it.
    plan: Token,
    expires: Mutex<u64>,
    renewing: tokio::sync::Mutex<()>,
    /// `[model_providers]`, which answer before any account.
    providers: RwLock<Vec<Provider>>,
    /// The config's `model`, when nobody has picked one since.
    default_pick: RwLock<Option<String>>,
    /// False while the providers are still listing their models.
    ready: tokio::sync::watch::Sender<bool>,
}

impl Accounts {
    pub fn new(
        dir: PathBuf,
        vault: Arc<dyn Vault>,
        managed: bool,
    ) -> anyhow::Result<Arc<Accounts>> {
        Accounts::at(dir, vault, managed, Urls::default())
    }

    fn at(
        dir: PathBuf,
        vault: Arc<dyn Vault>,
        managed: bool,
        urls: Urls,
    ) -> anyhow::Result<Arc<Accounts>> {
        let file = dir.join("accounts.json");
        let ratings = Mutex::new(Ratings::load(dir.join("ratings.json")));
        let saved = match std::fs::read_to_string(&file) {
            Ok(t) => serde_json::from_str(&t)
                .with_context(|| format!("can't parse {}", file.display()))?,
            Err(_) => Saved::default(),
        };
        Ok(Arc::new(Accounts {
            managed,
            file,
            vault,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            net: Arc::new(RealNet::new().map_err(|e| anyhow!(e))?),
            keys_hook: Mutex::new(None),
            ratings,
            urls,
            state: Mutex::new(State {
                saved,
                ..State::default()
            }),
            plan: Arc::new(RwLock::new(Hidden(String::new()))),
            expires: Mutex::new(0),
            renewing: tokio::sync::Mutex::new(()),
            providers: RwLock::new(Vec::new()),
            default_pick: RwLock::new(None),
            ready: tokio::sync::watch::channel(true).0,
        }))
    }

    /// Takes the config's providers and its `model`, and lists what each
    /// provider serves.  Needs a tokio runtime.
    pub fn configure(self: &Arc<Self>, providers: Vec<Provider>, pick: Option<String>) {
        *self.default_pick.write().unwrap_or_else(|e| e.into_inner()) = pick;
        if providers.is_empty() {
            return;
        }
        *self.providers.write().unwrap_or_else(|e| e.into_inner()) = providers.clone();
        self.ready.send_replace(false);
        let me = self.clone();
        tokio::spawn(async move {
            let listed = futures_util::future::join_all(providers.iter().map(|p| async move {
                let offered = p.offered().await.map_err(|e| format!("{e:#}"));
                if let Err(e) = &offered {
                    eprintln!("thumbs: [model_providers.{}] {e}", p.name);
                }
                (p.name.clone(), offered)
            }))
            .await;
            {
                let mut s = me.state();
                s.offered = listed.into_iter().collect();
                s.turn += 1;
            }
            me.ready.send_replace(true);
            me.tell();
        });
    }

    fn provider(&self, name: &str) -> Option<Provider> {
        let ps = self.providers.read().unwrap_or_else(|e| e.into_inner());
        ps.iter().find(|p| p.name == name).cloned()
    }

    /// Each provider and account with the models it serves, configured
    /// providers first, for choosing among them.
    fn menu(s: &State) -> Vec<(String, Vec<Offered>)> {
        let mut out: Vec<(String, Vec<Offered>)> = s
            .offered
            .iter()
            .filter_map(|(n, r)| Some((n.clone(), r.as_ref().ok()?.clone())))
            .collect();
        for a in &s.saved.accounts {
            if s.offered.contains_key(&a.provider) {
                continue;
            }
            // The account's own pick goes first, so its name means that model.
            let mut picked: Vec<&ModelChoice> = a.models.iter().collect();
            picked.sort_by_key(|m| m.id != a.model);
            let models = picked
                .into_iter()
                .map(|m| Offered {
                    id: m.id.clone(),
                    name: m.name.clone(),
                    base_url: None,
                    wire: None,
                })
                .collect();
            out.push((a.provider.clone(), models));
        }
        out
    }

    /// Which provider and model answer: the session's pick, then the one
    /// picked last, then the config's `model`, then the first configured.
    fn choose(&self, session: Option<&str>) -> Option<(u64, String, String)> {
        let s = self.state();
        let menu = Accounts::menu(&s);
        let pairs = menu.iter().map(|(p, l)| (p.as_str(), l.as_slice()));
        let var = |k: &str| std::env::var(k).ok();
        let resolved = |name: &str| providers::resolve(name, pairs.clone(), var);
        if let Some((p, m)) = session.and_then(resolved) {
            return Some((s.turn, p, m));
        }
        let active = &s.saved.active;
        if let Some((_, list)) = menu.iter().find(|(p, _)| p == active) {
            let model = match s.offered.contains_key(active) {
                true => s
                    .saved
                    .picks
                    .get(active)
                    .filter(|m| list.iter().any(|o| &o.id == *m))
                    .cloned()
                    .or_else(|| list.first().map(|o| o.id.clone())),
                false => s
                    .saved
                    .accounts
                    .iter()
                    .find(|a| &a.provider == active)
                    .map(|a| a.model.clone()),
            };
            if let Some(m) = model {
                return Some((s.turn, active.clone(), m));
            }
        }
        let pick = self
            .default_pick
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((p, m)) = pick.as_deref().and_then(resolved) {
            return Some((s.turn, p, m));
        }
        s.offered.iter().find_map(|(p, r)| {
            let first = r.as_ref().ok()?.first()?;
            Some((s.turn, p.clone(), first.id.clone()))
        })
    }

    /// Whether some provider or account has a model by `name`.
    fn serves(&self, name: &str) -> bool {
        let s = self.state();
        let menu = Accounts::menu(&s);
        let pairs = menu.iter().map(|(p, l)| (p.as_str(), l.as_slice()));
        providers::resolve(name, pairs, |k| std::env::var(k).ok()).is_some()
    }

    /// A configured provider's model, built.
    fn build_configured(&self, provider: &str, model: &str) -> anyhow::Result<Arc<dyn Model>> {
        let p = self
            .provider(provider)
            .ok_or_else(|| anyhow!("no provider {provider:?} in the config"))?;
        let offered = self
            .state()
            .offered
            .get(provider)
            .and_then(|r| r.as_ref().ok()?.iter().find(|o| o.id == model).cloned());
        let o = offered.ok_or_else(|| anyhow!("{provider} doesn't serve {model}"))?;
        thumbs_model::from_settings(&p.settings(&o))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Answers a client's ask.  Needs a tokio runtime.
    pub fn ask(self: &Arc<Self>, ask: AccountAsk, client: UnboundedSender<ServerMsg>) {
        {
            let mut s = self.state();
            if !s.clients.iter().any(|c| c.same_channel(&client)) {
                s.clients.push(client.clone());
            }
        }
        let me = self.clone();
        match ask {
            AccountAsk::Status => {
                tokio::spawn(async move { me.look().await });
            }
            AccountAsk::Key { provider, key } if provider == ratings::CONNECTOR => {
                self.start(provider, async move { me.connect_ratings(key).await })
            }
            AccountAsk::Key { provider, key } => self.start(provider.clone(), async move {
                me.connect_key(&provider, key).await
            }),
            AccountAsk::Found { provider } => {
                let key = self
                    .state()
                    .found
                    .iter()
                    .flatten()
                    .find(|(f, _)| f.provider == provider)
                    .map(|(_, k)| k.clone());
                self.start(provider.clone(), async move {
                    let key =
                        key.ok_or_else(|| anyhow!("that key isn't in your shell any more"))?;
                    me.connect_key(&provider, key).await
                });
            }
            AccountAsk::SignIn => {
                self.start(CHATGPT.into(), async move { me.connect_chatgpt().await })
            }
            AccountAsk::Stop => {
                {
                    let mut s = self.state();
                    if let Some(t) = s.task.take() {
                        t.abort();
                    }
                    s.attempt = None;
                }
                self.tell();
            }
            AccountAsk::Ignore { provider } => {
                self.change(client, |s| {
                    if !s.ignored.contains(&provider) {
                        s.ignored.push(provider);
                    }
                });
            }
            AccountAsk::Use { provider, model } if self.provider(&provider).is_some() => {
                self.change(client, |s| {
                    s.picks.insert(provider.clone(), model);
                    s.active = provider;
                });
            }
            AccountAsk::Use { provider, model } => {
                self.change(client, |s| {
                    let Some(a) = s.accounts.iter_mut().find(|a| a.provider == provider) else {
                        return;
                    };
                    if a.models.iter().any(|m| m.id == model) {
                        a.model = model;
                    }
                    s.active = provider;
                });
            }
            AccountAsk::Remove { provider } => {
                tokio::spawn(async move {
                    if let Err(e) = me.remove(&provider).await {
                        let _ = client.send(ServerMsg::Error {
                            message: format!("{e:#}"),
                        });
                    }
                    me.tell();
                });
            }
        }
    }

    /// Makes a change, keeps it and tells everyone.
    fn change(&self, client: UnboundedSender<ServerMsg>, f: impl FnOnce(&mut Saved)) {
        if let Err(e) = self.save(f) {
            let _ = client.send(ServerMsg::Error {
                message: format!("{e:#}"),
            });
        }
        self.tell();
    }

    fn save(&self, f: impl FnOnce(&mut Saved)) -> anyhow::Result<()> {
        let mut s = self.state();
        let mut next = s.saved.clone();
        f(&mut next);
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.file.with_extension("tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let text = serde_json::to_string_pretty(&next)?;
        std::io::Write::write_all(&mut opts.open(&tmp)?, text.as_bytes())?;
        std::fs::rename(&tmp, &self.file)
            .with_context(|| format!("can't write {}", self.file.display()))?;
        s.saved = next;
        s.turn += 1;
        drop(s);
        self.tell_keys();
        Ok(())
    }

    pub fn on_keys(&self, hook: KeysHook) {
        *self.keys_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
        self.tell_keys();
    }

    fn tell_keys(&self) {
        let accounts = self.state().saved.accounts.clone();
        let hook = self.keys_hook.lock().unwrap_or_else(|e| e.into_inner());
        let Some(hook) = hook.as_ref() else { return };
        for provider in [ANTHROPIC, OPENAI] {
            let a = accounts.iter().find(|a| a.provider == provider);
            hook(
                provider,
                a.and_then(|a| a.label.strip_prefix(KEY_ENDS))
                    .map(str::to_string),
            );
        }
    }

    /// What a client may know: everything but the keys.
    fn status(&self) -> thumbs_proto::Accounts {
        let chosen = self.choose(None);
        let s = self.state();
        let has = |p: &str| s.saved.accounts.iter().any(|a| a.provider == p);
        let mut connected: Vec<Account> = s
            .offered
            .iter()
            .map(|(name, r)| {
                let list = r.as_ref().map(Vec::as_slice).unwrap_or_default();
                let model = match &chosen {
                    Some((_, p, m)) if p == name => m.clone(),
                    _ => s
                        .saved
                        .picks
                        .get(name)
                        .cloned()
                        .or_else(|| list.first().map(|o| o.id.clone()))
                        .unwrap_or_default(),
                };
                Account {
                    provider: name.clone(),
                    label: match r {
                        Ok(_) => "from your config".into(),
                        Err(e) => format!("unreachable: {e}"),
                    },
                    model,
                    models: list
                        .iter()
                        .map(|o| ModelChoice {
                            id: o.id.clone(),
                            name: o.name.clone(),
                            ..ModelChoice::default()
                        })
                        .collect(),
                }
            })
            .collect();
        connected.extend(
            s.saved
                .accounts
                .iter()
                .filter(|a| !s.offered.contains_key(&a.provider))
                .cloned(),
        );
        let rated = self.ratings.lock().unwrap_or_else(|e| e.into_inner());
        for m in connected.iter_mut().flat_map(|a| a.models.iter_mut()) {
            m.rating = rated.get(&m.id);
        }
        drop(rated);
        thumbs_proto::Accounts {
            managed: self.managed,
            local: s.local,
            active: chosen.map(|(_, p, _)| p).unwrap_or_default(),
            connected,
            found: s
                .found
                .iter()
                .flatten()
                .map(|(f, _)| f.clone())
                .filter(|f| !has(&f.provider) && !s.saved.ignored.contains(&f.provider))
                .collect(),
            attempt: s.attempt.clone(),
        }
    }

    fn tell(&self) {
        let msg = ServerMsg::Accounts(Box::new(self.status()));
        self.state().clients.retain(|c| c.send(msg.clone()).is_ok());
    }

    /// Looks for a local model and for keys in the shell, then says what
    /// there is.
    async fn look(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.rate().await });
        if !self.managed {
            return self.tell();
        }
        let probe = self
            .http
            .get(format!("{}/models", self.urls.local))
            .timeout(Duration::from_millis(500))
            .send()
            .await;
        let local = match probe {
            Ok(r) => r.text().await.is_ok_and(|t| t.contains("\"data\"")),
            Err(_) => false,
        };
        let looked = {
            let mut s = self.state();
            s.local = local;
            s.found.is_some()
        };
        self.tell();
        if !looked {
            let found = shell_keys().await;
            self.state().found = Some(found);
            self.tell();
        }
    }

    /// Reads Artificial Analysis's ratings again, when it's time and the
    /// connector has a key.  A read that fails is said in the log and tried
    /// again later; the snapshot answers meanwhile.
    async fn rate(&self) {
        let due = {
            let mut r = self.ratings.lock().unwrap_or_else(|e| e.into_inner());
            r.due(now())
        };
        if !due {
            return;
        }
        let vault = self.vault.clone();
        let has = tokio::task::spawn_blocking(move || vault.get(ratings::CONNECTOR, "token"));
        if !matches!(has.await, Ok(Some(_))) {
            return;
        }
        match self.read_ratings(self.vault.clone()).await {
            Ok(pages) => self.keep_ratings(&pages),
            Err(e) => eprintln!("thumbs: model ratings: {e:#}"),
        }
    }

    fn keep_ratings(&self, pages: &[Value]) {
        let kept = {
            let mut r = self.ratings.lock().unwrap_or_else(|e| e.into_inner());
            r.take(pages, now())
        };
        if let Err(e) = kept {
            eprintln!("thumbs: couldn't keep the model ratings: {e}");
        }
        self.tell();
    }

    /// Every page of Artificial Analysis's free list, signed with what
    /// `vault` holds for the connector.
    async fn read_ratings(&self, vault: Arc<dyn Vault>) -> anyhow::Result<Vec<Value>> {
        let mut pages = Vec::new();
        for page in 1..=10 {
            let (status, body) = thumbs_script::packed::run(
                ratings::CONNECTOR,
                "models",
                serde_json::json!({"page": page}),
                vault.clone(),
                self.urls.ratings.as_deref(),
                self.net.clone(),
            )
            .await
            .map_err(|e| anyhow!("couldn't reach Artificial Analysis: {e}"))?;
            match status {
                200 => {}
                401 | 403 => bail!(
                    "Artificial Analysis didn't accept that key. Check it was copied whole and is still active."
                ),
                _ => bail!("Artificial Analysis answered {status}: {}", message(&body)),
            }
            let more = body["pagination"]["has_more"].as_bool() == Some(true);
            pages.push(body);
            if !more {
                break;
            }
        }
        Ok(pages)
    }

    /// Checks an Artificial Analysis key by reading the ratings with it,
    /// and keeps both.
    async fn connect_ratings(&self, key: Hidden) -> anyhow::Result<u64> {
        let started = Instant::now();
        let key = key.0.trim().to_string();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_graphic()) {
            bail!("that key has a space or line break in it: copy it again");
        }
        let trial = thumbs_script::auth::MemVault::default();
        trial
            .set(ratings::CONNECTOR, "token", &key)
            .map_err(|e| anyhow!(e))?;
        let pages = self.read_ratings(Arc::new(trial)).await?;
        let vault = self.vault.clone();
        tokio::task::spawn_blocking(move || vault.set(ratings::CONNECTOR, "token", &key))
            .await?
            .map_err(|e| anyhow!("couldn't save it: {e}"))?;
        self.keep_ratings(&pages);
        Ok(started.elapsed().as_millis() as u64)
    }

    /// Runs an attempt to connect, in place of any other under way.
    fn start(
        self: &Arc<Self>,
        provider: String,
        work: impl Future<Output = anyhow::Result<u64>> + Send + 'static,
    ) {
        let id = {
            let mut s = self.state();
            if let Some(t) = s.task.take() {
                t.abort();
            }
            s.attempts += 1;
            s.attempt = Some(Attempt {
                id: s.attempts,
                provider,
                state: "checking".into(),
                ..Attempt::default()
            });
            s.attempts
        };
        self.tell();
        let me = self.clone();
        let task = tokio::spawn(async move {
            let r = work.await;
            me.attempt(id, |a| match r {
                Ok(ms) => {
                    a.state = "done".into();
                    a.ms = Some(ms);
                }
                Err(e) => {
                    a.state = "failed".into();
                    a.error = Some(format!("{e:#}"));
                }
            });
        });
        self.state().task = Some(task.abort_handle());
    }

    /// Updates attempt `id`, if it's still the one under way.
    fn attempt(&self, id: u64, f: impl FnOnce(&mut Attempt)) {
        match &mut self.state().attempt {
            Some(a) if a.id == id => f(a),
            _ => return,
        }
        self.tell();
    }

    async fn connect_key(&self, provider: &str, key: Hidden) -> anyhow::Result<u64> {
        let key = Hidden(key.0.trim().to_string());
        looks_right(provider, &key.0)?;
        let mut models = self.models(provider, &key).await?;
        let (model, ms) = match provider {
            GEMINI => self.sort_out(provider, &key, &mut models).await?,
            _ => self.try_models(provider, &key, &models).await?,
        };
        self.keep(provider, &key.0).await?;
        self.connected(Account {
            provider: provider.into(),
            label: format!("{KEY_ENDS}{}", ends(&key.0)),
            model,
            models,
        })?;
        Ok(ms)
    }

    /// Adds or replaces an account, and answers with it.
    fn connected(&self, mut a: Account) -> anyhow::Result<()> {
        self.save(|s| {
            if let Some(old) = s.accounts.iter().find(|o| o.provider == a.provider)
                && a.models.iter().any(|m| m.id == old.model)
            {
                a.model = old.model.clone();
            }
            s.active = a.provider.clone();
            s.accounts.retain(|o| o.provider != a.provider);
            s.accounts.push(a);
            s.accounts.sort_by(|a, b| a.provider.cmp(&b.provider));
        })
    }

    /// Keeps a secret in the vault and in hand.
    async fn keep(&self, provider: &str, value: &str) -> anyhow::Result<()> {
        let (vault, p, v) = (self.vault.clone(), provider.to_string(), value.to_string());
        tokio::task::spawn_blocking(move || vault.set(SHELF, &p, &v))
            .await?
            .map_err(|e| anyhow!("couldn't save it: {e}"))?;
        self.state()
            .keys
            .insert(provider.into(), Hidden(value.into()));
        Ok(())
    }

    async fn key(&self, provider: &str) -> anyhow::Result<Hidden> {
        if let Some(k) = self.state().keys.get(provider) {
            return Ok(k.clone());
        }
        let k = self.vaulted(provider).await?;
        self.state().keys.insert(provider.into(), k.clone());
        Ok(k)
    }

    async fn vaulted(&self, provider: &str) -> anyhow::Result<Hidden> {
        let (vault, p) = (self.vault.clone(), provider.to_string());
        let (got, locked) = tokio::task::spawn_blocking(move || {
            let got = vault.get(SHELF, &p);
            let locked = if got.is_none() { vault.locked() } else { None };
            (got, locked)
        })
        .await?;
        if let Some(e) = locked {
            return Err(anyhow!("thumbs couldn't unlock its vault: {e}"));
        }
        got.map(Hidden).ok_or_else(|| {
            anyhow!(
                "the {} sign-in isn't in the vault: connect it again under Models",
                brand(provider)
            )
        })
    }

    async fn remove(&self, provider: &str) -> anyhow::Result<()> {
        if provider == CHATGPT {
            self.revoke().await;
        }
        let (vault, p) = (self.vault.clone(), provider.to_string());
        tokio::task::spawn_blocking(move || vault.remove(SHELF, &p))
            .await?
            .map_err(|e| anyhow!("couldn't remove it: {e}"))?;
        self.state().keys.remove(provider);
        self.save(|s| {
            s.accounts.retain(|a| a.provider != provider);
            if provider == CHATGPT {
                s.chatgpt = None;
            }
            if s.active == provider {
                s.active = s
                    .accounts
                    .first()
                    .map(|a| a.provider.clone())
                    .unwrap_or_default();
            }
        })
    }

    /// The models a key or token can use, the one to start with first.
    async fn models(&self, provider: &str, key: &Hidden) -> anyhow::Result<Vec<ModelChoice>> {
        let (connector, at) = match provider {
            ANTHROPIC => (ANTHROPIC, self.urls.anthropic.as_str()),
            GEMINI => (GEMINI, self.urls.gemini.as_str()),
            _ => (OPENAI, self.urls.openai.trim_end_matches("/v1")),
        };
        // Only a test's services are anywhere but where the connector says.
        let base = at.starts_with("http://127.0.0.1").then_some(at);
        let (status, v) = thumbs_script::packed::models(connector, &key.0, base, self.net.clone())
            .await
            .map_err(|e| anyhow!("couldn't reach {}: {e}", brand(provider)))?;
        match status {
            200 => {}
            400 if message(&v).contains("API key not valid") => bail!(
                "{} didn't accept that key. Check it was copied whole and is still active.",
                brand(provider)
            ),
            401 | 403 => bail!(
                "{} didn't accept that key. Check it was copied whole and is still active.",
                brand(provider)
            ),
            _ => bail!("{} answered {status}: {}", brand(provider), message(&v)),
        }
        let models = match provider {
            ANTHROPIC => claude_models(&v),
            CHATGPT => plan_models(&v),
            GEMINI => gemini_models(&v),
            _ => gpt_models(&v),
        };
        if models.is_empty() {
            bail!("{} lists no models this account can use", brand(provider));
        }
        Ok(models)
    }

    /// Asks a model something small, to know it answers.  A listed model can
    /// still be out of reach, so the first few get a chance.
    async fn try_models(
        &self,
        provider: &str,
        key: &Hidden,
        models: &[ModelChoice],
    ) -> anyhow::Result<(String, u64)> {
        let mut last = anyhow!("no model answered");
        for m in models.iter().take(3) {
            let started = Instant::now();
            let token = Arc::new(RwLock::new(key.clone()));
            let req = ChatRequest {
                messages: vec![
                    ChatMessage::new(Role::System, "Answer in one word."),
                    ChatMessage::new(Role::User, "Say ok."),
                ],
                tools: vec![],
            };
            match self
                .build(provider, &m.id, token, Some(64))?
                .complete(&req, &mut |_| {})
                .await
            {
                Ok(_) => return Ok((m.id.clone(), started.elapsed().as_millis() as u64)),
                Err(e) => last = plain(provider, e),
            }
        }
        Err(last)
    }

    /// Asks every model at once, and keeps the ones the key can use.  A
    /// Gemini key lists models it can't: some are closed to new keys and
    /// some have no free quota, and each says so slowly, as a 429 is tried
    /// again for a minute.  One that's only slow stays.
    async fn sort_out(
        &self,
        provider: &str,
        key: &Hidden,
        models: &mut Vec<ModelChoice>,
    ) -> anyhow::Result<(String, u64)> {
        let tries = models.iter().map(|m| async move {
            let r = tokio::time::timeout(TRY_FOR, self.say_ok(provider, key, &m.id)).await;
            match r {
                Ok(Ok(ms)) => Fit::Answered(ms),
                Ok(Err(e)) if closed(&e) => Fit::Closed(e),
                Ok(Err(_)) | Err(_) => Fit::Unsure,
            }
        });
        let fits = futures_util::future::join_all(tries).await;
        let first = models.iter().zip(&fits).find_map(|(m, f)| match f {
            Fit::Answered(ms) => Some((m.id.clone(), *ms)),
            _ => None,
        });
        let Some(first) = first else {
            let why = fits.into_iter().find_map(|f| match f {
                Fit::Closed(e) => Some(e),
                _ => None,
            });
            return Err(plain(
                provider,
                why.unwrap_or_else(|| anyhow!("no model answered in time")),
            ));
        };
        let mut fits = fits.iter();
        models.retain(|_| !matches!(fits.next(), Some(Fit::Closed(_))));
        Ok(first)
    }

    /// Asks a model something small, and how long it took.
    async fn say_ok(&self, provider: &str, key: &Hidden, model: &str) -> anyhow::Result<u64> {
        let started = Instant::now();
        let token = Arc::new(RwLock::new(key.clone()));
        let req = ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "Answer in one word."),
                ChatMessage::new(Role::User, "Say ok."),
            ],
            tools: vec![],
        };
        self.build(provider, model, token, Some(64))?
            .complete(&req, &mut |_| {})
            .await?;
        Ok(started.elapsed().as_millis() as u64)
    }

    fn build(
        &self,
        provider: &str,
        model: &str,
        token: Token,
        max_tokens: Option<u32>,
    ) -> anyhow::Result<Arc<dyn Model>> {
        if provider == GEMINI {
            let key = token.read().unwrap_or_else(|e| e.into_inner()).clone();
            // Gemini speaks chat completions as OpenAI does, with its thought
            // signatures carried on the tool calls.
            return thumbs_model::from_settings(&ModelSettings {
                kind: "openai".into(),
                base_url: format!("{}/v1beta/openai", self.urls.gemini),
                model: model.into(),
                api_key: Some(key),
                max_tokens,
                ..ModelSettings::default()
            });
        }
        if provider != ANTHROPIC {
            let plan = provider == CHATGPT;
            return Ok(Arc::new(Responses::new(
                &self.urls.openai,
                model,
                token,
                plan,
            )?));
        }
        let key = token.read().unwrap_or_else(|e| e.into_inner()).clone();
        thumbs_model::from_settings(&ModelSettings {
            kind: "anthropic".into(),
            base_url: self.urls.anthropic.clone(),
            model: model.into(),
            api_key: Some(key),
            max_tokens,
            ..ModelSettings::default()
        })
    }

    /// A model that answers with whatever provider or account is picked
    /// when it's called, `pick` first, and with `local` when there's none.
    pub fn model(self: &Arc<Self>, local: Arc<dyn Model>, pick: Option<String>) -> Arc<dyn Model> {
        Arc::new(Connected {
            accounts: self.clone(),
            local,
            pick,
            built: Mutex::new(None),
        })
    }
}

/// One session's model.  The client it builds holds that session's thinking,
/// so it lasts until the account changes.
struct Connected {
    accounts: Arc<Accounts>,
    local: Arc<dyn Model>,
    /// The session's own choice, by name.
    pick: Option<String>,
    built: Mutex<Option<(u64, Arc<dyn Model>)>>,
}

#[async_trait]
impl Model for Connected {
    fn name(&self) -> String {
        match self.accounts.choose(self.pick.as_deref()) {
            Some((_, _, model)) => model,
            None => self.local.name(),
        }
    }

    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        let mut ready = self.accounts.ready.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(30), ready.wait_for(|r| *r)).await;
        // A name nothing serves is a mistake to say, as Claude Code says it,
        // not a reason to answer with some other model.
        if let Some(name) = &self.pick
            && !self.accounts.serves(name)
        {
            bail!("no provider serves a model named {name:?}; /model lists the ones they do");
        }
        let Some((turn, provider, model)) = self.accounts.choose(self.pick.as_deref()) else {
            return self
                .local
                .complete(req, on_delta)
                .await
                .context("no model is connected, and the local one didn't answer");
        };
        let configured = self.accounts.provider(&provider).is_some();
        if provider == CHATGPT && !configured {
            self.accounts.renew().await?;
        }
        let cached = || {
            let built = self.built.lock().unwrap_or_else(|e| e.into_inner());
            built
                .as_ref()
                .filter(|(t, _)| *t == turn)
                .map(|(_, m)| m.clone())
        };
        let m = match cached() {
            Some(m) => m,
            None => {
                let token = match (configured, provider.as_str()) {
                    (true, _) => None,
                    (false, CHATGPT) => Some(self.accounts.plan.clone()),
                    (false, _) => Some(Arc::new(RwLock::new(self.accounts.key(&provider).await?))),
                };
                // Calls run at once (a goal beside the turn's first step), and
                // the client holds the session's thinking and signatures, so
                // the first one built is the one every call uses.
                let mut built = self.built.lock().unwrap_or_else(|e| e.into_inner());
                match built.as_ref().filter(|(t, _)| *t == turn) {
                    Some((_, m)) => m.clone(),
                    None => {
                        let m = match token {
                            None => self.accounts.build_configured(&provider, &model)?,
                            Some(token) => self.accounts.build(&provider, &model, token, None)?,
                        };
                        *built = Some((turn, m.clone()));
                        m
                    }
                }
            }
        };
        m.complete(req, on_delta)
            .await
            .map_err(|e| plain(&provider, e))
    }
}

/// How long a model has to answer when a key is checked.
const TRY_FOR: Duration = Duration::from_secs(12);

/// What a model said when a key was checked.
enum Fit {
    Answered(u64),
    /// Never for this key: closed to it, or no quota at all.
    Closed(anyhow::Error),
    /// Slow, or failed in a way that may pass.
    Unsure,
}

/// Whether an error means the model is closed to the key.
fn closed(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    [
        "no longer available",
        "exceeded your current quota",
        "NOT_FOUND",
        "PERMISSION_DENIED",
    ]
    .iter()
    .any(|s| text.contains(s))
}

fn brand(provider: &str) -> &'static str {
    match provider {
        ANTHROPIC => "Anthropic",
        CHATGPT => "ChatGPT",
        GEMINI => "Gemini",
        _ => "OpenAI",
    }
}

/// An error in words that say what to do, for the few a user can fix.
fn plain(provider: &str, e: anyhow::Error) -> anyhow::Error {
    let text = format!("{e:#}");
    let has = |s: &str| text.contains(s);
    if has("subscription_sharing_usage_limit_exceeded") {
        anyhow!(
            "your ChatGPT plan's usage for thumbs has run out. See https://chatgpt.com/settings/usage, or use another account under Models"
        )
    } else if has("subscription_sharing_user_not_eligible") {
        anyhow!("ChatGPT doesn't allow plan usage for this account. Use an OpenAI API key instead")
    } else if has("credit balance is too low") {
        anyhow!(
            "the key works, but its account has no credit. Add some under Billing at platform.claude.com"
        )
    } else if has("insufficient_quota") {
        anyhow!(
            "the key works, but its account has no credit. Add some under Billing at platform.openai.com"
        )
    } else if provider == GEMINI && has("RESOURCE_EXHAUSTED") {
        anyhow!(
            "the Gemini key works, but it's out of quota for this model. See https://aistudio.google.com/usage, or pick another model under Models"
        )
    } else if has("401 Unauthorized") || (provider == GEMINI && has("API key not valid")) {
        anyhow!(
            "{} didn't accept the sign-in: connect it again under Models",
            brand(provider)
        )
    } else {
        e
    }
}

/// Catches a key pasted in the wrong place before it's sent anywhere.
fn looks_right(provider: &str, key: &str) -> anyhow::Result<()> {
    let claude = key.starts_with("sk-ant-");
    match provider {
        ANTHROPIC if key.starts_with("sk-ant-oat") => {
            bail!("that's a Claude sign-in token, not an API key. Make a key in Console")
        }
        ANTHROPIC if !claude => bail!("that isn't an Anthropic key: they start with sk-ant-"),
        OPENAI if claude => bail!("that's an Anthropic key, not an OpenAI one"),
        OPENAI if !key.starts_with("sk-") => {
            bail!("that isn't an OpenAI key: they start with sk-")
        }
        GEMINI if claude || key.starts_with("sk-") => {
            bail!("that's an Anthropic or OpenAI key, not a Gemini one")
        }
        // AI Studio's keys start AQ. now, and with AIza before.
        GEMINI if !key.starts_with("AQ.") && !key.starts_with("AIza") => {
            bail!("that isn't a Gemini API key: they start with AQ. or AIza")
        }
        ANTHROPIC | OPENAI | GEMINI => {}
        _ => bail!("{provider:?} doesn't take a key"),
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("that key has a space or line break in it: copy it again");
    }
    Ok(())
}

fn ends(key: &str) -> String {
    let n = key.chars().count();
    key.chars().skip(n.saturating_sub(4)).collect()
}

/// What an error body says.  Gemini's comes in a list of one.
fn message(v: &Value) -> String {
    let v = v.get(0).unwrap_or(v);
    [
        &v["error"]["message"],
        &v["error_description"],
        &v["detail"],
        &v["error"],
    ]
    .iter()
    .find_map(|m| m.as_str())
    .unwrap_or("no reason given")
    .chars()
    .take(300)
    .collect()
}

fn choices<'a>(
    v: &'a Value,
    list: &str,
    id: &str,
) -> impl Iterator<Item = (&'a Value, ModelChoice)> {
    let id = id.to_string();
    v[list]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(move |m| {
            let id = m[id.as_str()].as_str()?.to_string();
            let name = m["display_name"].as_str().unwrap_or(&id);
            let name = name.strip_prefix("Claude ").unwrap_or(name).to_string();
            Some((
                m,
                ModelChoice {
                    id,
                    name,
                    ..ModelChoice::default()
                },
            ))
        })
}

fn claude_models(v: &Value) -> Vec<ModelChoice> {
    let mut all: Vec<ModelChoice> = choices(v, "data", "id").map(|(_, c)| c).collect();
    all.sort_by_key(|m| {
        CLAUDE
            .iter()
            .position(|c| m.id.starts_with(c))
            .unwrap_or(CLAUDE.len())
    });
    all.truncate(12);
    all
}

fn plan_models(v: &Value) -> Vec<ModelChoice> {
    choices(v, "models", "slug")
        .filter(|(m, _)| m["visibility"] == "list")
        .map(|(_, c)| c)
        .collect()
}

/// The models of a key that chat, newest first and the small ones last.  The
/// list names everything OpenAI serves, speech and pictures too.
fn gpt_models(v: &Value) -> Vec<ModelChoice> {
    const OTHER: &[&str] = &[
        "audio",
        "realtime",
        "image",
        "tts",
        "transcribe",
        "search",
        "instruct",
        "chat",
        "-20",
        "gpt-3",
        "gpt-4",
    ];
    const SMALL: &[&str] = &["mini", "nano", "pro"];
    let mut all: Vec<(bool, i64, ModelChoice)> = choices(v, "data", "id")
        .filter(|(_, c)| c.id.starts_with("gpt-") && !OTHER.iter().any(|o| c.id.contains(o)))
        .map(|(m, c)| {
            let small = SMALL.iter().any(|s| c.id.contains(s));
            (small, -m["created"].as_i64().unwrap_or(0), c)
        })
        .collect();
    all.sort_by_key(|(small, age, _)| (*small, *age));
    all.into_iter().map(|(_, _, c)| c).take(12).collect()
}

/// The Gemini models of a key that chat, newest first, and Pro ahead of
/// Flash ahead of Flash-Lite within a version.
fn gemini_models(v: &Value) -> Vec<ModelChoice> {
    use thumbs_model::catalog::{gemini_chat, gemini_name, version};
    let tier = |id: &str| match () {
        _ if id.contains("lite") => 2,
        _ if id.contains("pro") => 0,
        _ => 1,
    };
    let mut all: Vec<ModelChoice> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let id = id.strip_prefix("models/").unwrap_or(id);
            gemini_chat(id).then(|| ModelChoice {
                id: id.into(),
                name: gemini_name(id),
                ..ModelChoice::default()
            })
        })
        .collect();
    all.sort_by_key(|m| {
        let mut v = version(&m.id);
        v.truncate(2);
        (std::cmp::Reverse(v), tier(&m.id), m.id.clone())
    });
    all.dedup_by(|a, b| a.id == b.id);
    all.truncate(12);
    all
}

/// API keys the user's shell exports.  The app doesn't start in one, so its
/// profile is read; zsh's exports are often in .zshrc, which only an
/// interactive shell reads, and one with no terminal may stop.
async fn shell_keys() -> Vec<(FoundKey, Hidden)> {
    const VARS: [(&str, &str); 4] = [
        (ANTHROPIC, "ANTHROPIC_API_KEY"),
        (OPENAI, "OPENAI_API_KEY"),
        (GEMINI, "GEMINI_API_KEY"),
        (GEMINI, "GOOGLE_API_KEY"),
    ];
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let rc = if shell.ends_with("zsh") {
        "[ -f ~/.zshrc ] && . ~/.zshrc >/dev/null 2>&1; "
    } else {
        ""
    };
    let vars: String = VARS.iter().map(|(_, v)| format!(" \"${v}\"")).collect();
    let script = format!("{rc}printf '\\n{}'{vars}", "%s\\n".repeat(VARS.len()));
    let out = tokio::process::Command::new(shell)
        .args(["-l", "-c", &script])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let text = match tokio::time::timeout(Duration::from_secs(5), out).await {
        Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };
    let mut lines: Vec<&str> = text.lines().rev().take(VARS.len()).collect();
    lines.reverse();
    let mut found: Vec<(FoundKey, Hidden)> = Vec::new();
    for (i, (provider, var)) in VARS.iter().enumerate() {
        // GEMINI_API_KEY wins over GOOGLE_API_KEY, as Google's SDKs have it.
        if found.iter().any(|(f, _)| f.provider == *provider) {
            continue;
        }
        let key = (|| {
            let key = std::env::var(var).ok().filter(|k| !k.is_empty());
            let key = key.or_else(|| lines.get(i).map(|l| l.trim().to_string()))?;
            looks_right(provider, &key).ok()?;
            let found = FoundKey {
                provider: provider.to_string(),
                var: var.to_string(),
                ends: ends(&key),
            };
            Some((found, Hidden(key)))
        })();
        found.extend(key);
    }
    found
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
