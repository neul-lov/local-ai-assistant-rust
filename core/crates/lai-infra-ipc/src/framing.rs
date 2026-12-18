//! Length-prefixed framing: `uint32 big-endian length` + payload bytes.

use lai_contracts::errors::{ErrorCode, LaiError};
use lai_contracts::ipc::FRAME_HEADER_BYTES;
use tokio::io::{AsyncRead, AsyncReadExt};

/// A frame could not be read: a protocol problem (`BAD_FRAME`, `FRAME_TOO_LARGE`) or a transport
/// error (Python `ConnectionError`).
#[derive(Debug)]
pub enum FrameError {
    Protocol(LaiError),
    Io(std::io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Protocol(e) => write!(f, "{e}"),
            FrameError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<LaiError> for FrameError {
    fn from(err: LaiError) -> Self {
        FrameError::Protocol(err)
    }
}

/// Fill `buf` completely. `Ok(n < buf.len())` means EOF after `n` bytes.
async fn read_full<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Read one frame. Returns `None` on clean EOF at a frame boundary.
///
/// Fails with `FRAME_TOO_LARGE` before reading an oversized body (the stream is then
/// desynchronized and the connection must be closed) and with `BAD_FRAME` for truncated or empty
/// frames.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    let got = read_full(reader, &mut header)
        .await
        .map_err(FrameError::Io)?;
    if got == 0 {
        return Ok(None);
    }
    if got < header.len() {
        return Err(LaiError::protocol("truncated frame header")
            .code(ErrorCode::BadFrame)
            .into());
    }
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 {
        return Err(LaiError::protocol("empty frame")
            .code(ErrorCode::BadFrame)
            .into());
    }
    if length > max_bytes {
        return Err(LaiError::frame_too_large("frame exceeds maximum size")
            .detail("length", length)
            .detail("max_frame_bytes", max_bytes)
            .into());
    }
    let mut body = vec![0u8; length];
    let got = read_full(reader, &mut body).await.map_err(FrameError::Io)?;
    if got < length {
        return Err(LaiError::protocol("truncated frame body")
            .code(ErrorCode::BadFrame)
            .into());
    }
    Ok(Some(body))
}

/// Prefix `payload` with its length; refuses empty and oversized payloads.
pub fn encode_frame(payload: &[u8], max_bytes: usize) -> Result<Vec<u8>, LaiError> {
    if payload.is_empty() {
        return Err(LaiError::protocol("refusing to send empty frame").code(ErrorCode::BadFrame));
    }
    if payload.len() > max_bytes {
        return Err(
            LaiError::frame_too_large("outgoing frame exceeds maximum size")
                .detail("length", payload.len())
                .detail("max_frame_bytes", max_bytes),
        );
    }
    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use lai_contracts::errors::ErrorKind;

    use super::*;

    async fn read(data: &[u8], max: usize) -> Result<Option<Vec<u8>>, FrameError> {
        let mut reader = data;
        read_frame(&mut reader, max).await
    }

    fn protocol(result: Result<Option<Vec<u8>>, FrameError>) -> LaiError {
        match result {
            Err(FrameError::Protocol(e)) => e,
            other => panic!("expected a protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn roundtrip() {
        let frame = encode_frame(br#"{"a":1}"#, 1024).unwrap();
        assert_eq!(&frame[..4], &7u32.to_be_bytes());
        assert_eq!(read(&frame, 1024).await.unwrap().unwrap(), br#"{"a":1}"#);
    }

    #[tokio::test]
    async fn clean_eof_returns_none() {
        assert!(read(b"", 1024).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_frame_rejected_before_body_read() {
        let err = protocol(read(&5000u32.to_be_bytes(), 4096).await);
        assert!(err.is(ErrorKind::FrameTooLarge));
        assert_eq!(err.code, ErrorCode::FrameTooLarge);
        assert_eq!(err.details["length"], 5000);
    }

    #[tokio::test]
    async fn bad_frames() {
        let mut truncated_body = 10u32.to_be_bytes().to_vec();
        truncated_body.extend_from_slice(b"abc");
        for data in [&0u32.to_be_bytes()[..], b"\x00\x00", &truncated_body[..]] {
            let err = protocol(read(data, 1024).await);
            assert!(err.is(ErrorKind::Protocol));
            assert_eq!(err.code, ErrorCode::BadFrame);
        }
    }

    #[test]
    fn encode_limits() {
        assert_eq!(
            encode_frame(&[b'x'; 11], 10).unwrap_err().code,
            ErrorCode::FrameTooLarge
        );
        assert_eq!(encode_frame(b"", 10).unwrap_err().code, ErrorCode::BadFrame);
    }
}
