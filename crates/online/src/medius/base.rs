//! What every Medius TCP server shares: accepting SCERT connections, the
//! key exchange and connect handshake, decrypting what clients send,
//! keepalives, and a send queue per client that other connections can
//! write to (chat, game relay).
//!
//! The old (v108, SOCOM II era) handshake:
//!
//! ```text
//! CLIENT_CONNECT_TCP (plain, empty)  → (nothing)
//! CLIENT_CRYPTKEY_PUBLIC             → SERVER_CRYPTKEY_PEER (the RC4 session key)
//! CLIENT_CONNECT_TCP (encrypted)     → [CRYPTKEY_GAME] + CONNECT_ACCEPT_TCP + CONNECT_COMPLETE
//! ```
//!
//! Newer clients (v > 108) say hello first and may skip the key exchange
//! (SOCOM: Combined Assault, v111, connects in the clear):
//!
//! ```text
//! CLIENT_HELLO                 → SERVER_HELLO
//! [CLIENT_CRYPTKEY_PUBLIC      → SERVER_CRYPTKEY_PEER]
//! CLIENT_CONNECT_TCP           → SERVER_CONNECT_REQUIRE
//! CLIENT_CONNECT_READY_REQUIRE → [CRYPTKEY_GAME] + CONNECT_ACCEPT_TCP
//! CLIENT_CONNECT_READY_TCP     → CONNECT_COMPLETE + SERVER_ECHO
//! ```
//!
//! The first PS2 clients (protocol 1.6 and 1.7: SOCOM 1) connect as v108
//! does, but the connect ends at CONNECT_ACCEPT_TCP: they know the server
//! messages up to SERVER_CRYPTKEY_GAME (0x14) and drop the connection on
//! any later one ([`Peer::knows`]).
//!
//! Both bind a game-world (DME) connection to its slot by the access key
//! in CLIENT_CONNECT_TCP ([`Handler::on_bind`]) and tell the handler once
//! CONNECT_COMPLETE is out ([`Handler::on_connect_complete`]).

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use num_bigint::BigUint;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

use super::{
    io::{Reader, Writer, width},
    scert::{self, Packet, context, rc4, rsa},
    types::{cheat, rt},
};
use crate::{Shared, crypto::hex, status::Probe};

/// The server pings a silent client this often.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// How long a newer client may take to send CLIENT_CONNECT_READY_TCP after
/// CONNECT_ACCEPT before the server completes the connect itself.
const READY_TCP_WAIT: Duration = Duration::from_secs(3);
/// Where the server's clock starts, in milliseconds (one day). A newer game
/// (SOCOM CA) takes the time a timebase query answers as its game clock a
/// few seconds after joining a world, and stamps what it shares before then
/// with its own uptime. Its updates wait until the game clock passes those
/// stamps, so a clock behind the console's uptime holds them back (a
/// joiner's READY never reached the host). Retail servers had been up for
/// days; starting a day ahead keeps the clock past any console's uptime.
const SERVER_CLOCK_BASE: u32 = 86_400_000;
/// The lobby's anti-cheat query cadence.
const CHEAT_HEARTBEAT: Duration = Duration::from_secs(15);
/// The EE range the lobby's anti-cheat query hashes (resident game code).
const CHEAT_QUERY_ADDRESS: u32 = 0x0010_0000;
const CHEAT_QUERY_LENGTH: i32 = 0x1000;

/// What goes to a client's writer.
enum Out {
    Data(Vec<u8>),
    Close,
}

/// A connected client, as other connections see it.
pub(crate) struct Peer {
    /// Unique among this process's connections.
    pub(crate) id: u64,
    pub(crate) address: SocketAddr,
    server: &'static str,
    key: Mutex<Option<[u8; 64]>>,
    /// A newer (v > 108) client: it holds the session key from
    /// CRYPTKEY_PEER under the client context, so server traffic is
    /// encrypted under that (SOCOM: Combined Assault drops what comes under
    /// the server context before it has a game key).
    newer: std::sync::atomic::AtomicBool,
    /// A client of the first protocol ([`ClientState::early`]).
    early: std::sync::atomic::AtomicBool,
    out: mpsc::UnboundedSender<Out>,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer").field("id", &self.id).field("address", &self.address).finish()
    }
}

