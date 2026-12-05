//! The trace writer (rules 14 and 15): one JSON line per event in
//! `<trace_dir>/<session>.jsonl`, big payloads in `<trace_dir>/blobs/<sha256>`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use thumbs_proto::{BlobRef, Event};

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Content-addressed, so the same request sent twice is stored once.
#[derive(Clone, Debug)]
pub struct Blobs {
    dir: PathBuf,
}

impl Blobs {
    pub fn new(trace_dir: &Path) -> Blobs {
        let dir = trace_dir.join("blobs");
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("thumbs: can't create blob store {}: {e}", dir.display());
        }
        Blobs { dir }
    }

    /// Stores `bytes` and returns `blob:<hex>`.  A failed write still returns
    /// the ref: losing a payload must not stop a session, and the hash still
    /// says what was there.
    pub fn put(&self, bytes: &[u8]) -> BlobRef {
        let hex = sha256_hex(bytes);
        let path = self.dir.join(&hex);
        if !path.exists() {
            let tmp = self.dir.join(format!(".{hex}.tmp"));
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
        format!("blob:{hex}")
    }

    pub fn get(&self, blob: &str) -> Option<Vec<u8>> {
        fs::read(self.dir.join(blob.strip_prefix("blob:").unwrap_or(blob))).ok()
    }
}

/// One session's trace file.
pub struct TraceFile {
    file: Mutex<Option<File>>,
}

impl TraceFile {
    /// Opens a fresh trace.  An old trace under the same id (the `main`
    /// session of a previous node run) is moved aside rather than appended
    /// to, because its sequence numbers would collide with ours.
    /// A trace that can't be opened is reported and skipped, never fatal:
    /// the session still runs and clients still see its events.
    pub fn create(trace_dir: &Path, session: &str) -> TraceFile {
        let path = trace_dir.join(format!("{session}.jsonl"));
        let open = || -> std::io::Result<File> {
            fs::create_dir_all(trace_dir)?;
            if path.exists() {
                let secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                fs::rename(&path, trace_dir.join(format!("{session}-{secs}.jsonl")))?;
            }
            OpenOptions::new().create(true).append(true).open(&path)
        };
        let file = open()
            .map_err(|e| eprintln!("thumbs: can't open trace {}: {e}", path.display()))
            .ok();
        TraceFile {
            file: Mutex::new(file),
        }
    }

    /// Opens an existing trace to add to, for a resumed session.
    pub fn append(trace_dir: &Path, session: &str) -> anyhow::Result<TraceFile> {
        let path = trace_dir.join(format!("{session}.jsonl"));
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| anyhow::anyhow!("can't reopen trace {}: {e}", path.display()))?;
        Ok(TraceFile {
            file: Mutex::new(Some(file)),
        })
    }

    pub fn write(&self, event: &Event) {
        let mut guard = self.file.lock().unwrap();
        if let Some(f) = guard.as_mut() {
            let mut line = thumbs_proto::to_line(event);
            line.push('\n');
            if let Err(e) = f.write_all(line.as_bytes()) {
                eprintln!(
                    "thumbs: trace write failed for session {}, tracing stopped: {e}",
                    event.session
                );
                *guard = None;
            }
        }
    }
}

/// RFC 3339 with milliseconds, UTC, from the system clock.
pub fn now_rfc3339() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs();
    let (y, m, day) = civil_from_days((secs / 86_400) as i64);
    let s = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm), so
/// timestamps don't need a date crate.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_791), (2026, 12, 4));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        let now = now_rfc3339();
        assert_eq!(now.len(), "2026-12-04T19:30:01.120Z".len());
    }

    #[test]
    fn blobs_are_content_addressed() {
        let dir = std::env::temp_dir().join(format!("thumbs-blobs-{}", std::process::id()));
        let b = Blobs::new(&dir);
        let r = b.put(b"hello");
        assert_eq!(
            r,
            "blob:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(b.get(&r).unwrap(), b"hello");
        let _ = fs::remove_dir_all(dir);
    }
}
