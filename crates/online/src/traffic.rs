//! What the servers receive and send, for whoever watches: a [`Tap`] set
//! with [`Online::start_tapped`](crate::Online::start_tapped) sees every
//! connection open and close and every payload, with the real client and
//! server addresses. The standalone server turns these into Ethernet
//! frames for its packet capture.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// TCP or UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    /// A connection.
    Tcp,
    /// Datagrams.
    Udp,
}

/// Which way a payload went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// From the console (the client) to the server.
    ToServer,
    /// From the server to the console.
    ToClient,
}

/// Who talks: the client's address and the server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Flow {
    /// TCP or UDP.
    pub transport: Transport,
    /// The console's address and port.
    pub client: SocketAddr,
    /// The server's address and port.
    pub server: SocketAddr,
}

/// What happened on a [`Flow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    /// A TCP connection was accepted.
    Opened,
    /// A payload went `Direction`.
    Data(Direction, &'a [u8]),
    /// A TCP connection ended.
    Closed,
}

/// Sees the servers' traffic. Called from the servers' tasks, so keep it
/// short.
pub trait Tap: Send + Sync {
    /// `event` happened on `flow`.
    fn record(&self, flow: &Flow, event: Event<'_>);
}

/// The tap, if one is set.
pub(crate) type MaybeTap = Option<Arc<dyn Tap>>;

/// Records a datagram on `server`'s UDP socket, if a tap is set.
pub(crate) fn datagram(
    tap: &MaybeTap,
    server: SocketAddr,
    client: SocketAddr,
    direction: Direction,
    data: &[u8],
) {
    if let Some(tap) = tap {
        tap.record(
            &Flow { transport: Transport::Udp, client, server },
            Event::Data(direction, data),
        );
    }
}

/// The address to report for a socket bound to `local`: an unspecified
/// address (bound to every interface) becomes `server_ip`.
pub(crate) fn server_address(local: SocketAddr, server_ip: Ipv4Addr) -> SocketAddr {
    if local.ip().is_unspecified() {
        SocketAddr::new(IpAddr::V4(server_ip), local.port())
    } else {
        local
    }
}

/// A stream that reports what passes through it to a tap: opened when
/// made, every read and write, closed when dropped.
pub(crate) struct Tapped<S> {
    inner: S,
    flow: Flow,
    tap: MaybeTap,
}

impl<S> Tapped<S> {
    /// Wraps `inner`, the connection from `client` to `server`.
    pub(crate) fn new(inner: S, client: SocketAddr, server: SocketAddr, tap: MaybeTap) -> Self {
        let flow = Flow { transport: Transport::Tcp, client, server };
        if let Some(tap) = &tap {
            tap.record(&flow, Event::Opened);
        }
        Self { inner, flow, tap }
    }

    fn record(&self, direction: Direction, data: &[u8]) {
        if let (Some(tap), false) = (&self.tap, data.is_empty()) {
            tap.record(&self.flow, Event::Data(direction, data));
        }
    }
}

impl Tapped<tokio::net::TcpStream> {
    /// Wraps an accepted connection; `server_ip` stands for an
    /// unspecified local address.
    pub(crate) fn accepted(
        stream: tokio::net::TcpStream,
        client: SocketAddr,
        server_ip: Ipv4Addr,
        tap: MaybeTap,
    ) -> Self {
        let local = stream.local_addr().unwrap_or(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)));
        Self::new(stream, client, server_address(local, server_ip), tap)
    }

    /// The underlying connection.
    pub(crate) fn get_ref(&self) -> &tokio::net::TcpStream {
        &self.inner
    }
}

impl<S> Drop for Tapped<S> {
    fn drop(&mut self) {
        if let Some(tap) = &self.tap {
            tap.record(&self.flow, Event::Closed);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tapped<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = polled {
            this.record(Direction::ToServer, &buf.filled()[before..]);
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tapped<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = polled {
            this.record(Direction::ToClient, &buf[..n]);
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl Tap for Recorder {
        fn record(&self, flow: &Flow, event: Event<'_>) {
            let text = match event {
                Event::Opened => "open".to_owned(),
                Event::Data(Direction::ToServer, data) => format!("in {data:?}"),
                Event::Data(Direction::ToClient, data) => format!("out {data:?}"),
                Event::Closed => "close".to_owned(),
            };
            self.0.lock().unwrap().push(format!("{} {text}", flow.client.port()));
        }
    }

    #[test]
    fn a_tapped_stream_reports_open_data_and_close() {
        let recorder = Arc::new(Recorder::default());
        let tap: MaybeTap = Some(recorder.clone());
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            let (near, mut far) = tokio::io::duplex(64);
            let client = SocketAddr::from(([10, 0, 0, 2], 5000));
            let server = SocketAddr::from(([10, 0, 0, 1], 10075));
            let mut stream = Tapped::new(near, client, server, tap);
            far.write_all(b"hi").await.unwrap();
            let mut buffer = [0u8; 8];
            let n = stream.read(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..n], b"hi");
            stream.write_all(b"yo").await.unwrap();
            drop(stream);
        });
        let events = recorder.0.lock().unwrap().clone();
        assert_eq!(
            events,
            ["5000 open", "5000 in [104, 105]", "5000 out [121, 111]", "5000 close"]
        );
    }

    #[test]
    fn unspecified_server_addresses_become_the_server_ip() {
        let ip = Ipv4Addr::new(192, 168, 1, 5);
        let any = SocketAddr::from(([0, 0, 0, 0], 53));
        assert_eq!(server_address(any, ip), SocketAddr::from((ip, 53)));
        let bound = SocketAddr::from(([127, 0, 0, 1], 53));
        assert_eq!(server_address(bound, ip), bound);
    }
}
