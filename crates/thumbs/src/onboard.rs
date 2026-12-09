//! First run.  `thumbs setup --provider anthropic` reads an API key on stdin,
//! checks it with one request, keeps it in the macOS keychain (a file only
//! the user can read where there's no keychain), and writes a config that runs
//! the connect profile on that provider.  The Mac app's welcome sheet runs it,
//! so a new user pastes a key and nothing else.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, anyhow, bail};
use clap::{Args, ValueEnum};
use toml::{Table, Value};

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    Openai,
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Whose API key comes on stdin
    #[arg(long, value_enum)]
    provider: Provider,
}

/// The models a provider runs: a quick one for the chat, a strong one for the
/// researcher that reads sites and writes their tools.
struct Plan {
    name: &'static str,
    kind: &'static str,
    base_url: &'static str,
    chat: &'static str,
    research: &'static str,
}

impl Provider {
    fn plan(self) -> Plan {
        match self {
            Provider::Anthropic => Plan {
                name: "Anthropic",
                kind: "anthropic",
                base_url: "https://api.anthropic.com",
                chat: "claude-haiku-5-5",
                research: "claude-opus-5-5",
            },
            Provider::Openai => Plan {
                name: "OpenAI",
                kind: "openai",
                base_url: "https://api.openai.com/v1",
                chat: "gpt-5-mini",
                research: "gpt-5",
            },
        }
    }

    fn account(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Openai => "openai",
        }
    }
}

const SERVICE: &str = "thumbs:model";

pub async fn setup(config: Option<&Path>, a: SetupArgs) -> anyhow::Result<ExitCode> {
    let mut key = String::new();
    std::io::stdin()
        .read_to_string(&mut key)
        .context("reading the key from stdin")?;
    let key = key.trim();
    if key.is_empty() {
        bail!("no key on stdin");
    }
    // The key goes to the keychain tool on its stdin, so it must not break
    // that line; real keys are letters, digits, dashes and underscores.
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("that doesn't look like an API key: paste the key alone");
    }
    let plan = a.provider.plan();
    check(&plan, key).await?;
    let key_cmd = keep(a.provider, key)?;
    let path = config
        .map(crate::config::expand)
        .unwrap_or_else(default_config);
    write_config(&path, &plan, &key_cmd)?;
    println!(
        "Connected to {}: {} for chat, {} for research.",
        plan.name, plan.chat, plan.research
    );
    Ok(ExitCode::SUCCESS)
}

fn default_config() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".thumbs/config.toml")
}

/// One cheap request that needs the key: the provider's model list.
async fn check(plan: &Plan, key: &str) -> anyhow::Result<()> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let req = match plan.kind {
        "anthropic" => http
            .get(format!("{}/v1/models", plan.base_url))
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        _ => http
            .get(format!("{}/models", plan.base_url))
            .bearer_auth(key),
    };
    let resp = req.send().await.map_err(|e| {
        let mut why = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            why = format!("{why}: {s}");
            src = s.source();
        }
        anyhow!("couldn't reach {}: {why}", plan.name)
    })?;
    match resp.status().as_u16() {
        200..=299 => Ok(()),
        401 | 403 => bail!("{} refused that key: check you copied all of it", plan.name),
        s => bail!(
            "{} answered {s} when checking the key; try again",
            plan.name
        ),
    }
}

/// Keeps the key where only the user can read it, and returns the
/// `api_key_cmd` that prints it.  On macOS the keychain item is made by the
/// `security` tool, so the same tool reads it back without a dialog.
fn keep(p: Provider, key: &str) -> anyhow::Result<String> {
    let account = p.account();
    if cfg!(target_os = "macos") {
        // `security -i` reads its commands on stdin, so the key never shows
        // in a process list.
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting the keychain tool")?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("keychain tool has no stdin"))?
            .write_all(
                format!("add-generic-password -U -s {SERVICE} -a {account} -w {key}\n").as_bytes(),
            )?;
        let out = child.wait_with_output()?;
        if !out.status.success() || !out.stderr.is_empty() {
            bail!(
                "the keychain didn't take the key: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(format!(
            "security find-generic-password -s {SERVICE} -a {account} -w"
        ));
    }
    let dir = default_config().with_file_name("keys");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(account);
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)
            .with_context(|| format!("writing {}", file.display()))?;
        f.write_all(key.as_bytes())?;
    }
    Ok(format!("cat '{}'", file.display()))
}

/// Points the config at the connect profile on this provider, keeping
/// everything else already in it.
fn write_config(path: &Path, plan: &Plan, key_cmd: &str) -> anyhow::Result<()> {
    let mut table = match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse::<Table>()
            .with_context(|| format!("can't parse {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Table::new(),
        Err(e) => return Err(anyhow!("can't read {}: {e}", path.display())),
    };
    table.insert("profile".into(), Value::String("connect".into()));
    let profiles = sub(&mut table, "profiles")?;
    let connect = sub(profiles, "connect")?;
    let mut model = Table::new();
    for (k, v) in [
        ("kind", plan.kind),
        ("base_url", plan.base_url),
        ("model", plan.chat),
        ("api_key_cmd", key_cmd),
    ] {
        model.insert(k.into(), Value::String(v.into()));
    }
    connect.insert("model".into(), Value::Table(model));
    let mut research = Table::new();
    research.insert("model".into(), Value::String(plan.research.into()));
    if plan.kind == "anthropic" {
        research.insert("effort".into(), Value::String("high".into()));
        research.insert(
            "server_tools".into(),
            Value::Array(vec![
                Value::String("web_search".into()),
                Value::String("web_fetch".into()),
            ]),
        );
    }
    let r = sub(connect, "research")?;
    r.insert("model".into(), Value::Table(research));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, toml::to_string(&table)?)
        .with_context(|| format!("writing {}", path.display()))
}

fn sub<'a>(t: &'a mut Table, key: &str) -> anyhow::Result<&'a mut Table> {
    match t.entry(key).or_insert_with(|| Value::Table(Table::new())) {
        Value::Table(s) => Ok(s),
        _ => bail!("{key} in the config isn't a table"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigFlags, ModelFlags};

    #[test]
    fn a_written_config_runs_the_connect_profile_and_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("thumbs-onboard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "trace_dir = \"/tmp/t\"\n[profiles.local.model]\nmodel = \"m\"\n",
        )
        .unwrap();
        write_config(&path, &Provider::Anthropic.plan(), "printf k").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("trace_dir"), "{text}");
        assert!(text.contains("[profiles.local.model]"), "{text}");
        let cf = ConfigFlags {
            config: Some(path.clone()),
            ..Default::default()
        };
        let s = crate::config::load(&cf, &ModelFlags::default()).unwrap();
        assert_eq!(s.session.model.model, "claude-haiku-5-5");
        assert_eq!(s.session.model.kind, "anthropic");
        assert_eq!(s.session.model.extra["api_key_cmd"], "printf k");
        assert!(
            s.session
                .system_prompt
                .unwrap()
                .contains("tools you build yourself")
        );
        let r = s.research.unwrap();
        assert_eq!(r["model"], "claude-opus-5-5");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