impl Peer {
    /// The client's IPv4 address (loopback inside the emulator).
    pub(crate) fn ip(&self) -> Ipv4Addr {
        match self.address.ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(v6) => v6.to_ipv4_mapped().unwrap_or(Ipv4Addr::UNSPECIFIED),
        }
    }

    fn set_key(&self, key: [u8; 64]) {
        *self.key.lock().expect("key lock") = Some(key);
    }

    pub(crate) fn key(&self) -> Option<[u8; 64]> {
        *self.key.lock().expect("key lock")
    }

    /// Whether the client knows messages of `kind`. An early one takes only
    /// 0x02..=0x14 (SOCOM 1's dispatcher, EE 0x00432848) and answers any
    /// other (CONNECT_COMPLETE, a cheat query, a memory poke) by hanging up.
    fn knows(&self, kind: u8) -> bool {
        !self.early.load(Ordering::Relaxed)
            || (rt::CLIENT_APP_BROADCAST..=rt::SERVER_CRYPTKEY_GAME).contains(&kind)
    }

    /// Sends `packet` as it is (plaintext, or already encrypted).
    pub(crate) fn send_raw(&self, packet: &Packet) {
        if !self.knows(packet.kind) {
            return;
        }
        self.log_out(packet, if packet.hash.is_some() { " (already encrypted)" } else { "" });
        self.queue(packet);
    }

    /// Logs `packet` going out: its kind, what it is and its payload.
    fn log_out(&self, packet: &Packet, note: &str) {
        self.shared.log.debug(self.server, || {
            let name = if packet.hash.is_none() { app_name(packet) } else { String::new() };
            format!(
                "-> {} {:02X}{}{} ({} bytes) {}",
                self.id,
                packet.kind,
                name,
                note,
                packet.payload.len(),
                hex(&packet.payload)
            )
        });
    }

    /// Queues `packet` for the connection.
    fn queue(&self, packet: &Packet) {
        let bytes = packet.serialize();
        self.probe.sent(bytes.len());
        let _ = self.out.send(Out::Data(bytes));
    }

    /// Sends `packet`, encrypted under `context` once there is a session key.
    pub(crate) fn send(&self, mut packet: Packet, context: u8) {
        if !self.knows(packet.kind) {
            return;
        }
        let context =
            if self.newer.load(Ordering::Relaxed) { context::CLIENT_SESSION } else { context };
        if let (Some(key), None) = (self.key(), packet.hash) {
            // Logged in the clear: the encrypted bytes tell nothing.
            self.log_out(&packet, " (encrypted)");
            let clear = scert::clear_prefix(
                packet.kind,
                &packet.payload,
                self.newer.load(Ordering::Relaxed),
            );
            let (cipher, hash) = rc4::encrypt(&key, context, &packet.payload[clear..]);
            packet.payload.truncate(clear);
            packet.payload.extend(cipher);
            packet.hash = Some(hash);
            self.queue(&packet);
        } else {
            self.send_raw(&packet);
        }
    }

    /// Sends a Medius message (SERVER_APP), encrypted as server traffic.
    pub(crate) fn send_app(&self, class: u8, kind: u8, body: &[u8]) {
        self.send(app(class, kind, body), context::SERVER_SESSION);
    }

    /// Sends a Medius message in the clear.
    pub(crate) fn send_app_plain(&self, class: u8, kind: u8, body: &[u8]) {
        self.send_raw(&app(class, kind, body));
    }

    /// Ends the connection after what is queued.
    pub(crate) fn close(&self) {
        let _ = self.out.send(Out::Close);
    }
}

fn app(class: u8, kind: u8, body: &[u8]) -> Packet {
    let mut payload = vec![class, kind];
    payload.extend_from_slice(body);
    Packet::new(rt::SERVER_APP, payload)
}

/// Where a player is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PlayerStatus {
    #[default]
    Disconnected,
    InAuthWorld,
    InChatWorld,
    InGameWorld,
}

/// One connection's state.
#[derive(Debug)]
pub(crate) struct ClientState {
    pub(crate) medius_version: u16,
    /// The client speaks the first protocol (1.6 or 1.7, as SOCOM 1's
    /// CLIENT_CONNECT_TCP says); `medius_version` stays 108.
    pub(crate) early: bool,
    pub(crate) app_id: i32,
    pub(crate) crypt_key_received: bool,
    /// The game key sent to a newer client that made no key exchange, for
    /// what it then encrypts.
    pub(crate) game_key: Option<[u8; 64]>,
    /// The client's RSA modulus (64 bytes, little-endian), once sent.
    pub(crate) client_key: Vec<u8>,
    pub(crate) established: bool,
    pub(crate) session_key: String,
    pub(crate) access_key: String,
    pub(crate) account_id: Option<i32>,
    pub(crate) account_name: String,
    pub(crate) status: PlayerStatus,
    pub(crate) world_id: Option<i32>,
    pub(crate) channel_id: Option<i32>,
    pub(crate) game_id: Option<i32>,
    pub(crate) client_echo_seen: bool,
    /// When CONNECT_ACCEPT went out on the newer connect, until
    /// CONNECT_COMPLETE does.
    pub(crate) accepted_at: Option<Instant>,
    /// The player count CONNECT_ACCEPT_TCP gave (CONNECT_COMPLETE repeats it).
    pub(crate) player_count: u16,
    pub(crate) last_message: Instant,
    pub(crate) last_cheat_query: Option<Instant>,
    pub(crate) cheat_sequence: i32,
    pub(crate) connected_at: Instant,
    pub(crate) scert_id: u32,
    /// Per-server extras (the MUIS anti-cheat round, the DME slot, ...).
    pub(crate) muis_round: u32,
    pub(crate) muis_message_id: Vec<u8>,
    pub(crate) muis_info_type: u32,
    pub(crate) muis_lobby_ext: bool,
    /// The request was GetUniverseInformation (answered with a status list).
    pub(crate) muis_status_list: bool,
    pub(crate) community_reached: bool,
    pub(crate) dme_world: Option<i32>,
    pub(crate) dme_index: Option<u16>,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            medius_version: 108,
            early: false,
            app_id: 0,
            crypt_key_received: false,
            game_key: None,
            client_key: Vec::new(),
            established: false,
            session_key: String::new(),
            access_key: String::new(),
            account_id: None,
            account_name: String::new(),
            status: PlayerStatus::Disconnected,
            world_id: None,
            channel_id: None,
            game_id: None,
            client_echo_seen: false,
            accepted_at: None,
            player_count: 1,
            last_message: Instant::now(),
            last_cheat_query: None,
            cheat_sequence: 0,
            connected_at: Instant::now(),
            scert_id: 0,
            muis_round: 0,
            muis_message_id: vec![0; width::MESSAGE_ID],
            muis_info_type: u32::MAX,
            muis_lobby_ext: true,
            muis_status_list: false,
            community_reached: false,
            dme_world: None,
            dme_index: None,
        }
    }
}

