use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::IpcError;
use crate::rpc::WireFrame;

/// Default maximum NDJSON line length (1 MiB per `docs/ipc-protocol.md`).
pub const DEFAULT_MAX_FRAME_LEN: usize = 1024 * 1024;

/// Bounded NDJSON reader preventing OOM on oversized or unterminated frames.
pub struct NdjsonReader<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
    max_frame_len: usize,
}

impl<R: AsyncRead + Unpin> NdjsonReader<R> {
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self::with_max_len(reader, DEFAULT_MAX_FRAME_LEN)
    }

    #[must_use]
    pub fn with_max_len(reader: R, max_frame_len: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            buf: Vec::with_capacity(1024),
            max_frame_len,
        }
    }

    /// Reads and parses the next JSON-RPC 2.0 [`WireFrame`], returning `Ok(None)` on clean EOF.
    ///
    /// Cancellation-safe: partial bytes already consumed from `BufReader` remain in
    /// `self.buf` across calls if this future is dropped inside `tokio::select!`.
    pub async fn read_frame(&mut self) -> Result<Option<WireFrame>, IpcError> {
        loop {
            loop {
                let available = self.reader.fill_buf().await?;
                if available.is_empty() {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    let take = pos + 1;
                    let actual = self.buf.len() + take;
                    if actual > self.max_frame_len {
                        self.reader.consume(take);
                        self.buf.clear();
                        return Err(IpcError::FrameTooLarge {
                            max: self.max_frame_len,
                            actual,
                        });
                    }
                    self.buf.extend_from_slice(&available[..take]);
                    self.reader.consume(take);
                    break;
                }
                let len = available.len();
                let actual = self.buf.len() + len;
                if actual > self.max_frame_len {
                    self.reader.consume(len);
                    self.buf.clear();
                    return Err(IpcError::FrameTooLarge {
                        max: self.max_frame_len,
                        actual,
                    });
                }
                self.buf.extend_from_slice(available);
                self.reader.consume(len);
            }

            let raw = std::mem::take(&mut self.buf);
            let line = std::str::from_utf8(&raw)
                .map_err(|e| IpcError::InvalidFrame(format!("non-UTF-8 NDJSON frame: {e}")))?
                .trim();
            if line.is_empty() {
                continue;
            }
            return Ok(Some(WireFrame::from_json_str(line)?));
        }
    }
}

/// NDJSON frame writer emitting one JSON object per `\n`-terminated line.
pub struct NdjsonWriter<W> {
    writer: W,
    max_frame_len: usize,
}

impl<W: AsyncWrite + Unpin> NdjsonWriter<W> {
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self::with_max_len(writer, DEFAULT_MAX_FRAME_LEN)
    }

    #[must_use]
    pub fn with_max_len(writer: W, max_frame_len: usize) -> Self {
        Self {
            writer,
            max_frame_len,
        }
    }

    pub async fn write_frame(&mut self, frame: &WireFrame) -> Result<(), IpcError> {
        let json = frame.to_json_string()?;
        let frame_len = json.len() + 1;
        if frame_len > self.max_frame_len {
            return Err(IpcError::FrameTooLarge {
                max: self.max_frame_len,
                actual: frame_len,
            });
        }
        self.writer.write_all(json.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reader_enforces_max_frame_ceiling() {
        let (mut tx, rx) = tokio::io::duplex(256);
        let task = tokio::spawn(async move {
            let _ = tx.write_all(&[b'a'; 128]).await;
        });

        let mut reader = NdjsonReader::with_max_len(rx, 64);
        let err = reader.read_frame().await.unwrap_err();
        assert!(matches!(err, IpcError::FrameTooLarge { max: 64, .. }));
        let _ = task.await;
    }

    #[tokio::test]
    async fn reader_is_cancel_safe_across_select_cancellation() {
        let (mut tx, rx) = tokio::io::duplex(256);
        let mut reader = NdjsonReader::new(rx);

        // Write first half of a JSON-RPC frame without trailing newline
        let full = r#"{"jsonrpc":"2.0","id":1,"method":"session.ping","params":{}}"#;
        let (part1, part2) = full.split_at(24);
        tx.write_all(part1.as_bytes()).await.unwrap();
        tx.flush().await.unwrap();

        // Poll read_frame inside select! and cancel it after it consumes part1
        let cancelled = tokio::select! {
            _ = reader.read_frame() => false,
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => true,
        };
        assert!(cancelled);

        // Now send the remainder + newline and ensure the full frame parses cleanly
        tx.write_all(format!("{part2}\n").as_bytes()).await.unwrap();
        tx.flush().await.unwrap();

        let frame = reader.read_frame().await.unwrap().expect("complete frame");
        match frame {
            WireFrame::Request(req) => assert_eq!(req.method, "session.ping"),
            other => panic!("expected request, got {other:?}"),
        }
    }
}
