//! Local TCP to vsock proxy for the inference gateway.

use std::net::SocketAddr;

use tokio::{io::copy_bidirectional, net::TcpListener};
use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

/// Accepts TCP connections on `listen` and relays each to the node's vsock port.
pub async fn run(listen: SocketAddr, vsock_port: u32) -> std::io::Result<()> {
    let listener = TcpListener::bind(listen).await?;
    tracing::info!(listen = %listen, vsock_port, "gateway proxy listening");
    loop {
        let (mut tcp, peer) = listener.accept().await?;
        tokio::spawn(async move {
            let address = VsockAddr::new(VMADDR_CID_HOST, vsock_port);
            let mut vsock = match VsockStream::connect(address).await {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(
                        peer = %peer,
                        error = %error,
                        "gateway proxy failed to connect to node vsock port"
                    );
                    return;
                }
            };
            if let Err(error) = copy_bidirectional(&mut tcp, &mut vsock).await {
                tracing::warn!(peer = %peer, error = %error, "gateway proxy relay failed");
            }
        });
    }
}