/// A connection, as its server's handlers see it.
pub(crate) struct Conn {
    pub(crate) peer: Arc<Peer>,
    pub(crate) state: ClientState,
}

/// How a server's handshake differs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    /// Send SERVER_CRYPTKEY_GAME in the old connect (MUIS does not).
    pub(crate) cryptkey_game: bool,
    /// Send a second SERVER_CRYPTKEY_PEER after it (the retail DME did).
    pub(crate) cryptkey_peer_after_game: bool,
    /// Push the session's first data right after CONNECT_COMPLETE (MUIS:
    /// the client never sends CONNECT_READY_TCP there).
    pub(crate) push_after_complete: bool,
    /// Stream the lobby's anti-cheat query once the client heartbeats (MLS).
    pub(crate) lobby_cheat_heartbeat: bool,
    /// Refuse an old connect the server cannot place (DME).
    pub(crate) reject_unbound: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cryptkey_game: true,
            cryptkey_peer_after_game: false,
            push_after_complete: false,
            lobby_cheat_heartbeat: false,
            reject_unbound: false,
        }
    }
}

/// A Medius server's messages.
pub(crate) trait Handler: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    fn options(&self) -> Options {
        Options::default()
    }

    /// Before CONNECT_ACCEPT_TCP, once CLIENT_CONNECT_TCP is parsed: the
    /// (player ID, player count) to accept with, or `None` for the
    /// defaults.
    fn on_bind(&self, _conn: &mut Conn) -> Option<(u16, u16)> {
        None
    }

    /// Right after CONNECT_COMPLETE.
    fn on_connect_complete(&self, _conn: &mut Conn) {}

    /// When the session is established.
    fn on_session(&self, _conn: &mut Conn) {}

    /// A Medius message (CLIENT_APP_TOSERVER).
    fn on_medius(&self, conn: &mut Conn, class: u8, kind: u8, body: &[u8]);

    /// A raw RT message (game relay and friends), or an app message too
    /// short to be Medius.
    fn on_rt(&self, _conn: &mut Conn, _kind: u8, _payload: &[u8]) {}

    /// The client's answer to SERVER_CHEAT_QUERY.
    fn on_cheat_response(&self, _conn: &mut Conn, _payload: &[u8]) {}

    /// Every keepalive tick.
    fn on_tick(&self, _conn: &mut Conn) {}

    /// The connection ended.
    fn on_disconnect(&self, _conn: &mut Conn) {}
}

static NEXT_PEER: AtomicU64 = AtomicU64::new(1);
static NEXT_SCERT: AtomicU32 = AtomicU32::new(1);

/// Accepts clients for `handler` until the runtime stops.
pub(crate) async fn serve<H: Handler>(
    listener: TcpListener,
    handler: Arc<H>,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
) {
    loop {
        let (socket, address) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                shared.log.warn(handler.name(), format!("accept failed: {error}"));
                continue;
            }
        };
        let max = shared.config.max_clients;
        if max > 0 && probe.snapshot().connections >= max {
            shared.log.warn(handler.name(), format!("{address}: refused, {max} clients connected"));
            continue;
        }
        let (handler, shared, probe) =
            (Arc::clone(&handler), Arc::clone(&shared), Arc::clone(&probe));
        tokio::spawn(async move { client(socket, address, handler, shared, probe).await });
    }
}

