//! Model providers a config names, `[model_providers.NAME]`, after Codex's
//! config: an endpoint once, and every model it serves.  Each lists its
//! models when the node starts, so a new model shows up without touching
//! the config.  Claude Code's settings for a gateway (`ANTHROPIC_BASE_URL`,
//! `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_CUSTOM_HEADERS`) and `OPENAI_BASE_URL`
//! make a provider too, when the config has none of that kind.

use std::collections::BTreeMap;

use anyhow::{Context, anyhow, bail};
use serde::Deserialize;
use thumbs_model::ModelSettings;
use thumbs_model::catalog::{self, version};

/// The Claude models to offer first, best first.  Others follow as listed.
const CLAUDE: &[&str] = &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    #[serde(skip)]
    pub name: String,
    /// `anthropic`, `anthropic-bearer`, `openai` (chat completions),
    /// `responses` or `vertex` (Gemini on Vertex AI, through its
    /// OpenAI-compatible endpoint).
    pub kind: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key_cmd: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Vertex's project and location.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    /// Whether to ask the endpoint what it serves.  Some gateways refuse.
    #[serde(default = "yes")]
    pub discover: bool,
    /// Models listed by hand, after what the endpoint lists.
    #[serde(default)]
    pub models: Vec<Entry>,
    /// A command that prints more models as JSON, a list like `models`, for
    /// a gateway that can't list its own.
    #[serde(default)]
    pub models_cmd: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Words that keep a listed model out, as in `exclude = ["fable"]` for
    /// models an account can see and not use.
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn yes() -> bool {
    true
}

/// A model listed by hand: its id, or a table that can also say where it's
/// served and what the endpoint calls it.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum Entry {
    Id(String),
    Full {
        id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
        /// The name the endpoint expects, when it isn't `id`.
        #[serde(default)]
        wire: Option<String>,
    },
}

/// A model a provider serves.
#[derive(Clone, Debug, PartialEq)]
pub struct Offered {
    pub id: String,
    pub name: String,
    pub base_url: Option<String>,
    pub wire: Option<String>,
}

impl From<Entry> for Offered {
    fn from(e: Entry) -> Offered {
        match e {
            Entry::Id(id) => Offered {
                name: id.clone(),
                id,
                base_url: None,
                wire: None,
            },
            Entry::Full {
                id,
                name,
                base_url,
                wire,
            } => Offered {
                name: name.unwrap_or_else(|| id.clone()),
                id,
                base_url,
                wire,
            },
        }
    }
}

/// Reads `[model_providers]`, then adds the ones the environment describes.
pub fn parse(table: Option<toml::Value>) -> anyhow::Result<Vec<Provider>> {
    let mut out = Vec::new();
    match table {
        Some(toml::Value::Table(t)) => {
            for (name, v) in t {
                let mut p = Provider::deserialize(v)
                    .with_context(|| format!("[model_providers.{name}]"))?;
                p.name = name;
                p.check()?;
                out.push(p);
            }
        }
        Some(_) => {
            bail!("model_providers must be a table of providers, like [model_providers.claude]")
        }
        None => {}
    }
    out.extend(from_env(&out, |k| std::env::var(k).ok()));
    Ok(out)
}

