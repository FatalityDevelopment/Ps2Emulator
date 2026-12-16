//! The DNAS gateway (DnaSDK's protocol, rewritten): the console's
//! `gate1.*.dnas.playstation.org:443` HTTPS requests, each a DNAS binary
//! message in an HTTP body, answered with a live six-message exchange.
//! Only each title's original signed RSA ticket is reused, from captured
//! packets; challenges, session state and encryption are fresh.

mod packet;
mod proof;
mod session;
mod tickets;
mod tls;

use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{net::TcpListener, sync::Semaphore, time::timeout};

pub(crate) use tls::Identity;

use crate::{Shared, crypto::hex, log::now_ms, status::Probe};
use session::{Phase, Sessions};
use tickets::TicketStore;

const NAME: &str = "DNAS";
/// How long one connection may take.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
/// Connections handled at once.
const SLOTS: usize = 16;
const MAX_HEADERS: usize = 32 * 1024;
const MAX_BODY: usize = 1024 * 1024;

/// Why a DNAS request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Error {
    kind: &'static str,
    text: String,
}

impl Error {
    fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }

    pub(crate) fn format(text: impl Into<String>) -> Self {
        Self::new("format", text)
    }

    pub(crate) fn crypto(text: impl Into<String>) -> Self {
        Self::new("crypto", text)
    }

    pub(crate) fn state(text: impl Into<String>) -> Self {
        Self::new("session", text)
    }

    pub(crate) fn unsupported(text: impl Into<String>) -> Self {
        Self::new("unsupported", text)
    }

    pub(crate) fn missing(text: impl Into<String>) -> Self {
        Self::new("ticket", text)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.text)
    }
}

/// A completed DNAS login, for MAS to relate a later login to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Login {
    /// The console's address.
    pub(crate) ip: IpAddr,
    /// The game serial.
    pub(crate) serial: String,
    /// The disc's ReadKey ID bytes.
    pub(crate) disc: Vec<u8>,
    /// The session ID, hex.
    pub(crate) session: String,
    /// S3's 32-byte result.
    pub(crate) result: [u8; 32],
    /// When, in ms since the Unix epoch.
    pub(crate) time_ms: u64,
}

/// Completed DNAS logins, newest last.
#[derive(Debug, Default)]
pub(crate) struct Logins {
    logins: Mutex<Vec<Login>>,
}

impl Logins {
    const KEEP: usize = 256;

    fn record(&self, login: Login) {
        let mut logins = self.logins.lock().expect("login lock");
        if logins.len() == Self::KEEP {
            logins.remove(0);
        }
        logins.push(login);
    }

    /// How many logins completed.
    pub(crate) fn count(&self) -> usize {
        self.logins.lock().expect("login lock").len()
    }

    /// The newest login from `ip`.
    pub(crate) fn latest_from(&self, ip: IpAddr) -> Option<Login> {
        self.logins.lock().expect("login lock").iter().rev().find(|l| l.ip == ip).cloned()
    }
}

/// The certificate files for `region` under `folder`, unless set one by
/// one: `dnas.crt`/`dnas.key` if present, else `cert-<region>.pem` and its
/// key; `ca-cert.pem` as the issuer.
pub(crate) fn certificate_paths(
    folder: &Path,
    region: &str,
    cert: &str,
    key: &str,
    ca: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let or = |configured: &str, default: PathBuf| {
        if configured.trim().is_empty() { default } else { PathBuf::from(configured.trim()) }
    };
    let short = match region {
        "eu-gw" => "cert-eu",
        "gai-gw" => "cert-jp",
        _ => "cert-us",
    };
    let (default_cert, default_key) = if folder.join("dnas.crt").is_file() {
        (folder.join("dnas.crt"), folder.join("dnas.key"))
    } else {
        (folder.join(format!("{short}.pem")), folder.join(format!("{short}-key.pem")))
    };
    (or(cert, default_cert), or(key, default_key), or(ca, folder.join("ca-cert.pem")))
}

/// The gateway's state.
pub(crate) struct Gateway {
    sessions: Sessions,
    identity: Identity,
}

impl Gateway {
    /// Loads the certificate and sets up the ticket store.
    pub(crate) fn new(shared: &Shared) -> Result<Self, String> {
        let config = &shared.config;
        let folder = PathBuf::from(config.dnas_certificates.trim());
        let (cert, key, ca) = certificate_paths(
            &folder,
            &config.dnas_region,
            &config.dnas_cert_path,
            &config.dnas_key_path,
            &config.dnas_ca_path,
        );
        let ca = ca.is_file().then_some(ca);
        if ca.is_none() {
            shared.log.warn(NAME, "no CA certificate: the PS2 rejects a chain of the leaf alone");
        }
        let identity = Identity::load(&cert, &key, ca.as_deref())?;
        let packets = PathBuf::from(config.dnas_packets.trim());
        if !packets.is_dir() {
            shared.log.warn(
                NAME,
                format!(
                    "no captured DNAS packets at {:?}: titles without a cached ticket will fail",
                    config.dnas_packets
                ),
            );
        }
        let store = TicketStore::new(
            shared.data_dir.join("dnas").join("RSA"),
            packets,
            &config.dnas_region,
        );
        shared.log.info(
            NAME,
            format!("certificate {}, tickets from {}", cert.display(), store.packets().display()),
        );
        Ok(Self { sessions: Sessions::new(Box::new(store)), identity })
    }
}

