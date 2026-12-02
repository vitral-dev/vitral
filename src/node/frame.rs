//! Length-prefixed JSON frames: a 4-byte big-endian length, then that many bytes of UTF-8 JSON.
//! The same format runs both ways between the engine and `runner/worker.mjs`.

use std::fmt;
use std::io;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest frame either side accepts. The worker enforces the same number.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    /// A frame whose length is over the limit. On read it is refused before any allocation.
    TooLarge(usize),
    /// The stream ended inside a frame.
    Truncated,
    Json(serde_json::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "frame i/o: {e}"),
            FrameError::TooLarge(n) => write!(
                f,
                "frame of {n} bytes exceeds the {MAX_FRAME_BYTES} byte limit"
            ),
            FrameError::Truncated => write!(f, "stream ended inside a frame"),
            FrameError::Json(e) => write!(f, "frame is not valid JSON: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    frame: &Value,
) -> Result<(), FrameError> {
    let body = serde_json::to_vec(frame).map_err(FrameError::Json)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(body.len()));
    }
    // One write, so a frame is never interleaved with another writer's.
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    w.write_all(&out).await.map_err(FrameError::Io)?;
    w.flush().await.map_err(FrameError::Io)
}

/// Reads one frame. `Ok(None)` is a clean end of stream between frames.
/// Not cancel-safe: do not race it in `select!`; read from a task and receive from a channel.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Value>, FrameError> {
    let mut head = [0u8; 4];
    let mut got = 0;
    while got < head.len() {
        match r.read(&mut head[got..]).await.map_err(FrameError::Io)? {
            0 if got == 0 => return Ok(None),
            0 => return Err(FrameError::Truncated),
            n => got += n,
        }
    }
    let len = u32::from_be_bytes(head) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => FrameError::Truncated,
        _ => FrameError::Io(e),
    })?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(FrameError::Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn roundtrip() {
        let frame =
            json!({"type": "call", "seq": 7, "payload": {"name": "ü", "args": [1, null, "x"]}});
        let mut buf = Vec::new();
        write_frame(&mut buf, &frame).await.unwrap();
        write_frame(&mut buf, &json!("second")).await.unwrap();
        let mut r = &buf[..];
        assert_eq!(read_frame(&mut r).await.unwrap(), Some(frame));
        assert_eq!(read_frame(&mut r).await.unwrap(), Some(json!("second")));
        assert!(read_frame(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn length_is_big_endian() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!(1)).await.unwrap();
        assert_eq!(buf, [0, 0, 0, 1, b'1']);
    }

    #[tokio::test]
    async fn oversize_is_refused_before_allocating() {
        // A header that promises far more than the limit, with no body behind it.
        let header = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        let mut r = &header[..];
        match read_frame(&mut r).await {
            Err(FrameError::TooLarge(n)) => assert_eq!(n, MAX_FRAME_BYTES + 1),
            other => panic!("expected TooLarge, got {other:?}"),
        }
        let mut huge = (u32::MAX).to_be_bytes().to_vec();
        huge.extend_from_slice(b"x");
        assert!(matches!(
            read_frame(&mut &huge[..]).await,
            Err(FrameError::TooLarge(_))
        ));
    }

    #[tokio::test]
    async fn oversize_is_refused_on_write() {
        let big = Value::String("a".repeat(MAX_FRAME_BYTES));
        let mut buf = Vec::new();
        assert!(matches!(
            write_frame(&mut buf, &big).await,
            Err(FrameError::TooLarge(_))
        ));
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn truncated_header_and_body() {
        let mut r = &[0u8, 0][..];
        assert!(matches!(
            read_frame(&mut r).await,
            Err(FrameError::Truncated)
        ));
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"a": 1})).await.unwrap();
        buf.truncate(buf.len() - 2);
        assert!(matches!(
            read_frame(&mut &buf[..]).await,
            Err(FrameError::Truncated)
        ));
    }

    #[tokio::test]
    async fn invalid_json_is_an_error() {
        let mut buf = 3u32.to_be_bytes().to_vec();
        buf.extend_from_slice(b"{no");
        assert!(matches!(
            read_frame(&mut &buf[..]).await,
            Err(FrameError::Json(_))
        ));
    }
}
