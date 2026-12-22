//! The debug API: plain HTTP on `127.0.0.1:<debugApiPort>` for testing
//! lobby and game mods without more consoles, as Code Designer's
//! `DebugApiServer.cs` served it (the bot and lobby scripts in Code
//! Designer's `Mods` folder call it). Off unless a port is set (and
//! `debugApiEnabled`, on by default, is not turned off); it only ever
//! listens on loopback.
//!
//! Every reply is plain text; a bad request gets 400 and why.
//!
//! ```text
//! GET /clients                                  lobby (MLS) connections: id, account, address
//! GET /peek?client=C&addr=0x..&len=N            read a console's EE memory (RAW_MEMORY cheat query)
//! GET /poke?client=C&addr=0x..&hex=..           write it (SERVER_MEMORY_POKE)
//! GET /rooms                                    briefing rooms: players (status, game), games, community
//! GET /lobby/join?name=N[&room=0x44|US EAST]    put a virtual player in a briefing room
//! GET /lobby/leave?name=N                       take it out
//! GET /mls/app?class=4&id=0x22&hex=..[&client=C]   any app message to a lobby connection
//! GET /friends/push?account=A[&event=4][&client=C]  a SOCOM CA friends-list push
//! GET /clan/respond?name=N[&accept=1]          a virtual player answers its clan invitation
//! GET /chat?text=T[&client=C][&name=BOT][&account=0]
//!                                               lobby chat from anyone, to C's world
//! GET /worlds                                   DME worlds, their players and fake clients
//! GET /fake/join?world=W[&index=K][&ip=A.B.C.D][&layout=v108|4|8]
//!                                               hold slot K (the first free one) for a fake
//!                                               client and send SERVER_CONNECT_NOTIFY for it
//! GET /fake/leave?world=W&index=K[&layout=..]   SERVER_DISCONNECT_NOTIFY, and free the slot
//! GET /fake/inbox?world=W[&clear=1]             what players sent fake clients (to -1: broadcast)
//! GET /raw?world=W&type=0x08&hex=0100...        an RT message to every joined player
//! GET /app?world=W&from=K&hex=...               app data relayed as if player K sent it
//! ```
//!
//! `client` is a connection ID or an account name; without it, the only
//! logged-in player. `world` is a DME world ID (see `/worlds`); without
//! it, the only world with joined players.
//!
//! Notify layouts: `v108` (the default, what SOCOM II accepts) is
//! `[index:2][ip:16][key:64]` to connect and `[index:2][ip:16]` to leave;
//! `4` is `[index:2][scert id:2]` and `8` that and `[ip:4]` (SOCOM II drops
//! out of the game on both; kept for comparison).

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::{
    Shared,
    crypto::hex,
    medius::{
        dme,
        mls::Mls,
        scert::rsa,
        types::rt,
        world::{Data, World},
    },
    status::Probe,
};

/// The server's name in the log and on the status screen.
pub(crate) const NAME: &str = "Debug API";
/// The most of a request read (only its first line matters).
const REQUEST_LIMIT: usize = 4096;
/// A client that sends no request by then is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of a reply the log shows.
const LOGGED_REPLY: usize = 200;

/// What a request is answered with: 200 and text, or 400 and why.
type Reply = Result<String, String>;

/// Answers requests until the runtime stops.
pub(crate) async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    mls: Arc<Mls>,
    probe: Arc<Probe>,
) {
    loop {
        let (socket, address) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                shared.log.warn(NAME, format!("accept failed: {error}"));
                continue;
            }
        };
        let (shared, mls, probe) = (Arc::clone(&shared), Arc::clone(&mls), Arc::clone(&probe));
        tokio::spawn(async move { client(socket, address, shared, mls, probe).await });
    }
}

