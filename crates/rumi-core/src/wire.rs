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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn image_frames_above_old_limit_round_trip() {
        use crate::protocol::{ClientMsg, Image};

        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(1024 * 1024, 0);
        let image = Image::from_png(&bytes).unwrap();
        let msg = ClientMsg::Ask {
            text: "describe".into(),
            to: None,
            runner: None,
            images: vec![image.clone()],
            id: String::new(),
        };
        let frame = frame_of(&msg).unwrap();
        assert!(frame.len() > 1024 * 1024);
        let decoded: ClientMsg = read_msg(&mut &frame[..]).await.unwrap();
        assert!(matches!(decoded, ClientMsg::Ask { images, .. } if images == vec![image]));
        let err = frame_of(&"x".repeat(MAX_FRAME)).unwrap_err();
        assert!(err.to_string().contains("frame too big"));
    }

    #[tokio::test]
    async fn oversized_header_without_body_is_not_skippable() {
        let header = u32::MAX.to_le_bytes();
        let err = read_msg::<serde_json::Value>(&mut &header[..])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains(&u32::MAX.to_string()));
        assert!(!skippable_frame(&err));
    }

    #[tokio::test]
    async fn oversized_frame_is_drained_with_bounded_reads_and_next_frame_survives() {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };
        use tokio::io::{AsyncRead, ReadBuf};

        struct BoundedRead<R> {
            inner: R,
            largest: usize,
        }
        impl<R: AsyncRead + Unpin> AsyncRead for BoundedRead<R> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                self.largest = self.largest.max(buf.remaining());
                assert!(buf.remaining() < MAX_FRAME);
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        let declared_len = MAX_FRAME + 1;
        let header = (declared_len as u32).to_le_bytes();
        let next = frame_of(&"fictional-observer").unwrap();
        let stream = (&header[..])
            .chain(tokio::io::repeat(0).take(declared_len as u64))
            .chain(&next[..]);
        let mut reader = BoundedRead {
            inner: stream,
            largest: 0,
        };
        let err = read_msg::<String>(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(&declared_len.to_string()));
        assert!(err.to_string().contains(&MAX_FRAME.to_string()));
        assert!(skippable_frame(&err));
        assert_eq!(
            read_msg::<String>(&mut reader).await.unwrap(),
            "fictional-observer"
        );
        assert!(reader.largest < MAX_FRAME);
    }

    #[tokio::test]
    async fn oversized_send_writes_nothing_and_serialization_stops_at_limit() {
        use serde::ser::SerializeSeq;
        use std::cell::Cell;

        struct Repeated<'a>(&'a Cell<usize>);
        impl Serialize for Repeated<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(None)?;
                let chunk = "x".repeat(MAX_FRAME / 2);
                for _ in 0..=MAX_FRAME / chunk.len() {
                    self.0.set(self.0.get() + 1);
                    seq.serialize_element(&chunk)?;
                }
                seq.end()
            }
        }
        let calls = Cell::new(0);
        let mut output = Vec::new();
        let err = write_msg(&mut output, &Repeated(&calls)).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("frame too big"));
        assert!(err.to_string().contains(&MAX_FRAME.to_string()));
        assert!(output.is_empty());
        assert_eq!(calls.get(), MAX_FRAME / (MAX_FRAME / 2));
    }

    #[tokio::test]
    async fn frame_limit_accepts_exact_boundary_and_rejects_one_byte_more() {
        let text = "x".repeat(MAX_FRAME - 2);
        let frame = frame_of(&text).unwrap();
        assert_eq!(frame.len(), MAX_FRAME + 4);
        assert_eq!(read_msg::<String>(&mut &frame[..]).await.unwrap(), text);
        let err = frame_of(&(text + "x")).unwrap_err();
        assert!(err.to_string().contains(&(MAX_FRAME + 1).to_string()));
    }

    #[tokio::test]
    async fn incomplete_header_or_body_is_not_skippable() {
        let frame = frame_of(&"partial").unwrap();
        for cut in [1, 3, 4, frame.len() - 1] {
            let err = read_msg::<String>(&mut &frame[..cut]).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(!skippable_frame(&err));
        }
    }

    #[test]
    fn only_completely_consumed_frames_are_skippable() {
        let parse = io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown variant `frame too big`",
        );
        assert!(skippable_frame(&parse));
        let big = oversized_frame_error(MAX_FRAME + 1, false);
        assert!(!skippable_frame(&big));
        assert!(skippable_frame(&oversized_frame_error(MAX_FRAME + 1, true)));
        let eof = io::Error::new(io::ErrorKind::UnexpectedEof, "early eof");
        assert!(!skippable_frame(&eof));
    }
}
