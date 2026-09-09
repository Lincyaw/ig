//! Tunnel - TCP <-> QUIC forwarding.

use anyhow::{Context, Result};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;
use tokio::io::{join, AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tracing::{debug, error, info, warn};

const LOCALHOST: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

/// Bind the local listener for a forwarded port. Kept separate from the
/// accept loop so a failed bind (port already in use) surfaces to the
/// caller before any binding is recorded.
pub async fn bind_listener(port: u16) -> Result<TcpListener> {
    let addr = SocketAddr::from((LOCALHOST, port));
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {}", addr))
}

/// How long to wait before accepting again after a listener errors. Shared with
/// the control socket, which answers the same failure the same way.
pub const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// Accept loop: forward each connection on `listener` to the peer's port
pub async fn serve_listener<P>(listener: TcpListener, port: u16, peer: &P) -> Result<()>
where
    P: PeerConnection + Clone + Send + Sync + 'static,
{
    info!("listening on 127.0.0.1:{}", port);

    loop {
        let (stream, client_addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Retry rather than return. A transient accept failure -- the
            // process out of descriptors, a client gone between SYN and
            // accept -- would otherwise retire this port for the lifetime of
            // the daemon: the binding stays recorded, and a port that already
            // has one is never rebuilt on the next announcement.
            Err(e) => {
                warn!("accept on port {port} failed, retrying: {e}");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        debug!("accepted connection from {} on port {}", client_addr, port);

        // Opened inside the task, not here: a peer that is slow to answer
        // open_bi would otherwise hold up every other connection to this port.
        let peer = peer.clone();
        tokio::spawn(async move {
            match peer.open_tunnel(port).await {
                Ok((send, recv)) => {
                    let _open = peer.track();
                    forward_bidirectional(stream, join(recv, send)).await
                }
                Err(e) => error!("failed to open tunnel to peer for port {}: {}", port, e),
            }
        });
    }
}

/// Forward to any `host:port` this machine can reach.
///
/// The name is resolved here, on the serving machine, which is what makes an
/// internal-only name work at all -- and the connection originates here, so the
/// upstream sees this machine's address rather than the peer's.
pub async fn forward_to_tcp(
    upstream: &str,
    send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
) -> Result<()> {
    let stream = TcpStream::connect(upstream)
        .await
        .with_context(|| format!("failed to connect to {}", upstream))?;

    forward_bidirectional(stream, join(recv, send)).await;
    Ok(())
}

/// Forward to a Unix socket on this machine.
pub async fn forward_to_unix(
    path: &Path,
    send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
) -> Result<()> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("failed to connect to {}", path.display()))?;

    forward_bidirectional(stream, join(recv, send)).await;
    Ok(())
}

/// Copy between the two sides until both are done.
///
/// Each direction ends independently: end of data one way shuts down the write
/// half the other way, so the far side sees a clean EOF while the reverse
/// direction keeps flowing. Racing the two directions instead -- returning as
/// soon as either finishes -- truncates every protocol where the client says
/// "that is all I have" and then waits for the answer, because the client's EOF
/// arrives first and takes the unfinished response with it.
///
/// Generic on both sides, and deliberately not spelled in terms of iroh's
/// stream types: the QUIC halves arrive here joined into one object, which is
/// what lets the test below drive this over a plain in-memory pipe.
async fn forward_bidirectional<L, R>(local: L, remote: R)
where
    L: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + AsyncWrite + Unpin,
{
    let mut local = local;
    let mut remote = remote;
    // 64K each way rather than tokio's 8K default: with the stream window
    // sized for a long path, an 8K copy buffer is the next thing in the way.
    const BUF: usize = 64 * 1024;
    match tokio::io::copy_bidirectional_with_sizes(&mut local, &mut remote, BUF, BUF).await {
        Ok((up, down)) => debug!("tunnel closed after {up} up, {down} down"),
        // A reset is how a great many clients hang up; it is not the daemon's
        // problem, and logging it as an error would bury the ones that are.
        Err(e) => debug!("tunnel ended: {e}"),
    }
}

/// Trait for opening tunnels to a peer
pub trait PeerConnection: Send + Sync {
    /// Held for as long as a tunnel opened here is carrying bytes, so the
    /// peer can count what is live. `()` for a peer that does not care.
    type Guard: Send;

    fn open_tunnel(
        &self,
        port: u16,
    ) -> impl std::future::Future<
        Output = Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)>,
    > + Send;

    fn track(&self) -> Self::Guard;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The shape of every request/response protocol where the client signals
    /// end-of-request by closing its write half: `nc -N`, an HTTP/1.0 client,
    /// anything piping a file in. The response must survive that EOF.
    #[tokio::test]
    async fn a_client_that_half_closes_still_gets_the_whole_answer() {
        const ANSWER: usize = 4096;

        let (mut client, local) = tokio::io::duplex(64);
        let (remote, upstream) = tokio::io::duplex(64);

        let server = tokio::spawn(async move {
            let (mut read, mut write) = tokio::io::split(upstream);
            let mut request = Vec::new();
            read.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"REQUEST", "the request did not arrive whole");
            write.write_all(&vec![b'x'; ANSWER]).await.unwrap();
            write.shutdown().await.unwrap();
        });

        let tunnel = tokio::spawn(forward_bidirectional(local, remote));

        client.write_all(b"REQUEST").await.unwrap();
        client.shutdown().await.unwrap();

        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(
            answer.len(),
            ANSWER,
            "the answer was truncated by the client's half close"
        );

        server.await.unwrap();
        tunnel.await.unwrap();
    }

    /// The other direction: the far side hanging up has to reach the client as
    /// an EOF, or it waits for a close that never comes.
    #[tokio::test]
    async fn the_far_side_closing_ends_the_local_read() {
        let (mut client, local) = tokio::io::duplex(64);
        let (remote, upstream) = tokio::io::duplex(64);

        drop(upstream);
        tokio::spawn(forward_bidirectional(local, remote));

        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        assert!(buf.is_empty());
    }
}
