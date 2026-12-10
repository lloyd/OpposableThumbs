//! Where a model's API key comes from: an env var, or a command whose stdout is
//! the key, the way git credential helpers work.  A command lets a config name
//! a key that lives in a keychain, a CLI's login or a vault, without the key
//! ever being in a file or the environment.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::ModelSettings;

/// Long enough for a helper that refreshes a token over the network, short
/// enough that a helper waiting on a browser login fails instead of hanging.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Keys by the command that printed them.  Every session builds its own model,
/// and a helper can take a second or more, so each command runs once a process.
fn cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The key for `s`.  An exported `api_key_env` wins, so a key in the
/// environment can override a helper for one run.  Otherwise `api_key_cmd`
/// runs, and a named env var that isn't set is an error only when there's no
/// command to fall back on.  Failing here, at startup, beats a 401 on the
/// first turn.
pub(crate) fn api_key(s: &ModelSettings) -> anyhow::Result<Option<String>> {
    if let Some(key) = &s.api_key {
        return Ok(Some(key.0.clone()));
    }
    let var = s.api_key_env.as_deref().filter(|v| !v.is_empty());
    let cmd = s.api_key_cmd.as_deref().filter(|c| !c.trim().is_empty());
    if let Some(var) = var {
        match std::env::var(var) {
            Ok(key) if !key.is_empty() => return Ok(Some(key)),
            _ if cmd.is_some() => {}
            _ => bail!(
                "the model config reads its API key from ${var}, which is not set: export it, set api_key_cmd, or drop api_key_env"
            ),
        }
    }
    let Some(cmd) = cmd else {
        return Ok(None);
    };
    if let Some(key) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(cmd) {
        return Ok(Some(key.clone()));
    }
    let key = run(cmd)?;
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cmd.to_string(), key.clone());
    Ok(Some(key))
}

/// Runs `cmd` with `sh -c` and returns its trimmed stdout.  Errors name the
/// command and quote its stderr, and never its stdout, which may be a key.
fn run(cmd: &str) -> anyhow::Result<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        // A helper that prompts on the terminal would hang a headless run.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("api_key_cmd {cmd:?} could not start"))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "api_key_cmd {cmd:?} was still running after {}s: run it in a terminal to see what it waits for",
                TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let stderr: String = String::from_utf8_lossy(&stderr)
        .trim()
        .chars()
        .take(400)
        .collect();
    if !status.success() {
        bail!("api_key_cmd {cmd:?} failed ({status}): {stderr}");
    }
    let key = String::from_utf8(stdout)
        .with_context(|| format!("api_key_cmd {cmd:?} printed something that isn't UTF-8"))?
        .trim()
        .to_string();
    if key.is_empty() {
        bail!("api_key_cmd {cmd:?} printed nothing on stdout: {stderr}");
    }
    if key.contains('\n') {
        bail!("api_key_cmd {cmd:?} printed more than one line: it should print only the key");
    }
    Ok(key)
}

/// Reads a pipe on its own thread, so a chatty helper can't fill one pipe
/// while we wait on the other.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(env: Option<&str>, cmd: Option<&str>) -> ModelSettings {
        ModelSettings {
            api_key_env: env.map(Into::into),
            api_key_cmd: cmd.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn command_stdout_is_the_key_trimmed() {
        let key = api_key(&settings(None, Some("echo '  sk-test-1  '"))).unwrap();
        assert_eq!(key.as_deref(), Some("sk-test-1"));
    }

    #[test]
    fn command_runs_once_and_is_cached() {
        let dir = std::env::temp_dir().join(format!("thumbs-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let count = dir.join("count");
        let cmd = format!("echo x >> {0}; echo sk-cached", count.display());
        for _ in 0..3 {
            let key = api_key(&settings(None, Some(&cmd))).unwrap();
            assert_eq!(key.as_deref(), Some("sk-cached"));
        }
        let runs = std::fs::read_to_string(&count).unwrap();
        assert_eq!(runs.lines().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failing_command_says_which_and_why_without_stdout() {
        let err = api_key(&settings(
            None,
            Some("printf 'sk-%s\\n' leaked; echo 'not logged in' >&2; exit 3"),
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("api_key_cmd") && err.contains("not logged in"),
            "{err}"
        );
        assert!(!err.contains("sk-leaked"), "{err}");
    }

    #[test]
    fn empty_or_multiline_output_is_rejected() {
        let err = api_key(&settings(None, Some("true"))).unwrap_err();
        assert!(err.to_string().contains("printed nothing"), "{err}");
        let err = api_key(&settings(None, Some("printf 'a\\nb\\n'"))).unwrap_err();
        assert!(err.to_string().contains("more than one line"), "{err}");
    }

    #[test]
    fn exported_env_wins_and_unset_env_falls_back_to_command() {
        let key = api_key(&settings(Some("PATH"), Some("echo from-cmd"))).unwrap();
        assert_eq!(key, std::env::var("PATH").ok());
        let key = api_key(&settings(
            Some("THUMBS_MODEL_TEST_NEVER_SET"),
            Some("echo from-cmd-fallback"),
        ))
        .unwrap();
        assert_eq!(key.as_deref(), Some("from-cmd-fallback"));
        let err = api_key(&settings(Some("THUMBS_MODEL_TEST_NEVER_SET"), None)).unwrap_err();
        assert!(err.to_string().contains("$THUMBS_MODEL_TEST_NEVER_SET"));
        assert_eq!(api_key(&settings(None, None)).unwrap(), None);
    }
}
