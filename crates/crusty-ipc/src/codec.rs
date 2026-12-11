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
    pub async fn read_frame(&mut self) -> Result<Option<WireFrame>, IpcError> {
        loop {
            self.buf.clear();
            let mut total = 0usize;

            loop {
                let available = self.reader.fill_buf().await?;
                if available.is_empty() {
                    if total == 0 {
                        return Ok(None);
                    }
                    break;
                }
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    let take = pos + 1;
                    if total + take > self.max_frame_len {
                        self.reader.consume(take);
                        return Err(IpcError::FrameTooLarge {
                            max: self.max_frame_len,
                            actual: total + take,
                        });
                    }
                    self.buf.extend_from_slice(&available[..take]);
                    self.reader.consume(take);
                    break;
                }
                let len = available.len();
                if total + len > self.max_frame_len {
                    return Err(IpcError::FrameTooLarge {
                        max: self.max_frame_len,
                        actual: total + len,
                    });
                }
                self.buf.extend_from_slice(available);
                total += len;
                self.reader.consume(len);
            }

            let line = std::str::from_utf8(&self.buf)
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
}