async fn client(
    mut socket: TcpStream,
    address: SocketAddr,
    shared: Arc<Shared>,
    mls: Arc<Mls>,
    probe: Arc<Probe>,
) {
    let _connection = probe.connected();
    let Ok(Some(request)) = tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut socket)).await
    else {
        return;
    };
    probe.received(request.len());
    probe.request();
    let line = request.lines().next().unwrap_or_default().to_owned();
    let reply = match line.split(' ').nth(1) {
        Some(target) => answer(target, &shared, &mls).await,
        None => Err("bad request".into()),
    };
    let (code, body) = match reply {
        Ok(body) => ("200 OK", body),
        Err(body) => {
            probe.error();
            ("400 Bad Request", body)
        }
    };
    let logged: String = body.replace('\n', " ").chars().take(LOGGED_REPLY).collect();
    shared.log.info(NAME, format!("{address}: {line} -> {code} {logged}"));
    let response = format!(
        "HTTP/1.1 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    probe.sent(response.len());
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// The request's head (up to its blank line, or the first 4 KB); `None`
/// when the client sent nothing.
async fn read_request(socket: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while request.len() < REQUEST_LIMIT && !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    (!request.is_empty()).then(|| String::from_utf8_lossy(&request).into_owned())
}

/// Answers the request for `target` (a path and query).
pub(crate) async fn answer(target: &str, shared: &Shared, mls: &Mls) -> Reply {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let q = Query::parse(query);
    match path {
        "/clients" => Ok(mls.debug_client_list()),
        "/peek" => {
            let client = mls.debug_resolve_client(q.get("client"))?;
            let address = q.number("addr")? as u32;
            let length = q.number_or("len", 4)?;
            if !(1..=0x10000).contains(&length) {
                return Err("len must be 1..65536".into());
            }
            Ok(hex(&mls.debug_peek(client, address, length as usize).await?))
        }
        "/poke" => {
            let client = mls.debug_resolve_client(q.get("client"))?;
            let address = q.number("addr")? as u32;
            let data = unhex(q.required("hex")?)?;
            if data.is_empty() {
                return Err("hex is empty".into());
            }
            mls.debug_poke(client, address, &data)?;
            Ok(format!("poked {} byte(s) at 0x{address:08X}", data.len()))
        }
        "/mls/app" => {
            let client = mls.debug_resolve_client(q.get("client"))?;
            let class = q.number("class")? as u8;
            let kind = q.number("id")? as u8;
            let body = unhex(q.get("hex").unwrap_or(""))?;
            mls.debug_app(client, class, kind, &body)?;
            Ok(format!("app message {class}/{kind:#04X} ({} bytes) sent", body.len()))
        }
        "/friends/push" => {
            let client = mls.debug_resolve_client(q.get("client"))?;
            let event = q.number_or("event", 4)? as u8;
            mls.debug_friend_push(client, event, q.number("account")? as i32)
        }
        "/clan/respond" => {
            mls.debug_clan_respond(q.required("name")?, q.number_or("accept", 1)? != 0)
        }
        "/points" => {
            let name = q.required("name")?;
            let points = q.number("value")? as i32;
            crate::svo::set_game_points(shared, name, points)
        }
        "/rooms" => Ok(mls.debug_rooms_report()),
        "/lobby/join" => mls.debug_virtual_join(q.required("name")?, q.get("room")),
        "/lobby/leave" => mls.debug_virtual_leave(q.required("name")?),
        "/chat" => {
            let client = mls.debug_resolve_client(q.get("client"))?;
            let from = q.get("name").unwrap_or("BOT");
            let account = q.number_or("account", 0)? as i32;
            let sent = mls.debug_chat(client, from, q.required("text")?, account)?;
            Ok(format!("lobby chat from '{from}' sent to {sent} player(s)"))
        }
        _ => worlds(path, &q, shared),
    }
}

/// The DME endpoints.
fn worlds(path: &str, q: &Query, shared: &Shared) -> Reply {
    let mut data = shared.worlds.lock();
    match path {
        "/worlds" => {
            let mut ids: Vec<i32> = data.worlds.keys().copied().collect();
            ids.sort_unstable();
            if ids.is_empty() {
                return Ok("(no worlds)".into());
            }
            Ok(ids.iter().map(|id| describe(*id, &data.worlds[id])).collect::<Vec<_>>().join("\n"))
        }
        "/fake/join" => {
            let id = resolve_world(q, &data)?;
            let layout = Layout::parse(q)?;
            let want = q.get("index").map(|_| q.index("index")).transpose()?;
            let world = data.worlds.get_mut(&id).expect("resolved");
            let Some(index) = world.reserve_fake(want) else {
                let slot = want.map_or_else(|| "(any)".to_owned(), |i| i.to_string());
                return Err(format!("slot {slot} not free"));
            };
            let sent =
                world.send_to_joined(rt::SERVER_CONNECT_NOTIFY, &layout.payload(index, q, true)?);
            Ok(format!("fake client {index} joined {}, notified {sent}", label(id, world)))
        }
        "/fake/leave" => {
            let id = resolve_world(q, &data)?;
            let layout = Layout::parse(q)?;
            let index = q.index("index")?;
            let world = data.worlds.get_mut(&id).expect("resolved");
            if !world.release_fake(index) {
                return Err(format!("{index} is not a fake client"));
            }
            let sent = world
                .send_to_joined(rt::SERVER_DISCONNECT_NOTIFY, &layout.payload(index, q, false)?);
            Ok(format!("fake client {index} left {}, notified {sent}", label(id, world)))
        }
        "/fake/inbox" => {
            let id = resolve_world(q, &data)?;
            let world = data.worlds.get_mut(&id).expect("resolved");
            let lines: Vec<String> = world
                .fake_inbox
                .iter()
                .map(|m| {
                    let to = m.to.map_or(-1, i32::from);
                    let length = m.payload.len();
                    format!("{} {}->{to} [{length}] {}", clock(m.at), m.from, hex(&m.payload))
                })
                .collect();
            if q.get("clear").is_some() {
                world.fake_inbox.clear();
            }
            Ok(if lines.is_empty() { "(empty)".into() } else { lines.join("\n") })
        }
        "/raw" => {
            let id = resolve_world(q, &data)?;
            let kind = u8::try_from(q.number("type")?).map_err(|_| "type must be 0..255")?;
            let payload = unhex(q.get("hex").unwrap_or_default())?;
            let world = &data.worlds[&id];
            let sent = world.send_to_joined(kind, &payload);
            Ok(format!("RT {kind:#04X} sent to {sent} client(s) in {}", label(id, world)))
        }
        "/app" => {
            let id = resolve_world(q, &data)?;
            let from = q.index("from")?;
            let payload = unhex(q.required("hex")?)?;
            let world = &data.worlds[&id];
            let sent = world.forward_from(from, &payload);
            Ok(format!(
                "app payload from {from} relayed to {sent} client(s) in {}",
                label(id, world)
            ))
        }
        _ => Err("unknown path; try /clients, /rooms, /lobby/join, /lobby/leave, /chat, /peek, \
                  /poke, /worlds, /fake/join, /fake/leave, /fake/inbox, /raw, /app"
            .into()),
    }
}

/// The world `world=` names, or the only one with joined players.
fn resolve_world(q: &Query, data: &Data) -> Result<i32, String> {
    if let Some(text) = q.get("world") {
        let id = q.number("world")?;
        return i32::try_from(id)
            .ok()
            .filter(|id| data.worlds.contains_key(id))
            .ok_or_else(|| format!("no DME world {text}"));
    }
    let active: Vec<i32> = data
        .worlds
        .iter()
        .filter(|(_, w)| w.slots.values().any(|s| s.joined))
        .map(|(&id, _)| id)
        .collect();
    match active.as_slice() {
        [id] => Ok(*id),
        _ => Err(format!("{} worlds have joined clients; pass world=<id>", active.len())),
    }
}

/// `DmeWorld(id=1, game=0x4402, clients=2/24)`, as Code Designer wrote it.
fn label(id: i32, world: &World) -> String {
    let spectators = world.spectators();
    format!(
        "DmeWorld(id={id}, game=0x{:X}, clients={}/{}{})",
        world.medius_world_id,
        world.connected(),
        world.max_players,
        if spectators > 0 { format!(", spectators={spectators}") } else { String::new() }
    )
}

/// A world, its players (`index:acctN`, `(reserved)` until they join) and
/// its fake clients.
fn describe(id: i32, world: &World) -> String {
    let mut slots: Vec<_> = world.slots.values().collect();
    slots.sort_by_key(|s| s.index);
    let real: Vec<String> = slots
        .iter()
        .map(|s| {
            format!("{}:acct{}{}", s.index, s.account_id, if s.joined { "" } else { "(reserved)" })
        })
        .collect();
    let fakes: Vec<String> = world.fakes.iter().map(|i| format!("{i}:fake")).collect();
    format!("{} real=[{}] fake=[{}]", label(id, world), real.join(", "), fakes.join(", "))
}

/// A fake client's notify layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    V108,
    Four,
    Eight,
}