/// Accepts DNAS connections until the runtime stops.
pub(crate) async fn serve(
    listener: TcpListener,
    gateway: Arc<Gateway>,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
) {
    let slots = Arc::new(Semaphore::new(SLOTS));
    loop {
        let Ok(permit) = Arc::clone(&slots).acquire_owned().await else { return };
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                shared.log.warn(NAME, format!("accept failed: {error}"));
                continue;
            }
        };
        let (gateway, shared, probe) =
            (Arc::clone(&gateway), Arc::clone(&shared), Arc::clone(&probe));
        tokio::spawn(async move {
            let _connection = probe.connected();
            let _permit = permit;
            let socket = shared.tapped(socket, peer);
            let work = connection(socket, peer, &gateway, &shared, &probe);
            if timeout(CONNECTION_TIMEOUT, work).await.is_err() {
                shared.log.warn(NAME, format!("{peer}: timed out"));
            }
        });
    }
}

async fn connection(
    socket: crate::traffic::Tapped<tokio::net::TcpStream>,
    peer: SocketAddr,
    gateway: &Gateway,
    shared: &Shared,
    probe: &Probe,
) {
    let _ = socket.get_ref().set_nodelay(true);
    let (mut tls, hello) = match tls::accept(socket, &gateway.identity).await {
        Ok(established) => established,
        Err(error) => {
            probe.error();
            shared.log.warn(NAME, format!("{peer}: TLS handshake failed: {error}"));
            return;
        }
    };
    shared.log.debug(NAME, || {
        format!(
            "{peer}: TLS 1.0 established ({} hello, suites {:04X?})",
            if hello.ssl2 { "SSLv2" } else { "TLS" },
            hello.suites
        )
    });
    let (start, body) = match read_request(&mut tls).await {
        Ok(request) => request,
        Err(error) => {
            probe.error();
            shared.log.warn(NAME, format!("{peer}: bad HTTP request: {error}"));
            return;
        }
    };
    probe.request();
    probe.received(body.len());
    shared.log.debug(NAME, || format!("{peer}: {start} | {} bytes: {}", body.len(), hex(&body)));
    let response = match gateway.sessions.handle(&body) {
        Ok(outcome) => {
            let operation = u32::from_be_bytes(body[..4].try_into().unwrap_or_default());
            shared.log.info(
                NAME,
                format!(
                    "{peer}: {operation:08X} {} session {} — {}",
                    outcome.serial, outcome.session, outcome.note
                ),
            );
            if outcome.phase == Phase::Complete {
                let result = outcome.result.unwrap_or_default();
                shared.log.info(
                    NAME,
                    format!(
                        "login complete: session {} from {}, {} disc {}, result {}",
                        outcome.session,
                        peer.ip(),
                        outcome.serial,
                        hex(&outcome.disc),
                        hex(&result)
                    ),
                );
                shared.dnas_logins.record(Login {
                    ip: peer.ip(),
                    serial: outcome.serial,
                    disc: outcome.disc,
                    session: outcome.session,
                    result,
                    time_ms: now_ms(),
                });
            }
            shared.log.debug(NAME, || format!("{peer}: reply {}", hex(&outcome.reply)));
            let mut response = format!(
                "HTTP/1.0 200 OK\r\nContent-Type: image/gif\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                outcome.reply.len()
            )
            .into_bytes();
            response.extend(outcome.reply);
            response
        }
        Err(error) => {
            probe.error();
            shared.log.warn(NAME, format!("{peer}: refused: {error}"));
            b"HTTP/1.0 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
    };
    probe.sent(response.len());
    if let Err(error) = tls.write_all(&response).await {
        shared.log.warn(NAME, format!("{peer}: send failed: {error}"));
    }
    tls.close().await;
}

/// Reads one HTTP request: its start line and body.
async fn read_request<S>(tls: &mut tls::TlsStream<S>) -> Result<(String, Vec<u8>), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if data.len() > MAX_HEADERS {
            return Err("headers too long".into());
        }
        let n = tls.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("closed in the headers".into());
        }
        data.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let start = lines.next().unwrap_or_default().to_owned();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .filter(|&length| length <= MAX_BODY)
        .ok_or("no valid Content-Length")?;
    let mut body = data.split_off(end + 4);
    while body.len() < length {
        let n = tls.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("closed in the body".into());
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Ok((start, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificates_follow_the_region() {
        let folder = Path::new("certs-that-do-not-exist");
        let (cert, key, ca) = certificate_paths(folder, "eu-gw", "", "", "");
        assert!(cert.ends_with("cert-eu.pem"));
        assert!(key.ends_with("cert-eu-key.pem"));
        assert!(ca.ends_with("ca-cert.pem"));
        let (cert, _, _) = certificate_paths(folder, "us-gw", "mine.pem", "", "");
        assert_eq!(cert, PathBuf::from("mine.pem"));
    }
}
