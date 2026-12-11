//! A native macOS client for an opposablethumbs node.  It speaks `thumbs-proto`
//! over the node's WebSocket, and reaches the node through `thumbs-client`
//! (README rule 3).

pub mod app;
pub mod bundle;
pub mod clock;
pub mod conn;
pub mod md;
pub mod state;
pub mod timeline;

/// This Mac's node, started if it isn't running, unless told otherwise.
pub const DEFAULT_URL: &str = thumbs_client::LOCAL;

/// The node URL and session to open, from `--url` and `--session`, then
/// `THUMBS_URL`, then the defaults.
pub fn parse_args(
    args: impl IntoIterator<Item = String>,
    env_url: Option<String>,
) -> Result<(String, String), String> {
    let mut url = env_url
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_URL.to_string());
    let mut session = thumbs_proto::DEFAULT_SESSION.to_string();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f.to_string(), Some(v.to_string())),
            None => (arg, None),
        };
        let slot = match flag.as_str() {
            "--url" => &mut url,
            "--session" => &mut session,
            "-h" | "--help" => return Err(usage()),
            other => return Err(format!("unknown argument {other}\n{}", usage())),
        };
        *slot = inline
            .or_else(|| args.next())
            .ok_or_else(|| format!("{flag} needs a value"))?;
    }
    Ok((url, session))
}

fn usage() -> String {
    format!(
        "usage: thumbs-mac [--url {DEFAULT_URL}] [--session main]   (THUMBS_URL also sets the url)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_beat_env_and_env_beats_defaults() {
        assert_eq!(
            parse_args(args(&[]), None).unwrap(),
            (DEFAULT_URL.into(), "main".into())
        );
        assert_eq!(
            parse_args(args(&[]), Some("ws://h/ws".into())).unwrap().0,
            "ws://h/ws"
        );
        assert_eq!(
            parse_args(
                args(&["--url", "ws://x/ws", "--session=s2"]),
                Some("ws://h/ws".into())
            )
            .unwrap(),
            ("ws://x/ws".into(), "s2".into())
        );
        assert!(parse_args(args(&["--session"]), None).is_err());
        assert!(parse_args(args(&["--bogus"]), None).is_err());
    }
}
