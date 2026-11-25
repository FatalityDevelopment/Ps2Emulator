//! The PINE transport: a listener thread that reads whole packets and hands
//! them to the emulation thread, which owns the [`ps2_system::System`].
//!
//! Like PCSX2, clients connect over TCP to `127.0.0.1:<slot>` on Windows
//! and over a Unix socket elsewhere: `$XDG_RUNTIME_DIR/pcsx2.sock` (macOS:
//! `$TMPDIR`, fallback `/tmp`), with `.<slot>` appended for a slot other
//! than [`DEFAULT_SLOT`]. Clients are served one at a time, each packet
//! answered before the next is read.

use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender, SyncSender},
    thread,
    time::Duration,
};

use crate::protocol::MAX_REQUEST;

/// PCSX2's default PINE slot (TCP port, or socket name suffix).
pub const DEFAULT_SLOT: u16 = 28011;

/// Where the server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// TCP on the loopback interface.
    Tcp(u16),
    /// A Unix domain socket at this path.
    #[cfg(unix)]
    Unix(PathBuf),
}

impl Endpoint {
    /// The endpoint PCSX2 uses for `slot` on this platform.
    pub fn for_slot(slot: u16) -> Self {
        #[cfg(unix)]
        {
            let directory = if cfg!(target_os = "macos") { "TMPDIR" } else { "XDG_RUNTIME_DIR" };
            let base =
                std::env::var_os(directory).map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
            let mut name = String::from("pcsx2.sock");
            if slot != DEFAULT_SLOT {
                name += &format!(".{slot}");
            }
            Self::Unix(base.join(name))
        }
        #[cfg(not(unix))]
        {
            Self::Tcp(slot)
        }
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(port) => write!(f, "127.0.0.1:{port}"),
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "{}", path.display()),
        }
    }
}

/// A packet from a client and where to send its reply.
#[derive(Debug)]
pub struct Request {
    /// The packet without its size prefix.
    pub body: Vec<u8>,
    reply: SyncSender<Vec<u8>>,
}

impl Request {
    /// Sends the reply (a closed connection is not an error here).
    pub fn answer(self, reply: Vec<u8>) {
        let _ = self.reply.send(reply);
    }
}

/// A running PINE server.
#[derive(Debug)]
pub struct Server {
    requests: Receiver<Request>,
    endpoint: Endpoint,
}

impl Server {
    /// Starts listening on `endpoint`. Fails if another server already
    /// answers there; a stale Unix socket file is replaced.
    pub fn start(endpoint: Endpoint) -> io::Result<Self> {
        let (sender, requests) = mpsc::channel();
        match &endpoint {
            Endpoint::Tcp(port) => {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, *port))?;
                spawn(move || {
                    for stream in listener.incoming().flatten() {
                        serve(stream, &sender);
                    }
                })?;
            }
            #[cfg(unix)]
            Endpoint::Unix(path) => {
                use std::os::unix::net::{UnixListener, UnixStream};
                if UnixStream::connect(path).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("a PINE server already listens on {}", path.display()),
                    ));
                }
                let _ = std::fs::remove_file(path);
                let listener = UnixListener::bind(path)?;
                spawn(move || {
                    for stream in listener.incoming().flatten() {
                        serve(stream, &sender);
                    }
                })?;
            }
        }
        Ok(Self { requests, endpoint })
    }

    /// Where the server listens.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The next request, if one is waiting.
    pub fn try_next(&self) -> Option<Request> {
        self.requests.try_recv().ok()
    }

    /// The next request, waiting up to `timeout`.
    pub fn next_timeout(&self, timeout: Duration) -> Option<Request> {
        self.requests.recv_timeout(timeout).ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Endpoint::Unix(path) = &self.endpoint {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn spawn(body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new().name("pine".into()).spawn(body).map(drop)
}

/// Serves one client until it disconnects or sends a malformed packet.
fn serve(mut stream: impl Read + Write, requests: &Sender<Request>) {
    while let Ok(Some(body)) = read_packet(&mut stream) {
        let (reply, answer) = mpsc::sync_channel(1);
        if requests.send(Request { body, reply }).is_err() {
            return; // the emulator has stopped
        }
        let Ok(bytes) = answer.recv() else { return };
        if stream.write_all(&bytes).is_err() {
            return;
        }
    }
}

/// Reads one `[size: u32][body]` packet. `Ok(None)` at a clean end of the
/// connection; an error for a malformed size.
fn read_packet(stream: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut size = [0u8; 4];
    match stream.read_exact(&mut size) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let size = u32::from_le_bytes(size) as usize;
    if !(4..=MAX_REQUEST).contains(&size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad PINE packet size {size}"),
        ));
    }
    let mut body = vec![0; size - 4];
    stream.read_exact(&mut body)?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_read_whole_and_malformed_sizes_rejected() {
        let mut stream: &[u8] = &[9, 0, 0, 0, 2, 0x10, 0, 0, 0];
        assert_eq!(read_packet(&mut stream).unwrap(), Some(vec![2, 0x10, 0, 0, 0]));
        assert_eq!(read_packet(&mut stream).unwrap(), None, "clean end");
        let mut bad: &[u8] = &[2, 0, 0, 0];
        assert!(read_packet(&mut bad).is_err());
    }

    #[test]
    fn endpoints_follow_pcsx2() {
        #[cfg(unix)]
        {
            let Endpoint::Unix(default) = Endpoint::for_slot(DEFAULT_SLOT) else { panic!() };
            assert!(default.ends_with("pcsx2.sock"));
            let Endpoint::Unix(other) = Endpoint::for_slot(28012) else { panic!() };
            assert!(other.to_string_lossy().ends_with("pcsx2.sock.28012"));
        }
        #[cfg(not(unix))]
        assert_eq!(Endpoint::for_slot(28011), Endpoint::Tcp(28011));
    }
}
