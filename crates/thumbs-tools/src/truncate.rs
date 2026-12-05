//! Output caps shared by the tools.  The numbers match Pi's so a model sees
//! the same amount of text from either harness (goal 1).

pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;
/// Command output keeps its first lines, where compilers and test runners
/// put the first error, and its last, where the summary is, and cuts the
/// middle to a file.  Pi keeps 2000 lines of tail, but a model with a 32k
/// window can't carry several test runs that size: each one rides along in
/// every later request of the turn.  The bench's retry prompt clips test
/// output the same way.
pub const CMD_HEAD_LINES: usize = 60;
pub const CMD_HEAD_BYTES: usize = 5 * 1024;
pub const CMD_TAIL_LINES: usize = 40;
pub const CMD_TAIL_BYTES: usize = 3 * 1024;
/// Grep match lines longer than this are cut, so one minified file can't eat
/// the whole byte budget.
pub const MAX_LINE_CHARS: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Lines,
    Bytes,
}

#[derive(Debug, PartialEq)]
pub struct Truncated {
    pub content: String,
    /// `None` when everything fit.
    pub by: Option<By>,
    pub total_lines: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// Head: the first line alone is over the byte cap, so nothing is shown.
    pub first_line_too_long: bool,
    /// Tail: the one line shown is the end of a longer line.
    pub last_line_partial: bool,
}

/// Lines as Pi counts them: a trailing newline doesn't start another line.
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        v.pop();
    }
    v
}

fn untouched(text: &str, total_lines: usize) -> Truncated {
    Truncated {
        content: text.to_string(),
        by: None,
        total_lines,
        output_lines: total_lines,
        output_bytes: text.len(),
        first_line_too_long: false,
        last_line_partial: false,
    }
}

/// Keeps whole lines from the start, for file reads.
pub fn head(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let all = lines(text);
    if all.len() <= max_lines && text.len() <= max_bytes {
        return untouched(text, all.len());
    }
    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut by = By::Lines;
    for line in all.iter().take(max_lines) {
        let cost = line.len() + usize::from(!out.is_empty());
        if bytes + cost > max_bytes {
            by = By::Bytes;
            break;
        }
        out.push(line);
        bytes += cost;
    }
    Truncated {
        first_line_too_long: out.is_empty() && by == By::Bytes,
        content: out.join("\n"),
        by: Some(by),
        total_lines: all.len(),
        output_lines: out.len(),
        output_bytes: bytes,
        last_line_partial: false,
    }
}

/// Keeps whole lines from the end, for command output, where the error is
/// usually last.  A last line too long to fit is shown by its end.
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let all = lines(text);
    if all.len() <= max_lines && text.len() <= max_bytes {
        return untouched(text, all.len());
    }
    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut by = By::Lines;
    let mut partial = false;
    for line in all.iter().rev().take(max_lines) {
        let sep = usize::from(!out.is_empty());
        if bytes + line.len() + sep > max_bytes {
            by = By::Bytes;
            let room = max_bytes.saturating_sub(bytes + sep);
            let only_blank_after = out.iter().all(|l| l.trim().is_empty());
            if out.is_empty() || (!line.trim().is_empty() && only_blank_after && room > 0) {
                let cut = end_within(line, room);
                bytes += cut.len() + sep;
                out.push(cut);
                partial = true;
            }
            break;
        }
        out.push(line);
        bytes += line.len() + sep;
    }
    out.reverse();
    Truncated {
        content: out.join("\n"),
        by: Some(by),
        total_lines: all.len(),
        output_lines: out.len(),
        output_bytes: bytes,
        first_line_too_long: false,
        last_line_partial: partial,
    }
}

/// The longest suffix of `s` that fits in `max` bytes, on a char boundary.
fn end_within(s: &str, max: usize) -> &str {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// The longest prefix of `s` that fits in `max` bytes, on a char boundary.
pub fn start_within(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Cuts one line to `max` chars, saying so.
pub fn line(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((at, _)) => (format!("{}... [truncated]", &s[..at]), true),
        None => (s.to_string(), false),
    }
}

pub fn size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_leaves_small_text_alone() {
        let t = head("a\nb\n", 10, 100);
        assert_eq!(t.content, "a\nb\n");
        assert_eq!(t.by, None);
        assert_eq!(t.total_lines, 2);
    }

    #[test]
    fn head_cuts_by_lines_then_bytes() {
        let t = head("1\n2\n3\n4", 2, 100);
        assert_eq!((t.content.as_str(), t.by), ("1\n2", Some(By::Lines)));
        let t = head("aaaa\nbbbb\ncccc", 100, 9);
        assert_eq!((t.content.as_str(), t.by), ("aaaa\nbbbb", Some(By::Bytes)));
    }

    #[test]
    fn head_flags_a_first_line_over_the_cap() {
        let t = head(&"x".repeat(50), 10, 10);
        assert!(t.first_line_too_long);
        assert_eq!(t.content, "");
    }

    #[test]
    fn tail_keeps_the_end() {
        let t = tail("1\n2\n3\n4\n", 2, 100);
        assert_eq!(
            (t.content.as_str(), t.by, t.total_lines),
            ("3\n4", Some(By::Lines), 4)
        );
        let t = tail("aaaa\nbbbb\ncccc", 100, 9);
        assert_eq!((t.content.as_str(), t.by), ("bbbb\ncccc", Some(By::Bytes)));
    }

    #[test]
    fn tail_shows_the_end_of_one_huge_line() {
        let t = tail(&format!("{}é{}", "a".repeat(20), "z".repeat(5)), 10, 7);
        assert!(t.last_line_partial);
        assert_eq!(t.content, "ézzzzz");
    }

    #[test]
    fn line_cuts_on_chars() {
        assert_eq!(line("héllo", 3), ("hél... [truncated]".into(), true));
        assert_eq!(line("hi", 3), ("hi".into(), false));
    }

    #[test]
    fn sizes_read_like_pi() {
        assert_eq!(size(10), "10B");
        assert_eq!(size(50 * 1024), "50.0KB");
        assert_eq!(size(3 * 1024 * 1024), "3.0MB");
    }
}
