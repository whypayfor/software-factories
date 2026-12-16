//! Local TCP to vsock proxies for the inference gateway and egress proxy.

use std::{future::Future, net::SocketAddr};

use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::TcpListener,
};
use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

/// Accepts TCP connections on `listen` and relays each to the node's vsock port.
pub async fn run(listen: SocketAddr, vsock_port: u32) -> std::io::Result<()> {
    let listener = TcpListener::bind(listen).await?;
    tracing::info!(listen = %listen, vsock_port, "proxy listening");
    serve(listener, move || {
        let address = VsockAddr::new(VMADDR_CID_HOST, vsock_port);
        VsockStream::connect(address)
    })
    .await
}

async fn serve<C, F, S>(listener: TcpListener, connect: C) -> std::io::Result<()>
where
    C: Fn() -> F + Clone + Send + Sync + 'static,
    F: Future<Output = std::io::Result<S>> + Send + 'static,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    loop {
        let (mut tcp, peer) = listener.accept().await?;
        let connect = connect.clone();
        tokio::spawn(async move {
            let mut remote = match connect().await {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(
                        peer = %peer,
                        error = %error,
                        "proxy failed to connect to node vsock port"
                    );
                    return;
                }
            };
            if let Err(error) = copy_bidirectional(&mut tcp, &mut remote).await {
                tracing::warn!(peer = %peer, error = %error, "proxy relay failed");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::serve;

    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn relay_forwards_bytes_to_the_remote_connection() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let remote = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind remote substitute");
            let remote_addr = remote.local_addr().expect("remote local addr");
            let remote_task = tokio::spawn(async move {
                let (mut socket, _) = remote.accept().await.expect("accept remote");
                let mut buf = [0u8; 1024];
                loop {
                    let n = socket.read(&mut buf).await.expect("read from proxy");
                    if n == 0 {
                        break;
                    }
                    socket.write_all(&buf[..n]).await.expect("write to proxy");
                }
            });

            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind proxy listener");
            let listen_addr = listener.local_addr().expect("proxy local addr");
            let proxy_task = tokio::spawn(serve(listener, move || TcpStream::connect(remote_addr)));

            let mut client = TcpStream::connect(listen_addr)
                .await
                .expect("connect to proxy");
            client
                .write_all(b"ping through proxy")
                .await
                .expect("write to proxy");
            let mut reply = [0u8; 18];
            client
                .read_exact(&mut reply)
                .await
                .expect("read from proxy");
            assert_eq!(&reply, b"ping through proxy");

            drop(client);
            remote_task.await.expect("remote task");
            proxy_task.abort();
        })
        .await
        .expect("test timed out");
    }
}
