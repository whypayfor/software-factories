//! Framing for the guest link.
//!
//! The guest link is a plain byte stream (vsock or a unix socket), so it
//! needs its own framing. Every frame is:
//!
//! ```text
//! u32 big-endian length of everything after this field
//! u8  kind: 0 = JSON message, 1 = stream data
//! kind 0: UTF-8 JSON (a `GuestRequest` or `GuestResponse`)
//! kind 1: u32 big-endian stream id, then raw bytes
//! ```
//!
//! Stream data carries exec stdin/stdout, terminal bytes, file contents and
//! tunnelled TCP, without base64 overhead.

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// Largest accepted frame body. Larger frames are a protocol error.
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

const KIND_JSON: u8 = 0;
const KIND_DATA: u8 = 1;

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A JSON control message.
    Json(Bytes),
    /// Bytes belonging to an open stream.
    Data {
        /// Stream the bytes belong to.
        stream_id: u32,
        /// The bytes. Empty means the sender closed its side.
        data: Bytes,
    },
}

/// Why a frame could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The length prefix exceeds [`MAX_FRAME_LEN`].
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    /// The kind byte is not known.
    #[error("unknown frame kind {0}")]
    UnknownKind(u8),
    /// The frame body is shorter than its kind requires.
    #[error("truncated frame")]
    Truncated,
}

impl Frame {
    /// Appends the encoded frame to `dst`.
    pub fn encode(&self, dst: &mut BytesMut) {
        match self {
            Self::Json(body) => {
                put_len(dst, 1 + body.len());
                dst.put_u8(KIND_JSON);
                dst.put_slice(body);
            }
            Self::Data { stream_id, data } => {
                put_len(dst, 1 + 4 + data.len());
                dst.put_u8(KIND_DATA);
                dst.put_u32(*stream_id);
                dst.put_slice(data);
            }
        }
    }

    /// Removes one frame from the front of `src`, or returns `Ok(None)` when
    /// `src` does not yet hold a complete frame.
    ///
    /// # Errors
    ///
    /// Returns a [`FrameError`] when the bytes are not a valid frame; the
    /// connection should then be closed.
    pub fn decode(src: &mut BytesMut) -> Result<Option<Self>, FrameError> {
        let Some(len_bytes) = src.first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*len_bytes) as usize;
        if len > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge(len));
        }
        if src.len() < 4 + len {
            src.reserve(4 + len - src.len());
            return Ok(None);
        }
        src.advance(4);
        let mut body = src.split_to(len).freeze();
        if body.is_empty() {
            return Err(FrameError::Truncated);
        }
        match body.get_u8() {
            KIND_JSON => Ok(Some(Self::Json(body))),
            KIND_DATA => {
                if body.len() < 4 {
                    return Err(FrameError::Truncated);
                }
                let stream_id = body.get_u32();
                Ok(Some(Self::Data {
                    stream_id,
                    data: body,
                }))
            }
            other => Err(FrameError::UnknownKind(other)),
        }
    }
}

/// Writes a frame length, clamping to `u32::MAX`; callers chunk stream data well below `MAX_FRAME_LEN`.
fn put_len(dst: &mut BytesMut, len: usize) {
    dst.put_u32(u32::try_from(len).unwrap_or(u32::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_back_to_back() {
        let frames = [
            Frame::Json(Bytes::from_static(br#"{"op":"ping"}"#)),
            Frame::Data {
                stream_id: 7,
                data: Bytes::from_static(b"hello"),
            },
            Frame::Data {
                stream_id: 7,
                data: Bytes::new(),
            },
        ];
        let mut buf = BytesMut::new();
        for frame in &frames {
            frame.encode(&mut buf);
        }
        for frame in &frames {
            assert_eq!(Frame::decode(&mut buf), Ok(Some(frame.clone())));
        }
        assert_eq!(Frame::decode(&mut buf), Ok(None));
    }

    #[test]
    fn partial_frame_is_not_consumed() {
        let mut full = BytesMut::new();
        Frame::Data {
            stream_id: 1,
            data: Bytes::from_static(b"abcdef"),
        }
        .encode(&mut full);
        let mut partial = BytesMut::from(&full[..full.len() - 2]);
        let before = partial.len();
        assert_eq!(Frame::decode(&mut partial), Ok(None));
        assert_eq!(partial.len(), before);
    }

    #[test]
    fn oversized_and_unknown_frames_are_rejected() {
        let mut big = BytesMut::new();
        big.put_u32(u32::MAX);
        assert!(matches!(
            Frame::decode(&mut big),
            Err(FrameError::TooLarge(_))
        ));

        let mut unknown = BytesMut::new();
        unknown.put_u32(1);
        unknown.put_u8(9);
        assert_eq!(Frame::decode(&mut unknown), Err(FrameError::UnknownKind(9)));
    }
}