async fn client<H: Handler>(
    socket: TcpStream,
    address: SocketAddr,
    handler: Arc<H>,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
) {
    let name = handler.name();
    let _connection = probe.connected();
    let _ = socket.set_nodelay(true);
    let (mut reader, mut writer) = tokio::io::split(shared.tapped(socket, address));
    let (out, mut queue) = mpsc::unbounded_channel();
    let peer = Arc::new(Peer {
        id: NEXT_PEER.fetch_add(1, Ordering::Relaxed),
        address,
        server: name,
        key: Mutex::new(None),
        newer: std::sync::atomic::AtomicBool::new(false),
        early: std::sync::atomic::AtomicBool::new(false),
        out,
        shared: Arc::clone(&shared),
        probe: Arc::clone(&probe),
    });
    shared.log.info(name, format!("client {} connected from {address}", peer.id));
    let (finished, mut writer_done) = tokio::sync::oneshot::channel::<()>();
    let writing = tokio::spawn(async move {
        while let Some(Out::Data(bytes)) = queue.recv().await {
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
        let _ = finished.send(());
    });

    let mut conn = Conn { peer: Arc::clone(&peer), state: ClientState::default() };
    let handshake_limit = Duration::from_secs(shared.config.client_timeout_seconds);
    let mut tick = tokio::time::interval(KEEPALIVE);
    tick.tick().await;
    let mut ready_check = tokio::time::interval(READY_TCP_WAIT / 2);
    ready_check.tick().await;
    let mut pending = Vec::with_capacity(8192);
    let mut buffer = vec![0u8; 8192];
    loop {
        tokio::select! {
            read = reader.read(&mut buffer) => {
                let n = match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                probe.received(n);
                conn.state.last_message = Instant::now();
                pending.extend_from_slice(&buffer[..n]);
                while let Some((mut packet, used)) = Packet::read(&pending) {
                    pending.drain(..used);
                    let key = if conn.state.crypt_key_received { peer.key() } else { conn.state.game_key };
                    if let (Some(hash), Some(key)) = (packet.hash, key) {
                        let newer = conn.state.medius_version > 108;
                        let clear = scert::clear_prefix(packet.kind, &packet.payload, newer);
                        rc4::decrypt(&key, &hash, &mut packet.payload[clear..]);
                    }
                    shared.log.debug(name, || format!(
                        "<- {} {:02X}{} ({} bytes) {}",
                        peer.id, packet.kind, app_name(&packet), packet.payload.len(), hex(&packet.payload)
                    ));
                    probe.request();
                    if !dispatch(&*handler, &mut conn, &packet, &shared) {
                        peer.close();
                    }
                }
            }
            _ = tick.tick() => {
                if !conn.state.established
                    && !handshake_limit.is_zero()
                    && conn.state.connected_at.elapsed() > handshake_limit
                {
                    shared.log.warn(name, format!("client {}: no handshake in {handshake_limit:?}, closing", peer.id));
                    break;
                }
                keepalive(&*handler, &mut conn);
                handler.on_tick(&mut conn);
            }
            _ = ready_check.tick() => {
                if conn.state.accepted_at.is_some_and(|at| at.elapsed() >= READY_TCP_WAIT) {
                    shared.log.info(
                        name,
                        format!("client {}: no CONNECT_READY_TCP; completing the connect", peer.id),
                    );
                    complete_newer_connect(&*handler, &mut conn);
                }
            }
            _ = &mut writer_done => break,
        }
    }
    if !pending.is_empty() {
        shared.log.warn(
            name,
            format!("client {} left {} unparsed bytes: {}", peer.id, pending.len(), hex(&pending)),
        );
    }
    handler.on_disconnect(&mut conn);
    peer.close();
    let _ = writing.await;
    shared.log.info(name, format!("client {} disconnected", peer.id));
}

/// Pings a silent client; once it heartbeats on its own, only the lobby's
/// anti-cheat query keeps going (more pings trip its echo watchdog).
fn keepalive<H: Handler>(handler: &H, conn: &mut Conn) {
    let state = &mut conn.state;
    if !state.established {
        return;
    }
    if state.client_echo_seen {
        let due = state.last_cheat_query.is_none_or(|at| at.elapsed() >= CHEAT_HEARTBEAT);
        if handler.options().lobby_cheat_heartbeat && due {
            salted_cheat_query(conn);
        }
        return;
    }
    if state.last_message.elapsed() >= KEEPALIVE {
        conn.peer.send(Packet::new(rt::CLIENT_ECHO, vec![0xA5]), context::CLIENT_SESSION);
    }
}

/// The server's clock, as a timebase query answers it.
pub(crate) fn server_time(started: Instant) -> u32 {
    SERVER_CLOCK_BASE.wrapping_add(started.elapsed().as_millis() as u32)
}

/// One salted anti-cheat query (the lobby heartbeat).
pub(crate) fn salted_cheat_query(conn: &mut Conn) {
    conn.state.last_cheat_query = Some(Instant::now());
    let sequence = conn.state.cheat_sequence;
    conn.state.cheat_sequence += 1;
    let mut payload = Writer::new();
    payload
        .u8(cheat::SALTY_MD5_HASH)
        .i32(sequence)
        .u32(CHEAT_QUERY_ADDRESS)
        .i32(CHEAT_QUERY_LENGTH);
    payload.bytes(&crate::crypto::random::<16>());
    conn.peer.send(Packet::new(rt::SERVER_CHEAT_QUERY, payload.finish()), context::SERVER_SESSION);
}

/// Handles one message; `false` closes the connection.
fn dispatch<H: Handler>(handler: &H, conn: &mut Conn, packet: &Packet, shared: &Shared) -> bool {
    let name = handler.name();
    match packet.kind {
        rt::CLIENT_HELLO => {
            if packet.payload.len() >= 4 {
                conn.state.medius_version =
                    u16::from_le_bytes([packet.payload[2], packet.payload[3]]);
            }
            conn.peer.newer.store(conn.state.medius_version > 108, Ordering::Relaxed);
            shared.log.info(
                name,
                format!(
                    "client {}: CLIENT_HELLO version {}",
                    conn.peer.id, conn.state.medius_version
                ),
            );
            conn.peer.send_raw(&Packet::new(rt::SERVER_HELLO, vec![0x6E, 0x00, 0x01, 0x00]));
        }
        rt::CLIENT_CRYPTKEY_PUBLIC => cryptkey_public(conn, packet, shared, name),
        rt::CLIENT_CONNECT_TCP => return connect_tcp(handler, conn, packet, shared),
        rt::CLIENT_CRYPTKEY_PEER => {
            shared.log.debug(name, || {
                format!("client {}: CLIENT_CRYPTKEY_PEER (mutual auth)", conn.peer.id)
            });
        }
        rt::CLIENT_CONNECT_READY_REQUIRE => {
            conn.state.scert_id = NEXT_SCERT.fetch_add(1, Ordering::Relaxed);
            if let Some(key) = conn.peer.key() {
                if handler.options().cryptkey_game {
                    conn.peer.send(
                        Packet::new(rt::SERVER_CRYPTKEY_GAME, key.to_vec()),
                        context::SERVER_SESSION,
                    );
                }
            } else {
                // No key exchange (SOCOM: Combined Assault): the client still
                // waits for a game key before it is ready, as Horizon sends.
                let mut key = [0u8; 64];
                crate::crypto::fill_random(&mut key);
                conn.state.game_key = Some(key);
                conn.peer.send_raw(&Packet::new(rt::SERVER_CRYPTKEY_GAME, key.to_vec()));
            }
            let ids = handler.on_bind(conn);
            if ids.is_none() && handler.options().reject_unbound {
                refuse(conn, shared, name);
                return true;
            }
            let (player_id, player_count) = ids.unwrap_or((conn.state.scert_id as u16, 1));
            conn.state.player_count = player_count;
            let accept = connect_accept(&conn.state, player_id, player_count, conn.peer.ip());
            conn.peer.send(accept, context::SERVER_SESSION);
            // CONNECT_COMPLETE answers CLIENT_CONNECT_READY_TCP, or goes out
            // on its own after READY_TCP_WAIT.
            conn.state.accepted_at = Some(Instant::now());
            established(handler, conn, shared);
        }
        rt::CLIENT_CONNECT_READY_TCP => {
            if conn.state.medius_version > 108 {
                if conn.state.accepted_at.is_some() {
                    complete_newer_connect(handler, conn);
                }
            } else {
                conn.peer.send_raw(&connect_complete(1));
            }
            if !conn.state.established {
                established(handler, conn, shared);
            }
        }
        rt::CLIENT_ECHO => {
            // Mirror the heartbeat back as CLIENT_ECHO, as the retail servers did.
            conn.state.client_echo_seen = true;
            conn.peer.send(
                Packet::new(rt::CLIENT_ECHO, packet.payload.clone()),
                context::CLIENT_SESSION,
            );
        }
        rt::CLIENT_APP_TOSERVER => {
            if let [class, kind, body @ ..] = packet.payload.as_slice() {
                handler.on_medius(conn, *class, *kind, body);
            } else {
                handler.on_rt(conn, packet.kind, &packet.payload);
            }
        }
        rt::SERVER_CHEAT_QUERY => handler.on_cheat_response(conn, &packet.payload),
        // A newer client answers SERVER_ECHO with one.
        rt::SERVER_ECHO => {}
        // [client time:4] → [client time:4][server time:4], in milliseconds,
        // on one clock for every console.
        rt::CLIENT_TIMEBASE_QUERY if packet.payload.len() >= 4 => {
            let mut notify = packet.payload[..4].to_vec();
            notify.extend(server_time(shared.started).to_le_bytes());
            conn.peer.send(
                Packet::new(rt::SERVER_TIMEBASE_QUERY_NOTIFY, notify),
                context::SERVER_SESSION,
            );
        }
        rt::CLIENT_APP_BROADCAST
        | rt::CLIENT_APP_SINGLE
        | rt::CLIENT_APP_LIST
        | rt::CLIENT_SET_RECV_FLAG
        | rt::CLIENT_SET_AGG_TIME
        | rt::CLIENT_FLUSH_ALL
        | rt::CLIENT_FLUSH_SINGLE => handler.on_rt(conn, packet.kind, &packet.payload),
        rt::CLIENT_DISCONNECT | rt::CLIENT_DISCONNECT_WITH_REASON => return false,
        kind => {
            shared.log.info(
                name,
                format!(
                    "client {}: unhandled SCERT type {kind:02X}: {}",
                    conn.peer.id,
                    hex(&packet.payload)
                ),
            );
        }
    }
    true
}

/// CONNECT_COMPLETE and SERVER_ECHO, the end of the newer connect.
fn complete_newer_connect<H: Handler>(handler: &H, conn: &mut Conn) {
    conn.state.accepted_at = None;
    conn.peer.send_raw(&connect_complete(conn.state.player_count.max(1)));
    conn.peer.send(Packet::new(rt::SERVER_ECHO, Vec::new()), context::SERVER_SESSION);
    handler.on_connect_complete(conn);
}

/// Refuses a connection the handler could not bind (a DME connect whose
/// access key reserves no slot).
fn refuse(conn: &Conn, shared: &Shared, name: &'static str) {
    shared.log.warn(
        name,
        format!(
            "client {}: connect refused (world {:#X})",
            conn.peer.id,
            conn.state.world_id.unwrap_or(0)
        ),
    );
    conn.peer.send(Packet::new(rt::SERVER_FORCED_DISCONNECT, vec![1]), context::SERVER_SESSION);
}

fn established<H: Handler>(handler: &H, conn: &mut Conn, shared: &Shared) {
    conn.state.established = true;
    shared.log.info(handler.name(), format!("client {}: session established", conn.peer.id));
    handler.on_session(conn);
}

/// CLIENT_CRYPTKEY_PUBLIC: the client's RSA modulus, encrypted with the
/// servers' key. The answer is a fresh RC4 session key, sent in the clear
/// (the old protocol uses CRYPTKEY_PEER's bytes as they are).
fn cryptkey_public(conn: &mut Conn, packet: &Packet, shared: &Shared, name: &'static str) {
    conn.state.crypt_key_received = true;
    let (client_n, verified) = rsa::SERVER.decrypt(&packet.payload, packet.hash.as_ref());
    if !verified {
        shared.log.warn(
            name,
            format!(
                "client {}: CLIENT_CRYPTKEY_PUBLIC hash mismatch; using the raw decryption",
                conn.peer.id
            ),
        );
    }
    let n = BigUint::from_bytes_le(&client_n);
    conn.state.client_key = client_n;
    let key = rsa::random_below(&n);
    conn.peer.set_key(key);
    shared.log.debug(name, || format!("client {}: session key {}", conn.peer.id, hex(&key)));
    conn.peer.send_raw(&Packet::new(rt::SERVER_CRYPTKEY_PEER, key.to_vec()));
}

fn connect_tcp<H: Handler>(handler: &H, conn: &mut Conn, packet: &Packet, shared: &Shared) -> bool {
    let name = handler.name();
    let payload = &packet.payload;
    if !conn.state.crypt_key_received && !connects_in_the_clear(&conn.state, payload) {
        // SOCOM II's first, plain announcement; the encrypted one follows the key exchange.
        return true;
    }
    let old = conn.state.medius_version < 109;
    conn.state.early = old && is_early(payload);
    conn.peer.early.store(conn.state.early, Ordering::Relaxed);
    if payload.len() >= 4 {
        let mut r = Reader::new(payload);
        let target = r.u32();
        // SOCOM II packs the world into the high byte (`0x44D20801`: world 0x44).
        conn.state.world_id = Some(match (conn.state.early, old) {
            (true, _) => early_world(payload),
            (false, true) => (target >> 24) as i32,
            (false, false) => target as i32,
        });
        if old {
            r.skip(1);
        }
        if r.remaining() >= 4 {
            conn.state.app_id = r.i32();
        }
        // Tail: [RSA key:64][session key:17][access key:17] (v108 has a
        // byte more before the AppId).
        let keys_at = if old { 4 + 1 + 4 + 64 } else { 4 + 4 + 64 };
        if payload.len() >= keys_at + 2 * width::SESSION_KEY {
            let mut keys = Reader::new(&payload[keys_at..]);
            conn.state.session_key = keys.string(width::SESSION_KEY);
            conn.state.access_key = keys.string(width::ACCESS_KEY);
        }
    }
    shared.log.info(
        name,
        format!(
            "client {}: CLIENT_CONNECT_TCP AppId {} version {} world {:#X}",
            conn.peer.id,
            conn.state.app_id,
            conn.state.medius_version,
            conn.state.world_id.unwrap_or(0)
        ),
    );
    let allowed = &shared.config.allowed_app_ids;
    if !allowed.is_empty() && !allowed.contains(&conn.state.app_id) {
        shared.log.warn(
            name,
            format!("client {}: AppId {} is not allowed", conn.peer.id, conn.state.app_id),
        );
        conn.peer.send(Packet::new(rt::SERVER_FORCED_DISCONNECT, vec![1]), context::SERVER_SESSION);
        return false;
    }
    conn.state.scert_id = NEXT_SCERT.fetch_add(1, Ordering::Relaxed);
    if !old {
        // [password required: 0] (Horizon's ReqServerPassword).
        conn.peer.send(Packet::new(rt::SERVER_CONNECT_REQUIRE, vec![0]), context::SERVER_SESSION);
        return true;
    }
    let options = handler.options();
    let ids = handler.on_bind(conn);
    if ids.is_none() && options.reject_unbound {
        refuse(conn, shared, name);
        return true;
    }
    let (player_id, player_count) = ids.unwrap_or((conn.state.scert_id as u16, 1));
    let key = conn.peer.key().unwrap_or([0; 64]);
    if options.cryptkey_game {
        conn.peer
            .send(Packet::new(rt::SERVER_CRYPTKEY_GAME, key.to_vec()), context::CLIENT_SESSION);
    }
    if options.cryptkey_peer_after_game {
        conn.peer.send_raw(&Packet::new(rt::SERVER_CRYPTKEY_PEER, key.to_vec()));
    }
    let accept = connect_accept(&conn.state, player_id, player_count, conn.peer.ip());
    conn.peer.send(accept, context::SERVER_SESSION);
    conn.peer.send(connect_complete(player_count), context::SERVER_SESSION);
    conn.state.established = true;
    shared.log.info(name, format!("client {}: old-protocol handshake complete", conn.peer.id));
    handler.on_connect_complete(conn);
    if options.push_after_complete {
        handler.on_session(conn);
    }
    true
}

/// Whether an old client's CLIENT_CONNECT_TCP, `[1][protocol minor][revision]
/// [world][...]`, is from before v108: SOCOM 1 sends `01 06 1A`, SOCOM II
/// `01 08 ..`.
fn is_early(payload: &[u8]) -> bool {
    matches!(payload, [1, 0..=7, ..])
}

/// The world an early client's CLIENT_CONNECT_TCP names: `[01 06 1A][world:2]`.
fn early_world(payload: &[u8]) -> i32 {
    payload.get(3..5).map_or(0, |w| i32::from(u16::from_le_bytes([w[0], w[1]])))
}

/// Whether a CLIENT_CONNECT_TCP before any key exchange is the real
/// connect: a newer client (it said hello) that sent its target and AppId.
fn connects_in_the_clear(state: &ClientState, payload: &[u8]) -> bool {
    state.medius_version > 108 && payload.len() >= 8
}

/// SERVER_CONNECT_ACCEPT_TCP. v108: `[01 08 10][player:2][count:2][ip:4]
/// [scert id:4][port:4][pad:4]` (23 bytes, from a 2012 MUIS capture);
/// newer: `[player:2][scert id:4][count:2][ip: 16-byte string]` (24 bytes:
/// SOCOM: Combined Assault's parser at EE 0x00849940 refuses anything
/// shorter and never sends CLIENT_CONNECT_READY_TCP). An early client reads
/// v108's, with the address as a 16-byte string (SOCOM 1, EE 0x00432AC8; it
/// wants a protocol minor of at least 6).
fn connect_accept(state: &ClientState, player_id: u16, player_count: u16, ip: Ipv4Addr) -> Packet {
    let mut w = Writer::new();
    if state.early {
        w.bytes(&[0x01, 0x06, 0x1A]).u16(player_id).u16(player_count).string(&ip.to_string(), 16);
    } else if state.medius_version <= 108 {
        w.bytes(&[0x01, 0x08, 0x10]).u16(player_id).u16(player_count).bytes(&ip.octets());
        w.u32(state.scert_id).u32(0).u32(0);
    } else {
        w.u16(player_id).u32(state.scert_id).u16(player_count).string(&ip.to_string(), 16);
    }
    Packet::new(rt::SERVER_CONNECT_ACCEPT_TCP, w.finish())
}

/// SERVER_CONNECT_COMPLETE with the client count at connect (a DME
/// joiner learns from it that it is not alone).
fn connect_complete(count: u16) -> Packet {
    Packet::new(rt::SERVER_CONNECT_COMPLETE, count.to_le_bytes().to_vec())
}

/// Builds the SERVER_MEMORY_POKE payload `[address:4][size:4][data]`.
pub(crate) fn poke(address: u32, data: &[u8]) -> Packet {
    let mut w = Writer::new();
    w.u32(address).u32(data.len() as u32).bytes(data);
    Packet::new(rt::SERVER_MEMORY_POKE, w.finish())
}

/// A hex (`0x...`) or decimal EE address.
pub(crate) fn parse_address(text: &str) -> Option<u32> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None if !text.is_empty() => text.parse().ok(),
        None => None,
    }
}

