//! TCP relays to ports inside the guest.

use bytes::Bytes;
use sf_proto::codec::MAX_DATA_CHUNK;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::server::{Outbox, StreamInput};

/// Connects to a local TCP port and relays bytes on a stream.
pub(crate) fn spawn_tcp_connect(
    stream_id: u32,
    port: u16,
    input_rx: mpsc::Receiver<StreamInput>,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(message) = run_tcp_connect(stream_id, port, input_rx, &outbox).await {
            let _ = outbox.send_error(stream_id, message).await;
        }
        let _ = done_tx.try_send(stream_id);
    })
}

async fn run_tcp_connect(
    stream_id: u32,
    port: u16,
    mut input_rx: mpsc::Receiver<StreamInput>,
    outbox: &Outbox,
) -> Result<(), String> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|error| format!("failed to connect to 127.0.0.1:{port}: {error}"))?;
    let (mut read_half, mut write_half) = stream.into_split();
    let mut buf = vec![0u8; MAX_DATA_CHUNK];
    let mut input_closed = false;
    let mut output_closed = false;

    loop {
        if input_closed && output_closed {
            return Ok(());
        }
        tokio::select! {
            maybe_input = input_rx.recv(), if !input_closed => {
                match maybe_input {
                    None => return Ok(()),
                    Some(StreamInput::Data(data)) => {
                        if data.is_empty() {
                            input_closed = true;
                            let _ = write_half.shutdown().await;
                        } else {
                            write_half
                                .write_all(&data)
                                .await
                                .map_err(|error| format!("tcp write failed: {error}"))?;
                        }
                    }
                    Some(StreamInput::Resize(_)) => {}
                }
            }
            result = read_half.read(&mut buf), if !output_closed => {
                match result {
                    Ok(0) => {
                        output_closed = true;
                        outbox
                            .send_empty(stream_id)
                            .await
                            .map_err(|()| "connection closed".to_string())?;
                    }
                    Ok(n) => {
                        outbox
                            .send_data(stream_id, Bytes::copy_from_slice(&buf[..n]))
                            .await
                            .map_err(|()| "connection closed".to_string())?;
                    }
                    Err(error) => return Err(format!("tcp read failed: {error}")),
                }
            }
        }
    }
}