/// Claude Code's and OpenAI's gateway settings, when the config has no
/// provider of that kind.  A key alone doesn't make one: the Mac app offers
/// a key in the shell and waits to be asked.
fn from_env(have: &[Provider], var: impl Fn(&str) -> Option<String>) -> Vec<Provider> {
    let mut out = Vec::new();
    let has = |k: &str| have.iter().any(|p| p.kind.starts_with(k));
    if let Some(base) = var("ANTHROPIC_BASE_URL").filter(|_| !has("anthropic")) {
        let token = var("ANTHROPIC_AUTH_TOKEN").is_some();
        let headers = var("ANTHROPIC_CUSTOM_HEADERS")
            .map(|h| {
                h.lines()
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        out.push(Provider {
            name: "anthropic".into(),
            kind: if token {
                "anthropic-bearer"
            } else {
                "anthropic"
            }
            .into(),
            base_url: Some(base),
            api_key_env: Some(
                if token {
                    "ANTHROPIC_AUTH_TOKEN"
                } else {
                    "ANTHROPIC_API_KEY"
                }
                .into(),
            ),
            headers,
            ..Provider::bare()
        });
    }
    if let Some(base) = var("OPENAI_BASE_URL").filter(|_| !has("openai") && !has("responses")) {
        out.push(Provider {
            name: "openai".into(),
            kind: "openai".into(),
            base_url: Some(base),
            api_key_env: Some("OPENAI_API_KEY".into()),
            ..Provider::bare()
        });
    }
    out
}

impl Provider {
    fn bare() -> Provider {
        Provider {
            name: String::new(),
            kind: String::new(),
            base_url: None,
            api_key_env: None,
            api_key_cmd: None,
            proxy: None,
            headers: BTreeMap::new(),
            project: None,
            location: None,
            discover: true,
            models: Vec::new(),
            models_cmd: None,
            max_tokens: None,
            exclude: Vec::new(),
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        match self.kind.as_str() {
            "anthropic" | "anthropic-bearer" | "openai" | "responses" => Ok(()),
            "vertex" if self.base_url.is_some() && self.project.is_some() => Ok(()),
            "vertex" => bail!(
                "[model_providers.{}] is kind \"vertex\", which needs base_url and project",
                self.name
            ),
            other => bail!(
                "[model_providers.{}] has kind {other:?}: use anthropic, anthropic-bearer, openai, responses or vertex",
                self.name
            ),
        }
    }

    fn base_url(&self) -> String {
        let default = match self.kind.as_str() {
            "anthropic" | "anthropic-bearer" => "https://api.anthropic.com",
            _ => "https://api.openai.com/v1",
        };
        self.base_url
            .clone()
            .unwrap_or_else(|| default.into())
            .trim_end_matches('/')
            .to_string()
    }

    /// Settings with this provider's endpoint, key and transport.
    fn common(&self, kind: &str, base_url: String, model: String) -> ModelSettings {
        ModelSettings {
            kind: kind.into(),
            base_url,
            model,
            api_key_env: self.api_key_env.clone(),
            api_key_cmd: self.api_key_cmd.clone(),
            proxy: self.proxy.clone(),
            headers: self.headers.clone(),
            max_tokens: self.max_tokens,
            ..ModelSettings::default()
        }
    }

    /// How to reach one of its models.
    pub fn settings(&self, m: &Offered) -> ModelSettings {
        let wire = m.wire.clone().unwrap_or_else(|| m.id.clone());
        if self.kind == "vertex" {
            let base = format!(
                "{}/v1/projects/{}/locations/{}/endpoints/openapi",
                self.base_url(),
                self.project.as_deref().unwrap_or_default(),
                self.location.as_deref().unwrap_or("global")
            );
            let model = if wire.contains('/') {
                wire
            } else {
                format!("google/{wire}")
            };
            return self.common("openai", m.base_url.clone().unwrap_or(base), model);
        }
        let base = m.base_url.clone().unwrap_or_else(|| self.base_url());
        self.common(&self.kind, base, wire)
    }

    /// Everything it serves, best first: what the endpoint lists, then what
    /// the config and `models_cmd` add.
    pub async fn offered(&self) -> anyhow::Result<Vec<Offered>> {
        let mut out: Vec<Offered> = Vec::new();
        let mut why = None;
        if self.discover {
            let s = self.common(&self.kind, self.base_url(), String::new());
            match catalog::list(&self.kind, &s).await {
                Ok(listed) => out.extend(listed.into_iter().map(|l| Offered {
                    id: l.id,
                    name: l.name,
                    base_url: None,
                    wire: None,
                })),
                Err(e) => why = Some(e),
            }
        }
        out.extend(self.models.iter().cloned().map(Offered::from));
        if let Some(cmd) = &self.models_cmd {
            out.extend(listed_by(cmd).await?.into_iter().map(Offered::from));
        }
        let mut seen = std::collections::HashSet::new();
        out.retain(|m| seen.insert(m.id.clone()));
        let words = |id: &str| {
            id.split(['-', '.', '/', '['])
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        out.retain(|m| {
            !self
                .exclude
                .iter()
                .any(|x| *x == m.id || words(&m.id).contains(x))
        });
        if out.is_empty() {
            return Err(why.unwrap_or_else(|| anyhow!("lists no models")));
        }
        if self.kind.starts_with("anthropic") {
            let rank = |id: &str| CLAUDE.iter().position(|c| *c == id).unwrap_or(CLAUDE.len());
            out.sort_by_key(|m| rank(&m.id));
        }
        Ok(out)
    }
}

/// Runs a `models_cmd` and reads its JSON.
async fn listed_by(cmd: &str) -> anyhow::Result<Vec<Entry>> {
    let out = tokio::process::Command::new("sh")
        .args(["-c", cmd])
        .output()
        .await
        .with_context(|| format!("can't run models_cmd {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "models_cmd {cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout)
        .with_context(|| format!("models_cmd {cmd:?} didn't print a JSON list of models"))
}

/// The model a name means, among `offered` by provider: `provider/model`,
/// a model's id, a provider's name (its best model), or a word in ids, as
/// in Claude's `opus`, which picks the newest model that has it.
/// `ANTHROPIC_DEFAULT_OPUS_MODEL` and its siblings say what Claude's three
/// words mean, as they do for Claude Code.
pub fn resolve<'a>(
    name: &str,
    offered: impl IntoIterator<Item = (&'a str, &'a [Offered])> + Clone,
    var: impl Fn(&str) -> Option<String>,
) -> Option<(String, String)> {
    let name = name.trim();
    if let Some((p, m)) = name.split_once('/')
        && let Some((p, list)) = offered.clone().into_iter().find(|(n, _)| *n == p)
    {
        return list
            .iter()
            .find(|o| o.id == m)
            .map(|o| (p.to_string(), o.id.clone()));
    }
    let alias = ["opus", "sonnet", "haiku"]
        .contains(&name)
        .then(|| var(&format!("ANTHROPIC_DEFAULT_{}_MODEL", name.to_uppercase())))
        .flatten();
    let name = alias.as_deref().unwrap_or(name);
    let all = || {
        offered
            .clone()
            .into_iter()
            .flat_map(|(p, list)| list.iter().map(move |o| (p, o)))
    };
    let found = all()
        .find(|(_, o)| o.id == name)
        .or_else(|| {
            let (p, list) = offered.clone().into_iter().find(|(p, _)| *p == name)?;
            Some((p, list.first()?))
        })
        .or_else(|| {
            let word = |id: &str| id.split(['-', '.', '/', '[']).any(|w| w == name);
            let mut hits: Vec<_> = all().filter(|(_, o)| word(&o.id)).collect();
            // Newest first, a plain id before its `[1m]` variant, and a tie
            // keeps the provider's own order, since the sort is stable.
            let key = |id: &str| {
                let (base, variant) = id.split_once('[').unwrap_or((id, ""));
                (std::cmp::Reverse(version(base)), !variant.is_empty())
            };
            hits.sort_by_key(|(_, o)| key(&o.id));
            hits.into_iter().next()
        });
    found.map(|(p, o)| (p.to_string(), o.id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(id: &str) -> Offered {
        Entry::Id(id.into()).into()
    }

    #[test]
    fn names_resolve_like_claude_codes() {
        let claude = vec![
            o("claude-opus-5-5"),
            o("claude-sonnet-5-5"),
            o("claude-opus-4-8"),
        ];
        let gemini = vec![o("gemini-4-argon"), o("gemini-3.5-flash")];
        let gpt = vec![o("gpt-6.1-sol"), o("gpt-6.2-sol"), o("gpt-6.2-sol[1m]")];
        let all = [
            ("claude", claude.as_slice()),
            ("gemini", gemini.as_slice()),
            ("gpt", gpt.as_slice()),
        ];
        let none = |_: &str| None;
        let r = |n: &str| resolve(n, all, none).map(|(p, m)| format!("{p}/{m}"));
        assert_eq!(r("opus").as_deref(), Some("claude/claude-opus-5-5"));
        assert_eq!(r("gemini").as_deref(), Some("gemini/gemini-4-argon"));
        assert_eq!(r("flash").as_deref(), Some("gemini/gemini-3.5-flash"));
        assert_eq!(r("sol").as_deref(), Some("gpt/gpt-6.2-sol"));
        assert_eq!(r("gpt-6.1-sol").as_deref(), Some("gpt/gpt-6.1-sol"));
        assert_eq!(
            r("claude/claude-opus-4-8").as_deref(),
            Some("claude/claude-opus-4-8")
        );
        assert_eq!(r("claude/nope"), None);
        assert_eq!(r("llama"), None);
        let pinned =
            |k: &str| (k == "ANTHROPIC_DEFAULT_OPUS_MODEL").then(|| "claude-opus-4-8".into());
        assert_eq!(
            resolve("opus", all, pinned).map(|(_, m)| m).as_deref(),
            Some("claude-opus-4-8")
        );
    }

    #[test]
    fn a_vertex_model_goes_to_the_openai_compatible_endpoint() {
        let t: toml::Value = toml::from_str(
            r#"
            [gemini]
            kind = "vertex"
            base_url = "http://vertex.example/"
            project = "p1"
            proxy = "http://localhost:1"
            [gpt]
            kind = "responses"
            discover = false
            models = ["gpt-x", { id = "gpt-y", base_url = "http://y.example/v1", wire = "gpt-y-ptu" }, "gpt-z-fable"]
            exclude = ["fable", "gpt-x"]
            "#,
        )
        .unwrap();
        let ps = parse(Some(t)).unwrap();
        let gemini = ps.iter().find(|p| p.name == "gemini").unwrap();
        let s = gemini.settings(&o("gemini-3.5-flash"));
        assert_eq!(s.kind, "openai");
        assert_eq!(
            s.base_url,
            "http://vertex.example/v1/projects/p1/locations/global/endpoints/openapi"
        );
        assert_eq!(s.model, "google/gemini-3.5-flash");
        assert_eq!(s.proxy.as_deref(), Some("http://localhost:1"));
        let gpt = ps.iter().find(|p| p.name == "gpt").unwrap();
        let y: Offered = gpt.models[1].clone().into();
        let s = gpt.settings(&y);
        assert_eq!(
            (s.kind.as_str(), s.base_url.as_str(), s.model.as_str()),
            ("responses", "http://y.example/v1", "gpt-y-ptu")
        );
        let offered = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(gpt.offered())
            .unwrap();
        assert_eq!(
            offered.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["gpt-y"],
            "excluded by word and by id"
        );
        let bad: toml::Value = toml::from_str("[g]\nkind = \"vertex\"\n").unwrap();
        assert!(parse(Some(bad)).is_err());
    }

    #[test]
    fn claude_codes_gateway_settings_make_a_provider() {
        let env = |k: &str| match k {
            "ANTHROPIC_BASE_URL" => Some("http://gw.example".to_string()),
            "ANTHROPIC_AUTH_TOKEN" => Some("t".into()),
            "ANTHROPIC_CUSTOM_HEADERS" => Some("X-A: 1\nX-B: two".into()),
            _ => None,
        };
        let ps = from_env(&[], env);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].kind, "anthropic-bearer");
        assert_eq!(ps[0].headers.get("X-B").map(String::as_str), Some("two"));
        let have = [Provider {
            kind: "anthropic".into(),
            ..Provider::bare()
        }];
        assert!(
            from_env(&have, env).is_empty(),
            "the config's provider wins"
        );
    }
}