impl Layout {
    fn parse(q: &Query) -> Result<Self, String> {
        match q.get("layout").unwrap_or("v108") {
            "v108" => Ok(Self::V108),
            "4" => Ok(Self::Four),
            "8" => Ok(Self::Eight),
            _ => Err("layout must be v108, 4 or 8".into()),
        }
    }

    /// The CONNECT_NOTIFY (`connect`) or DISCONNECT_NOTIFY payload for
    /// fake client `index`.
    fn payload(self, index: u16, q: &Query, connect: bool) -> Result<Vec<u8>, String> {
        let ip = q.get("ip").unwrap_or("127.0.0.1");
        if self == Self::V108 {
            return Ok(if connect {
                dme::connect_notify(index, ip, &rsa::SERVER.public())
            } else {
                dme::disconnect_notify(index, ip)
            });
        }
        let scert = match q.get("scert") {
            Some(_) => q.number("scert")? as u16,
            None => 0x100 + index,
        };
        let mut payload = index.to_le_bytes().to_vec();
        payload.extend(scert.to_le_bytes());
        if self == Self::Eight {
            let ip: Ipv4Addr = ip.parse().map_err(|_| format!("not an IPv4 address: {ip}"))?;
            payload.extend(ip.octets());
        }
        Ok(payload)
    }
}

