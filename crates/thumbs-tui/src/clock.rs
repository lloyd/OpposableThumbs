//! Event times as local wall-clock time.  Events carry UTC (`at`), and the
//! standard library has no time zones, so the offset comes from `date` once.

use std::sync::OnceLock;

/// Seconds east of UTC, or 0 when `date` can't say.
pub fn local_offset() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .and_then(|o| parse_offset(String::from_utf8_lossy(&o.stdout).trim()))
            .unwrap_or(0)
    })
}

/// `+0530` or `-0800` as seconds.
pub fn parse_offset(s: &str) -> Option<i64> {
    let (sign, digits) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i64 = digits[..2].parse().ok()?;
    let m: i64 = digits[2..].parse().ok()?;
    Some(sign * (h * 3600 + m * 60))
}

/// `2026-12-05T05:12:24.535Z` as `21:12:24` at `offset` seconds from UTC.
pub fn clock(at: &str, offset: i64) -> Option<String> {
    let time = at.split_once('T')?.1;
    let field = |r: std::ops::Range<usize>| time.get(r)?.parse::<i64>().ok();
    let secs = field(0..2)? * 3600 + field(3..5)? * 60 + field(6..8)?;
    let local = (secs + offset).rem_euclid(86_400);
    Some(format!(
        "{:02}:{:02}:{:02}",
        local / 3600,
        local / 60 % 60,
        local % 60
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_moves_to_local_and_wraps_midnight() {
        assert_eq!(parse_offset("-0800"), Some(-8 * 3600));
        assert_eq!(parse_offset("+0530"), Some(5 * 3600 + 1800));
        assert_eq!(parse_offset("PST"), None);
        let at = "2026-12-05T05:12:24.535Z";
        assert_eq!(clock(at, -8 * 3600).as_deref(), Some("21:12:24"));
        assert_eq!(clock(at, 0).as_deref(), Some("05:12:24"));
        assert_eq!(clock("", 0), None);
    }
}
