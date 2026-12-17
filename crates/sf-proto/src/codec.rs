//! Async codec and typed link for the guest protocol.

use std::marker::PhantomData;

use bytes::{Bytes, BytesMut};
use futures::stream::{SplitSink, SplitStream};
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Decoder, Encoder, Framed};

use crate::frame::{Frame, FrameError};
use crate::guest::{GuestRequest, GuestResponse};

/// Largest payload sent in a single data frame.
pub const MAX_DATA_CHUNK: usize = 64 * 1024;

/// Why a guest link operation failed.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// Reading from or writing to the underlying stream failed.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// A frame could not be encoded or decoded.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// A JSON message could not be serialized or deserialized.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// A frame codec backed by [`Frame::encode`] and [`Frame::decode`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FrameCodec;

impl Decoder for FrameCodec {
    type Item = Frame;
    type Error = CodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        Frame::decode(src).map_err(CodecError::Frame)
    }
}

impl Encoder<Frame> for FrameCodec {
    type Error = CodecError;

    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        item.encode(dst);
        Ok(())
    }
}

/// One decoded item from a guest link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming<In> {
    /// A JSON control message.
    Message(In),
    /// Bytes belonging to an open stream.
    Data {
        /// Stream the bytes belong to.
        stream_id: u32,
        /// The bytes.
        data: Bytes,
    },
}

/// A typed guest link carrying `Out` messages and receiving `In` messages.
pub struct GuestLink<S, Out, In>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    framed: Framed<S, FrameCodec>,
    _marker: PhantomData<fn() -> (Out, In)>,
}

impl<S, Out, In> GuestLink<S, Out, In>
where
    S: AsyncRead + AsyncWrite + Unpin,
    Out: Serialize,
    In: DeserializeOwned,
{
    /// Wraps `stream` in a guest link.
    pub fn new(stream: S) -> Self {
        Self {
            framed: Framed::new(stream, FrameCodec),
            _marker: PhantomData,
        }
    }

    /// Sends a message as a JSON frame.
    pub async fn send(&mut self, message: &Out) -> Result<(), CodecError> {
        send_message(&mut self.framed, message).await
    }

    /// Sends stream data, splitting it into frames of at most [`MAX_DATA_CHUNK`].
    pub async fn send_data(&mut self, stream_id: u32, data: Bytes) -> Result<(), CodecError> {
        send_stream_data(&mut self.framed, stream_id, data).await
    }

    /// Receives the next message or data frame, or `None` at clean end of stream.
    pub async fn recv(&mut self) -> Result<Option<Incoming<In>>, CodecError> {
        recv_incoming(&mut self.framed).await
    }

    /// Splits the link into a sink and a stream so two tasks can use it.
    pub fn split(self) -> (GuestLinkSink<S, Out>, GuestLinkStream<S, In>) {
        let (sink, stream) = self.framed.split();
        (
            GuestLinkSink {
                sink,
                _marker: PhantomData,
            },
            GuestLinkStream {
                stream,
                _marker: PhantomData,
            },
        )
    }
}

/// The writing half of a split guest link.
pub struct GuestLinkSink<S, Out>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    sink: SplitSink<Framed<S, FrameCodec>, Frame>,
    _marker: PhantomData<fn() -> Out>,
}

impl<S, Out> GuestLinkSink<S, Out>
where
    S: AsyncRead + AsyncWrite + Unpin,
    Out: Serialize,
{
    /// Sends a message as a JSON frame.
    pub async fn send(&mut self, message: &Out) -> Result<(), CodecError> {
        send_message(&mut self.sink, message).await
    }

    /// Sends stream data, splitting it into frames of at most [`MAX_DATA_CHUNK`].
    pub async fn send_data(&mut self, stream_id: u32, data: Bytes) -> Result<(), CodecError> {
        send_stream_data(&mut self.sink, stream_id, data).await
    }
}

/// The reading half of a split guest link.
pub struct GuestLinkStream<S, In>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream: SplitStream<Framed<S, FrameCodec>>,
    _marker: PhantomData<fn() -> In>,
}

impl<S, In> GuestLinkStream<S, In>
where
    S: AsyncRead + AsyncWrite + Unpin,
    In: DeserializeOwned,
{
    /// Receives the next message or data frame, or `None` at clean end of stream.
    pub async fn recv(&mut self) -> Result<Option<Incoming<In>>, CodecError> {
        recv_incoming(&mut self.stream).await
    }
}

/// A guest link as seen by the node agent.
pub type NodeSide<S> = GuestLink<S, GuestRequest, GuestResponse>;

/// A guest link as seen by the guest agent.
pub type GuestSide<S> = GuestLink<S, GuestResponse, GuestRequest>;

async fn send_message<S, Out>(sink: &mut S, message: &Out) -> Result<(), CodecError>
where
    S: Sink<Frame, Error = CodecError> + Unpin,
    Out: Serialize,
{
    let body = serde_json::to_vec(message)?;
    sink.send(Frame::Json(Bytes::from(body))).await
}

async fn send_stream_data<S>(sink: &mut S, stream_id: u32, data: Bytes) -> Result<(), CodecError>
where
    S: Sink<Frame, Error = CodecError> + Unpin,
{
    if data.is_empty() {
        return sink
            .send(Frame::Data {
                stream_id,
                data: Bytes::new(),
            })
            .await;
    }
    let mut offset = 0;
    while offset < data.len() {
        let end = (offset + MAX_DATA_CHUNK).min(data.len());
        sink.send(Frame::Data {
            stream_id,
            data: data.slice(offset..end),
        })
        .await?;
        offset = end;
    }
    Ok(())
}