/// `HH:MM:SS.mmm` (UTC), when a fake client's message came.
fn clock(at: SystemTime) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis()) % 86_400_000;
    let (h, m, s) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
    format!("{h:02}:{m:02}:{s:02}.{:03}", ms % 1000)
}

/// Bytes from hex text (either case, no separators).
fn unhex(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not hex: {text}"));
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

/// A request's query, its names in lower case.
#[derive(Debug, Default)]
struct Query(HashMap<String, String>);

impl Query {
    fn parse(query: &str) -> Self {
        let mut values = HashMap::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            values.insert(unescape(key).to_ascii_lowercase(), unescape(value));
        }
        Self(values)
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn required(&self, key: &str) -> Result<&str, String> {
        self.get(key).ok_or_else(|| format!("missing {key}="))
    }

    /// A hex (`0x...`) or decimal number.
    fn number(&self, key: &str) -> Result<i64, String> {
        let text = self.required(key)?.trim();
        let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            Some(digits) => i64::from_str_radix(digits, 16).ok(),
            None => text.parse().ok(),
        };
        parsed.ok_or_else(|| format!("not a number: {text}"))
    }

    fn number_or(&self, key: &str, default: i64) -> Result<i64, String> {
        if self.get(key).is_some() { self.number(key) } else { Ok(default) }
    }

    /// A player index (0 to 65535).
    fn index(&self, key: &str) -> Result<u16, String> {
        u16::try_from(self.number(key)?).map_err(|_| format!("{key} is out of range"))
    }
}

/// Undoes URL escapes: `%XX`, and `+` for a space (form encoding, which
/// Python's `urlencode` uses).
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok());
        match (escaped, bytes[i]) {
            (Some(byte), _) => {
                out.push(byte);
                i += 3;
                continue;
            }
            (None, b'+') => out.push(b' '),
            (None, byte) => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
