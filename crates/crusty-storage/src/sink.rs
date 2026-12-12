use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime};

use crate::error::StorageError;
use crate::traits::LogSink;
use crate::types::{MessageKind, StoredMessage};

/// Sanitizes a network or target name for safe use as a single filesystem path component.
/// Prevents path traversal (`..`, `/`, `\`, NUL, control characters).
#[must_use]
pub fn sanitize_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '/' | '\\' | '\0' => out.push('_'),
            c if c.is_control() => out.push('_'),
            c => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "_unnamed".into();
    }
    // Neutralize any remaining `..` sequences just in case.
    trimmed.replace("..", "__")
}

fn utc_datetime_from_ms(ts_ms: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ts_ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn format_rfc3339_secs(dt: OffsetDateTime) -> String {
    let truncated = dt.replace_nanosecond(0).unwrap_or(dt);
    truncated
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn format_ymd(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SinkKey {
    network: String,
    target: String,
}

const MAX_OPEN_FILES: usize = 64;

struct OpenLogFile {
    date: Date,
    last_used: u64,
    writer: BufWriter<File>,
}

struct RotatingSinkInner {
    base_dir: PathBuf,
    extension: &'static str,
    files: HashMap<SinkKey, OpenLogFile>,
    tick: u64,
}

impl RotatingSinkInner {
    fn new(base_dir: PathBuf, extension: &'static str) -> Self {
        Self {
            base_dir,
            extension,
            files: HashMap::new(),
            tick: 0,
        }
    }

    fn write_line(
        &mut self,
        network: &str,
        target: &str,
        date: Date,
        line: &str,
    ) -> Result<(), StorageError> {
        self.tick = self.tick.wrapping_add(1);
        let now_tick = self.tick;

        let safe_net = sanitize_path_segment(network);
        let safe_target = sanitize_path_segment(target);
        let key = SinkKey {
            network: safe_net.clone(),
            target: safe_target.clone(),
        };

        let needs_reopen = match self.files.get(&key) {
            Some(open) => open.date != date,
            None => true,
        };

        if needs_reopen {
            if let Some(mut prev) = self.files.remove(&key) {
                prev.writer.flush()?;
            }
            // Evict least-recently-used file handle when at capacity to prevent FD exhaustion.
            if self.files.len() >= MAX_OPEN_FILES {
                if let Some(lru_key) = self
                    .files
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                {
                    if let Some(mut evicted) = self.files.remove(&lru_key) {
                        let _ = evicted.writer.flush();
                    }
                }
            }
            let dir = self.base_dir.join(&safe_net).join(&safe_target);
            std::fs::create_dir_all(&dir)?;
            let filename = format!("{}.{}", format_ymd(date), self.extension);
            let file_path = dir.join(filename);
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(file_path)?;
            self.files.insert(
                key.clone(),
                OpenLogFile {
                    date,
                    last_used: now_tick,
                    writer: BufWriter::new(file),
                },
            );
        }

        let open = self.files.get_mut(&key).expect("just inserted");
        open.last_used = now_tick;
        open.writer.write_all(line.as_bytes())?;
        open.writer.write_all(b"\n")?;
        Ok(())
    }

    fn flush_all(&mut self) -> Result<(), StorageError> {
        let mut first_err: Option<std::io::Error> = None;
        for open in self.files.values_mut() {
            if let Err(e) = open.writer.flush() {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err.into());
        }
        Ok(())
    }
}

/// Human- and grep-friendly daily-rotated flat-file log sink.
///
/// Layout: `<base_dir>/<network>/<target>/<YYYY-MM-DD>.log`
pub struct PlainTextSink {
    inner: Mutex<RotatingSinkInner>,
}

impl PlainTextSink {
    #[must_use]
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        Self {
            inner: Mutex::new(RotatingSinkInner::new(
                base_dir.as_ref().to_path_buf(),
                "log",
            )),
        }
    }

    /// Formats a [`StoredMessage`] into a single plain-text log line (without trailing newline).
    #[must_use]
    pub fn format_line(msg: &StoredMessage) -> String {
        let dt = utc_datetime_from_ms(msg.ts_ms);
        let ts = format_rfc3339_secs(dt);
        let nick = msg.sender_nick.as_deref().unwrap_or("*");

        match msg.kind {
            MessageKind::Privmsg => format!("[{ts}] <{nick}> {}", msg.body),
            MessageKind::Notice => format!("[{ts}] -{nick}- {}", msg.body),
            MessageKind::Action => format!("[{ts}] * {nick} {}", msg.body),
            MessageKind::Join => format!("[{ts}] --> {nick} joined"),
            MessageKind::Part => {
                if msg.body.is_empty() {
                    format!("[{ts}] <-- {nick} parted")
                } else {
                    format!("[{ts}] <-- {nick} parted ({})", msg.body)
                }
            }
            MessageKind::Quit => {
                if msg.body.is_empty() {
                    format!("[{ts}] <-- {nick} quit")
                } else {
                    format!("[{ts}] <-- {nick} quit ({})", msg.body)
                }
            }
            MessageKind::Nick => format!("[{ts}] --- {nick} is now known as {}", msg.body),
            MessageKind::Topic => format!("[{ts}] --- {nick} changed topic: {}", msg.body),
            MessageKind::Mode => format!("[{ts}] --- {nick} set mode {}", msg.body),
            MessageKind::Kick => format!("[{ts}] <-- {nick} kicked: {}", msg.body),
        }
    }
}

#[async_trait]
impl LogSink for PlainTextSink {
    async fn write(&self, msg: &StoredMessage) -> Result<(), StorageError> {
        let dt = utc_datetime_from_ms(msg.ts_ms);
        let line = Self::format_line(msg);
        let mut guard = self.inner.lock().expect("PlainTextSink mutex poisoned");
        guard.write_line(&msg.network, &msg.target, dt.date(), &line)
    }

    async fn flush(&self) -> Result<(), StorageError> {
        let mut guard = self.inner.lock().expect("PlainTextSink mutex poisoned");
        guard.flush_all()
    }
}

/// Structured JSON Lines (JSONL) daily-rotated flat-file log sink.
///
/// Layout: `<base_dir>/<network>/<target>/<YYYY-MM-DD>.jsonl`
pub struct JsonlSink {
    inner: Mutex<RotatingSinkInner>,
}

impl JsonlSink {
    #[must_use]
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        Self {
            inner: Mutex::new(RotatingSinkInner::new(
                base_dir.as_ref().to_path_buf(),
                "jsonl",
            )),
        }
    }
}

#[async_trait]
impl LogSink for JsonlSink {
    async fn write(&self, msg: &StoredMessage) -> Result<(), StorageError> {
        let dt = utc_datetime_from_ms(msg.ts_ms);
        let line = serde_json::to_string(msg)?;
        let mut guard = self.inner.lock().expect("JsonlSink mutex poisoned");
        guard.write_line(&msg.network, &msg.target, dt.date(), &line)
    }

    async fn flush(&self) -> Result<(), StorageError> {
        let mut guard = self.inner.lock().expect("JsonlSink mutex poisoned");
        guard.flush_all()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::{StoredId, TargetKind};

    fn make_stored(target: &str, ts_ms: i64, kind: MessageKind, body: &str) -> StoredMessage {
        StoredMessage {
            id: StoredId(1),
            network: "libera".into(),
            target: target.into(),
            target_display: target.into(),
            target_kind: TargetKind::Channel,
            ts_ms,
            msgid: None,
            kind,
            sender_nick: Some("alice".into()),
            sender_mask: Some("alice!u@h".into()),
            account: None,
            body: body.into(),
            tags: BTreeMap::new(),
            is_highlight: false,
        }
    }

    #[test]
    fn sanitize_prevents_path_traversal() {
        let s = sanitize_path_segment("../evil/../../etc");
        assert!(!s.contains(".."));
        assert!(!s.contains('/'));
        assert_eq!(s, "___evil_______etc");
        assert_eq!(sanitize_path_segment(".."), "_unnamed");
        assert_eq!(sanitize_path_segment("#rust"), "#rust");
    }

    #[tokio::test]
    async fn plaintext_and_jsonl_sinks_rotate_daily_and_stay_inside_base() {
        let dir = tempfile::TempDir::new().unwrap();
        let pt = PlainTextSink::new(dir.path());
        let jsonl = JsonlSink::new(dir.path());

        // Day 1: 2026-12-11T18:00:00Z
        let day1 = (OffsetDateTime::parse("2026-12-11T18:00:00Z", &Rfc3339)
            .unwrap()
            .unix_timestamp_nanos()
            / 1_000_000) as i64;
        // Day 2: 2026-12-12T00:05:00Z
        let day2 = (OffsetDateTime::parse("2026-12-12T00:05:00Z", &Rfc3339)
            .unwrap()
            .unix_timestamp_nanos()
            / 1_000_000) as i64;

        let m1 = make_stored("#rust", day1, MessageKind::Privmsg, "hello day 1");
        let m2 = make_stored("#rust", day1 + 1000, MessageKind::Action, "waves");
        let m3 = make_stored("#rust", day2, MessageKind::Join, "");
        let traversal = make_stored("../../etc/passwd", day1, MessageKind::Privmsg, "nope");

        for m in [&m1, &m2, &m3, &traversal] {
            pt.write(m).await.unwrap();
            jsonl.write(m).await.unwrap();
        }
        pt.flush().await.unwrap();
        jsonl.flush().await.unwrap();

        let day1_log =
            std::fs::read_to_string(dir.path().join("libera/#rust/2026-12-11.log")).unwrap();
        assert_eq!(
            day1_log,
            "[2026-12-11T18:00:00Z] <alice> hello day 1\n[2026-12-11T18:00:01Z] * alice waves\n"
        );

        let day2_log =
            std::fs::read_to_string(dir.path().join("libera/#rust/2026-12-12.log")).unwrap();
        assert_eq!(day2_log, "[2026-12-12T00:05:00Z] --> alice joined\n");

        let day1_jsonl =
            std::fs::read_to_string(dir.path().join("libera/#rust/2026-12-11.jsonl")).unwrap();
        let parsed: StoredMessage =
            serde_json::from_str(day1_jsonl.lines().next().unwrap()).unwrap();
        assert_eq!(parsed, m1);

        // Traversal target stayed inside base_dir under sanitized segment
        let safe_path = dir
            .path()
            .join("libera")
            .join(sanitize_path_segment("../../etc/passwd"))
            .join("2026-12-11.log");
        assert!(safe_path.exists());
    }
}
