//! Reads a Bash command the way a shell would, well enough to see whether it
//! commits or pushes, and with what commit message.

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// `Some` when the command commits.  The message is there when the
    /// command carries it (`-m`, or `-F -` with a heredoc).
    pub commit: Option<Option<String>>,
    pub push: bool,
}

pub fn plan(command: &str) -> Plan {
    let (script, bodies) = heredocs(command);
    let mut p = Plan::default();
    for words in segments(&script) {
        let Some(g) = words.iter().position(|w| w == "git" || w.ends_with("/git")) else {
            continue;
        };
        let mut rest = words[g + 1..].iter();
        let mut sub = None;
        while let Some(w) = rest.next() {
            if ["-C", "-c", "--git-dir", "--work-tree", "--namespace"].contains(&w.as_str()) {
                rest.next();
            } else if !w.starts_with('-') {
                sub = Some(w.as_str());
                break;
            }
        }
        match sub {
            Some("push") => p.push = true,
            Some("commit") => {
                let args: Vec<&String> = rest.collect();
                p.commit = Some(message(&args, &bodies));
            }
            _ => {}
        }
    }
    p
}

fn message(args: &[&String], bodies: &[String]) -> Option<String> {
    let heredoc = || bodies.first().cloned();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        let short_flags = a.len() > 1
            && a.starts_with('-')
            && a[1..].chars().all(|c| c.is_ascii_alphabetic())
            && a.ends_with('m');
        let found = if a == "--message" || short_flags {
            it.next().map(|s| s.to_string())
        } else if let Some(m) = a.strip_prefix("--message=") {
            Some(m.to_string())
        } else if let Some(m) = a.strip_prefix("-m") {
            Some(m.to_string())
        } else if a == "-F" || a == "--file" {
            it.next()
                .filter(|f| f.as_str() == "-")
                .and_then(|_| heredoc())
        } else if a == "--file=-" || a == "-F-" {
            heredoc()
        } else {
            None
        };
        if let Some(m) = found {
            return if m.contains("$(") { heredoc() } else { Some(m) };
        }
    }
    None
}

/// Pulls heredoc bodies out of the command, so their text is neither run
/// through the segmenter nor mistaken for commands.
fn heredocs(command: &str) -> (String, Vec<String>) {
    let lines: Vec<&str> = command.split('\n').collect();
    let mut script = Vec::new();
    let mut bodies = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        script.push(line);
        i += 1;
        let Some(delim) = delimiter(line) else {
            continue;
        };
        if let Some(end) = lines[i..].iter().position(|l| l.trim() == delim) {
            bodies.push(lines[i..i + end].join("\n"));
            i += end + 1;
        }
    }
    (script.join("\n"), bodies)
}

fn delimiter(line: &str) -> Option<String> {
    let at = line
        .match_indices("<<")
        .find(|(at, _)| !line[at + 2..].starts_with('<'))?
        .0;
    let rest = line[at + 2..].trim_start_matches('-').trim_start();
    let word: String = match rest.chars().next()? {
        q @ ('\'' | '"') => rest[1..].chars().take_while(|&c| c != q).collect(),
        _ => rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect(),
    };
    (!word.is_empty()).then_some(word)
}

/// Splits on `;`, `&&`, `||`, `|`, `&`, newlines and parentheses outside
/// quotes, and unquotes each word.
fn segments(script: &str) -> Vec<Vec<String>> {
    let mut segs = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = script.chars().peekable();
    let end_word = |segs: &mut Vec<Vec<String>>, word: &mut Option<String>| {
        if let Some(w) = word.take() {
            segs.last_mut().unwrap().push(w);
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let w = word.get_or_insert_default();
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    w.push(q);
                }
            }
            '"' => {
                let w = word.get_or_insert_default();
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                            w.extend(chars.next());
                        }
                        _ => w.push(q),
                    }
                }
            }
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(n) => word.get_or_insert_default().push(n),
            },
            ';' | '&' | '|' | '\n' | '(' | ')' => {
                end_word(&mut segs, &mut word);
                segs.push(Vec::new());
            }
            c if c.is_whitespace() => end_word(&mut segs, &mut word),
            c => word.get_or_insert_default().push(c),
        }
    }
    end_word(&mut segs, &mut word);
    segs.retain(|s| !s.is_empty());
    segs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(m: &str) -> Plan {
        Plan {
            commit: Some(Some(m.into())),
            push: false,
        }
    }

    #[test]
    fn ignores_everything_but_commit_and_push() {
        for c in [
            "ls -la",
            "git status",
            "git log -1 --format=%s",
            "echo 'git commit -m x'",
            "cargo test",
        ] {
            assert_eq!(plan(c), Plan::default(), "{c}");
        }
    }

    #[test]
    fn finds_the_message() {
        assert_eq!(
            plan("git commit -m \"[gate] add it\""),
            commit("[gate] add it")
        );
        assert_eq!(
            plan("git add -A && git commit -am '[gate] add it'"),
            commit("[gate] add it")
        );
        assert_eq!(
            plan("git -C /x commit --message=\"[a] b\""),
            commit("[a] b")
        );
        assert_eq!(plan("git commit -m'[a] b' -m 'body'"), commit("[a] b"));
        assert_eq!(
            plan("git commit -m'[vm] fix the vm'"),
            commit("[vm] fix the vm")
        );
        assert_eq!(
            plan("git commit -m \"[a] say \\\"hi\\\"\""),
            commit("[a] say \"hi\"")
        );
    }

    #[test]
    fn reads_heredoc_messages() {
        let c = "git commit -F - <<'EOF'\n[gate] add it\n\nWhy.\nEOF";
        assert_eq!(plan(c), commit("[gate] add it\n\nWhy."));
        let c = "git commit -m \"$(cat <<'EOF'\n[gate] add it\nEOF\n)\"";
        assert_eq!(plan(c), commit("[gate] add it"));
    }

    #[test]
    fn commit_without_message_and_push() {
        assert_eq!(
            plan("git commit --amend --no-edit"),
            Plan {
                commit: Some(None),
                push: false
            }
        );
        assert_eq!(
            plan("git push origin main"),
            Plan {
                commit: None,
                push: true
            }
        );
        assert_eq!(
            plan("cd /repo && git commit -m '[a] b'; git push"),
            Plan {
                commit: Some(Some("[a] b".into())),
                push: true
            }
        );
    }

    #[test]
    fn heredoc_text_is_not_a_command() {
        let c = "cat > notes <<EOF\ngit push\nEOF";
        assert_eq!(plan(c), Plan::default());
    }
}
