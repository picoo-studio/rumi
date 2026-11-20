use std::io;

use bytes::Bytes;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::protocol::MAX_FRAME;

#[derive(Debug)]
struct OversizedFrame {
    len: usize,
    discarded: bool,
}

impl std::fmt::Display for OversizedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "frame too big: {} bytes exceeds {MAX_FRAME} byte limit",
            self.len
        )
    }
}

impl std::error::Error for OversizedFrame {}

fn oversized_frame_error(len: usize, discarded: bool) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        OversizedFrame { len, discarded },
    )
}

struct FrameBody {
    bytes: Vec<u8>,
    oversized: Option<usize>,
}

impl io::Write for FrameBody {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = self.bytes.len() - 4 + buf.len();
        if len > MAX_FRAME {
            self.oversized = Some(len);
            return Err(oversized_frame_error(len, false));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stops serialization at MAX_FRAME rather than allocating the entire payload first.
pub fn frame_of(msg: &impl Serialize) -> io::Result<Bytes> {
    let mut body = FrameBody {
        bytes: vec![0; 4],
        oversized: None,
    };
    if let Err(error) = serde_json::to_writer(&mut body, msg) {
        return Err(match body.oversized {
            Some(len) => oversized_frame_error(len, false),
            None => io::Error::new(io::ErrorKind::InvalidData, error),
        });
    }
    let len = body.bytes.len() - 4;
    body.bytes[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(Bytes::from(body.bytes))
}

pub async fn write_msg(
    w: &mut (impl AsyncWriteExt + Unpin),
    msg: &impl Serialize,
) -> io::Result<()> {
    let framed = frame_of(msg)?;
    w.write_all(&framed).await?;
    w.flush().await?;
    Ok(())
}

pub async fn write_frame(w: &mut (impl AsyncWriteExt + Unpin), frame: &[u8]) -> io::Result<()> {
    w.write_all(frame).await?;
    w.flush().await?;
    Ok(())
}

/// JSON 错误或已完整排空的超长帧不破坏边界；未排空的帧不能跳。
pub fn skippable_frame(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidData
        && e.get_ref()
            .and_then(|error| error.downcast_ref::<OversizedFrame>())
            .is_none_or(|frame| frame.discarded)
}

/// Not cancellation-safe. In a repeating `select!`, pin and reuse the same future
/// until it completes; restarting after a partial read loses the frame boundary.
/// Oversized bodies are drained with bounded memory before returning a skippable error.
pub async fn read_msg<T: DeserializeOwned>(r: &mut (impl AsyncReadExt + Unpin)) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        let discarded = tokio::io::copy(&mut r.take(len as u64), &mut tokio::io::sink()).await?;
        if discarded != len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("incomplete oversized frame: discarded {discarded} of {len} bytes"),
            ));
        }
        return Err(oversized_frame_error(len, true));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
