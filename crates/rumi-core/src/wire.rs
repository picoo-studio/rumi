use std::io;

use bytes::Bytes;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::protocol::MAX_FRAME;

fn oversized_frame_error(len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("frame too big: {len} bytes exceeds {MAX_FRAME} byte limit"),
    )
}

pub fn frame_of(msg: &impl Serialize) -> io::Result<Bytes> {
    let body =
        serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME {
        return Err(oversized_frame_error(body.len()));
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&body);
    Ok(Bytes::from(buf))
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

/// 整帧已读完、JSON 不认识。流还对齐，可以丢掉。超长帧没读 body，不能跳。
pub fn skippable_frame(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidData && !e.to_string().contains("frame too big")
}

/// Not cancellation-safe. In a repeating `select!`, pin and reuse the same future
/// until it completes; restarting after a partial read loses the frame boundary.
pub async fn read_msg<T: DeserializeOwned>(r: &mut (impl AsyncReadExt + Unpin)) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(oversized_frame_error(len));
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
    async fn oversized_frame_error_reports_declared_length_without_reading_body() {
        let declared_len = MAX_FRAME + 1;
        let header = (declared_len as u32).to_le_bytes();
        let err = read_msg::<serde_json::Value>(&mut &header[..])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(&declared_len.to_string()));
        assert!(err.to_string().contains(&MAX_FRAME.to_string()));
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
    fn parse_error_is_skippable_oversize_is_not() {
        let parse = io::Error::new(io::ErrorKind::InvalidData, "unknown variant `pulse`");
        assert!(skippable_frame(&parse));
        let big = io::Error::new(io::ErrorKind::InvalidData, "frame too big");
        assert!(!skippable_frame(&big));
        let eof = io::Error::new(io::ErrorKind::UnexpectedEof, "early eof");
        assert!(!skippable_frame(&eof));
    }
}