async fn recv_incoming<S, In>(stream: &mut S) -> Result<Option<Incoming<In>>, CodecError>
where
    S: Stream<Item = Result<Frame, CodecError>> + Unpin,
    In: DeserializeOwned,
{
    match stream.next().await {
        None => Ok(None),
        Some(Err(error)) => Err(error),
        Some(Ok(Frame::Json(body))) => {
            let message = serde_json::from_slice(&body)?;
            Ok(Some(Incoming::Message(message)))
        }
        Some(Ok(Frame::Data { stream_id, data })) => Ok(Some(Incoming::Data { stream_id, data })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn node_and_guest_exchange_request_and_response() {
        let (node_io, guest_io) = tokio::io::duplex(1024);
        let mut node = NodeSide::new(node_io);
        let mut guest = GuestSide::new(guest_io);

        let request = GuestRequest::Hello {
            protocol_version: 1,
        };
        node.send(&request).await.expect("send request");
        match guest.recv().await.expect("recv request") {
            Some(Incoming::Message(message)) => assert_eq!(message, request),
            other => panic!("expected message, got {other:?}"),
        }

        let response = GuestResponse::Hello {
            protocol_version: 1,
            agent_version: "0.1.0".into(),
            goal_files: true,
        };
        guest.send(&response).await.expect("send response");
        match node.recv().await.expect("recv response") {
            Some(Incoming::Message(message)) => assert_eq!(message, response),
            other => panic!("expected message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn large_data_is_split_into_chunks() {
        const LEN: usize = 200 * 1024;
        let (node_io, guest_io) = tokio::io::duplex(MAX_DATA_CHUNK * 4);
        let mut node = NodeSide::new(node_io);
        let mut guest = GuestSide::new(guest_io);

        let input = Bytes::from((0..LEN).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        node.send_data(11, input.clone()).await.expect("send data");

        let mut frames = 0;
        let mut received = Vec::new();
        while received.len() < LEN {
            match guest.recv().await.expect("recv data") {
                Some(Incoming::Data { stream_id, data }) => {
                    assert_eq!(stream_id, 11);
                    assert!(data.len() <= MAX_DATA_CHUNK);
                    frames += 1;
                    received.extend_from_slice(&data);
                }
                other => panic!("expected data, got {other:?}"),
            }
        }
        assert_eq!(frames, 4);
        assert_eq!(received.as_slice(), &input[..]);
    }

    #[tokio::test]
    async fn empty_data_is_sent_as_one_empty_frame() {
        let (node_io, guest_io) = tokio::io::duplex(1024);
        let mut node = NodeSide::new(node_io);
        let mut guest = GuestSide::new(guest_io);

        node.send_data(3, Bytes::new())
            .await
            .expect("send empty data");
        match guest.recv().await.expect("recv empty data") {
            Some(Incoming::Data { stream_id, data }) => {
                assert_eq!(stream_id, 3);
                assert!(data.is_empty());
            }
            other => panic!("expected data, got {other:?}"),
        }
        drop(node);
        assert!(guest.recv().await.expect("recv eof").is_none());
    }

    #[tokio::test]
    async fn dropping_peer_ends_stream_cleanly() {
        let (node_io, guest_io) = tokio::io::duplex(1024);
        let mut node = NodeSide::new(node_io);
        let guest = GuestSide::new(guest_io);

        drop(guest);
        assert!(node.recv().await.expect("recv eof").is_none());
    }

    #[tokio::test]
    async fn invalid_json_is_a_codec_error() {
        let (node_io, mut raw_io) = tokio::io::duplex(1024);
        let mut node = NodeSide::new(node_io);

        let mut buf = BytesMut::new();
        Frame::Json(Bytes::from_static(b"{not json")).encode(&mut buf);
        raw_io.write_all(&buf).await.expect("write raw frame");

        let error = node.recv().await.expect_err("invalid json must fail");
        assert!(
            matches!(error, CodecError::Json(_)),
            "expected json error, got {error:?}"
        );
    }

    #[tokio::test]
    async fn split_halves_work_from_two_tasks() {
        let (node_io, guest_io) = tokio::io::duplex(4096);
        let (mut node_sink, mut node_stream) = NodeSide::new(node_io).split();
        let (mut guest_sink, mut guest_stream) = GuestSide::new(guest_io).split();

        let request = GuestRequest::TcpConnect {
            stream_id: 6,
            port: 3000,
        };
        let writer = tokio::spawn(async move {
            node_sink.send(&request).await?;
            node_sink.send_data(6, Bytes::from_static(b"ping")).await?;
            Ok::<(), CodecError>(())
        });

        let guest_task = tokio::spawn(async move {
            match guest_stream.recv().await? {
                Some(Incoming::Message(GuestRequest::TcpConnect { stream_id, port })) => {
                    assert_eq!((stream_id, port), (6, 3000));
                }
                other => panic!("expected tcp connect, got {other:?}"),
            }
            match guest_stream.recv().await? {
                Some(Incoming::Data { stream_id, data }) => {
                    assert_eq!(stream_id, 6);
                    assert_eq!(data, Bytes::from_static(b"ping"));
                }
                other => panic!("expected data, got {other:?}"),
            }
            guest_sink
                .send(&GuestResponse::Hello {
                    protocol_version: 1,
                    agent_version: "test".into(),
                    goal_files: true,
                })
                .await?;
            Ok::<(), CodecError>(())
        });

        writer.await.expect("writer task").expect("writer result");
        guest_task.await.expect("guest task").expect("guest result");

        match node_stream.recv().await.expect("recv response") {
            Some(Incoming::Message(GuestResponse::Hello {
                protocol_version,
                agent_version,
                ..
            })) => {
                assert_eq!(protocol_version, 1);
                assert_eq!(agent_version, "test");
            }
            other => panic!("expected hello response, got {other:?}"),
        }
    }
}