/// The Medius message ID a request starts with (21 bytes).
pub(crate) fn message_id(body: &[u8]) -> Vec<u8> {
    let mut id = body[..body.len().min(width::MESSAGE_ID)].to_vec();
    id.resize(width::MESSAGE_ID, 0);
    id
}

/// ` lobby NAME (0xNN)` for an application message (to or from the server), else nothing.
fn app_name(packet: &Packet) -> String {
    match packet.kind {
        super::types::rt::CLIENT_APP_TOSERVER | super::types::rt::SERVER_APP => {
            super::types::app_message_name(&packet.payload)
                .map(|n| format!(" {n}"))
                .unwrap_or_default()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_console_gets_one_clock_a_day_ahead() {
        let started = Instant::now() - Duration::from_millis(1500);
        let (first, second) = (server_time(started), server_time(started));
        assert!(first >= SERVER_CLOCK_BASE + 1500);
        assert!(second - first < 100, "two consoles asking together get the same time");
    }

    #[test]
    fn connect_accept_is_23_bytes_for_v108() {
        let state = ClientState { scert_id: 5, ..ClientState::default() };
        let packet = connect_accept(&state, 7, 2, Ipv4Addr::new(10, 0, 0, 9));
        assert_eq!(packet.payload.len(), 23);
        assert_eq!(&packet.payload[..7], &[0x01, 0x08, 0x10, 7, 0, 2, 0]);
        assert_eq!(&packet.payload[7..11], &[10, 0, 0, 9]);
    }

    #[test]
    fn connect_accept_is_24_bytes_with_a_text_address_after_v108() {
        let state = ClientState { scert_id: 5, medius_version: 111, ..ClientState::default() };
        let packet = connect_accept(&state, 7, 1, Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(packet.payload.len(), 24);
        assert_eq!(&packet.payload[..8], &[7, 0, 5, 0, 0, 0, 1, 0]);
        assert_eq!(&packet.payload[8..20], b"192.168.1.20");
        assert!(packet.payload[20..].iter().all(|&b| b == 0));
    }

    #[test]
    fn an_early_client_is_told_from_v108_by_its_connect() {
        // The start of SOCOM 1's connect to world 1, and of SOCOM II's to 0x44.
        assert!(is_early(&[0x01, 0x06, 0x1A, 0x01, 0x00, 0x22, 0x28, 0x00, 0x00]));
        assert!(!is_early(&[0x01, 0x08, 0xD2, 0x44, 0x00, 0xE8, 0x28, 0x00, 0x00]));
        assert!(!is_early(&[]));
        // Its worlds are two bytes: the lobby, and US EAST's copy for SOCOM 1.
        assert_eq!(early_world(&[0x01, 0x06, 0x1A, 0x01, 0x00, 0x22, 0x28, 0x00, 0x00]), 1);
        assert_eq!(early_world(&[0x01, 0x06, 0x1A, 0x44, 0x20, 0x22, 0x28, 0x00, 0x00]), 0x2044);
    }

    #[test]
    fn connect_accept_has_a_text_address_for_an_early_client() {
        let state = ClientState { early: true, ..ClientState::default() };
        let packet = connect_accept(&state, 7, 2, Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(packet.payload.len(), 23);
        assert_eq!(&packet.payload[..7], &[0x01, 0x06, 0x1A, 7, 0, 2, 0]);
        assert_eq!(&packet.payload[7..20], b"192.168.1.20\0");
    }

    #[test]
    fn addresses_parse() {
        assert_eq!(parse_address("0x000A0000"), Some(0xA0000));
        assert_eq!(parse_address("655360"), Some(655360));
        assert_eq!(parse_address(""), None);
    }

    #[test]
    fn application_messages_are_named_in_logs() {
        let message = app(
            super::super::types::class::MESSAGE_CLASS_LOBBY,
            super::super::types::lobby::GET_MY_CLANS,
            &[],
        );
        assert_eq!(app_name(&message), " lobby GET_MY_CLANS (0x7C)");
        let ext = app(
            super::super::types::class::MESSAGE_CLASS_LOBBY_EXT,
            super::super::types::lobby_ext::CHANNEL_LIST_EXTRA_INFO,
            &[],
        );
        assert_eq!(app_name(&ext), " lobby-ext CHANNEL_LIST_EXTRA_INFO (0x1F)");
    }
}
