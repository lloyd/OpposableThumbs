//! Just enough RFC 3339 to put events on a time axis, so the crate doesn't
//! carry a date library for one format it wrote itself.

/// Milliseconds since the Unix epoch for `YYYY-MM-DD`, or that followed by
/// `THH:MM[:SS[.fff]]` and an optional `Z` or `±HH:MM` offset.
pub fn parse_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut ms = days_from_civil(y, mo, d) * 86_400_000;
    if b.len() == 10 {
        return Some(ms);
    }
    if b[10] != b'T' && b[10] != b' ' {
        return None;
    }
    let rest = &s[11..];
    let (clock, offset) = split_offset(rest);
    let mut parts = clock.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let sec = parts.next().unwrap_or("0");
    let (whole, frac) = sec.split_once('.').unwrap_or((sec, ""));
    let whole: i64 = whole.parse().ok()?;
    let frac_ms = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().chain("000".chars()).take(3).collect();
        digits.parse::<i64>().ok()?
    };
    ms += ((h * 60 + m) * 60 + whole) * 1000 + frac_ms;
    Some(ms - offset? * 60_000)
}

/// Splits `HH:MM:SS.fffZ` or `HH:MM:SS+02:00` into the clock and the offset
/// in minutes east of UTC.
fn split_offset(rest: &str) -> (&str, Option<i64>) {
    if let Some(clock) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        return (clock, Some(0));
    }
    if let Some(i) = rest.rfind(['+', '-']) {
        let (clock, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let (oh, om) = off[1..].split_once(':').unwrap_or((&off[1..], "0"));
        return match (oh.parse::<i64>(), om.parse::<i64>()) {
            (Ok(h), Ok(m)) => (clock, Some(sign * (h * 60 + m))),
            _ => (rest, None),
        };
    }
    (rest, Some(0))
}

/// RFC 3339 with milliseconds in UTC, the format traces are written in.
pub fn format_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, mo, d) = civil_from_days(days);
    let (h, rem) = (rem / 3_600_000, rem % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    let (s, f) = (rem / 1000, rem % 1000);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{f:03}Z")
}

/// A duration the way a person reads it: 840ms, 3.2s, 4m05s, 1h02m.
pub fn human_ms(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms}ms"),
        1000..=59_999 => format!("{:.1}s", ms as f64 / 1000.0),
        60_000..=3_599_999 => format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000),
        _ => format!("{}h{:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000),
    }
}

// Howard Hinnant's civil calendar algorithms, valid for any proleptic
// Gregorian date a trace could carry.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_offsets() {
        let s = "2026-12-04T19:30:01.120Z";
        let ms = parse_ms(s).unwrap();
        assert_eq!(format_ms(ms), s);
        assert_eq!(parse_ms("1970-01-01"), Some(0));
        assert_eq!(parse_ms("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_ms("2026-12-04T19:30:01.1Z"), Some(ms - 20));
        assert_eq!(parse_ms("nope"), None);
        assert_eq!(human_ms(840), "840ms");
        assert_eq!(human_ms(3200), "3.2s");
        assert_eq!(human_ms(245_000), "4m05s");
    }
}
