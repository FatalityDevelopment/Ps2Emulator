//! End to end: a scripted console logs in on MAS and lists the briefing
//! rooms on MLS, over real sockets.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use num_bigint::BigUint;

use crate::{
    Config, Mode, Online,
    medius::{
        io::{Reader, Writer, width},
        scert::{self, Packet, context, rc4, rsa},
        types::{class, lobby, lobby_ext, rt, status},
    },
};

struct Console {
    socket: TcpStream,
    key: [u8; 64],
    pending: Vec<u8>,
}

impl Console {
    /// Connects and runs the v108 handshake with `access_key` (none for MAS).
    fn connect(address: SocketAddr, access_key: &str) -> Self {
        Self::connect_world(address, 1, access_key)
    }

    /// Connects to `world` (SOCOM II packs it in the target's high byte).
    fn connect_world(address: SocketAddr, world: u8, access_key: &str) -> Self {
        let socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut console = Self { socket, key: [0; 64], pending: Vec::new() };
        console.write(&Packet::new(rt::CLIENT_CONNECT_TCP, Vec::new()));
        // Our "public key" is any value below the server's modulus.
        let ours = rsa::random_below(&rsa::SERVER.n);
        console
            .write(&Packet::new(rt::CLIENT_CRYPTKEY_PUBLIC, rsa::encrypt(&rsa::SERVER.n, &ours)));
        let peer = console.expect(rt::SERVER_CRYPTKEY_PEER);
        console.key = peer.payload.try_into().unwrap();
        assert!(BigUint::from_bytes_le(&console.key) < BigUint::from_bytes_le(&ours));
        let mut connect = Writer::new();
        connect
            .u32(u32::from(world) << 24 | 0x00D2_0801)
            .u8(0)
            .i32(10683)
            .pad(64)
            .string("", width::SESSION_KEY)
            .string(access_key, width::ACCESS_KEY);
        console.send(rt::CLIENT_CONNECT_TCP, connect.finish());
        console.expect(rt::SERVER_CRYPTKEY_GAME);
        console.expect(rt::SERVER_CONNECT_ACCEPT_TCP);
        console.expect(rt::SERVER_CONNECT_COMPLETE);
        console
    }

    /// Connects as SOCOM: Combined Assault does (v111): hello, a connect in
    /// the clear with no key exchange, READY_REQUIRE and READY_TCP.
    fn connect_v111(address: SocketAddr, app_id: i32) -> Self {
        let socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut console = Self { socket, key: [0; 64], pending: Vec::new() };
        console.write(&Packet::new(rt::CLIENT_HELLO, vec![0x6E, 0x00, 111, 0x00]));
        console.expect(rt::SERVER_HELLO);
        let mut connect = Writer::new();
        connect.u32(1).i32(app_id).pad(64);
        console.write(&Packet::new(rt::CLIENT_CONNECT_TCP, connect.finish()));
        console.expect(rt::SERVER_CONNECT_REQUIRE);
        console.write(&Packet::new(rt::CLIENT_CONNECT_READY_REQUIRE, Vec::new()));
        console.expect(rt::SERVER_CRYPTKEY_GAME);
        console.expect(rt::SERVER_CONNECT_ACCEPT_TCP);
        console.write(&Packet::new(rt::CLIENT_CONNECT_READY_TCP, Vec::new()));
        console.expect(rt::SERVER_CONNECT_COMPLETE);
        console.expect(rt::SERVER_ECHO);
        console
    }

    /// A Medius request in the clear (a v111 client without a session key).
    fn medius_plain(&mut self, message_class: u8, kind: u8, body: &[u8]) {
        let mut payload = vec![message_class, kind];
        payload.extend_from_slice(body);
        self.write(&Packet::new(rt::CLIENT_APP_TOSERVER, payload));
    }

    fn write(&mut self, packet: &Packet) {
        self.socket.write_all(&packet.serialize()).unwrap();
    }

    /// Sends encrypted as client traffic.
    fn send(&mut self, kind: u8, mut payload: Vec<u8>) {
        let clear = scert::clear_prefix(kind, &payload, false);
        let (cipher, hash) = rc4::encrypt(&self.key, context::CLIENT_SESSION, &payload[clear..]);
        payload.truncate(clear);
        payload.extend(cipher);
        self.write(&Packet { kind, payload, hash: Some(hash) });
    }

    fn medius(&mut self, message_class: u8, kind: u8, body: &[u8]) {
        let mut payload = vec![message_class, kind];
        payload.extend_from_slice(body);
        self.send(rt::CLIENT_APP_TOSERVER, payload);
    }

    fn read(&mut self) -> Packet {
        loop {
            if let Some((mut packet, used)) = Packet::read(&self.pending) {
                self.pending.drain(..used);
                if let Some(hash) = packet.hash {
                    let clear = scert::clear_prefix(packet.kind, &packet.payload, false);
                    rc4::decrypt(&self.key, &hash, &mut packet.payload[clear..]);
                }
                return packet;
            }
            let mut buffer = [0u8; 4096];
            let n = self.socket.read(&mut buffer).unwrap();
            assert!(n > 0, "the server closed the connection");
            self.pending.extend_from_slice(&buffer[..n]);
        }
    }

    fn expect(&mut self, kind: u8) -> Packet {
        loop {
            let packet = self.read();
            if packet.kind == kind {
                return packet;
            }
            // Keepalives, and the DME's second CRYPTKEY_PEER, are not what we wait for.
            assert!(
                matches!(packet.kind, rt::CLIENT_ECHO | rt::SERVER_ECHO | rt::SERVER_CRYPTKEY_PEER),
                "unexpected message {:02X}",
                packet.kind
            );
        }
    }

    /// The next Medius reply of `kind`, without its class and type.
    fn reply(&mut self, kind: u8) -> Vec<u8> {
        let packet = self.expect(rt::SERVER_APP);
        assert_eq!(packet.payload[1], kind, "reply type");
        packet.payload[2..].to_vec()
    }
}

/// SOCOM: Combined Assault (v111): hello, a connect in the clear with no
/// key exchange, and the universe without anti-cheat rounds.
#[test]
fn a_v111_console_connects_in_the_clear_and_gets_the_universe() {
    let dir = std::env::temp_dir().join(format!("ps2-online-v111-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        universe_name: "Test Universe".into(),
        allowed_app_ids: vec![21834],
        ..Config::default()
    };
    let mas_port = config.mas_port;
    let online = Online::start(config, Mode::Emulator).unwrap();
    let muis = online.status().into_iter().find(|s| s.name == "MUIS").and_then(|s| s.address);
    let socket = TcpStream::connect(muis.unwrap()).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut console = Console { socket, key: [0; 64], pending: Vec::new() };

    console.write(&Packet::new(rt::CLIENT_HELLO, vec![0x6E, 0x00, 111, 0x00]));
    console.expect(rt::SERVER_HELLO);
    let mut connect = Writer::new();
    connect.u32(1).i32(21834).pad(64);
    console.write(&Packet::new(rt::CLIENT_CONNECT_TCP, connect.finish()));
    let require = console.expect(rt::SERVER_CONNECT_REQUIRE);
    assert_eq!(require.hash, None, "no session key, so in the clear");
    console.write(&Packet::new(rt::CLIENT_CONNECT_READY_REQUIRE, Vec::new()));
    let game = console.expect(rt::SERVER_CRYPTKEY_GAME);
    assert_eq!((game.payload.len(), game.hash), (64, None), "a game key, in the clear");
    let accept = console.expect(rt::SERVER_CONNECT_ACCEPT_TCP);
    assert_eq!(accept.payload.len(), 24, "[player:2][scert id:4][count:2][ip:16]");
    let ip = Reader::new(&accept.payload[8..]).string(16);
    assert!(ip.parse::<std::net::Ipv4Addr>().is_ok(), "the address as text: {ip:?}");
    console.write(&Packet::new(rt::CLIENT_CONNECT_READY_TCP, Vec::new()));
    console.expect(rt::SERVER_CONNECT_COMPLETE);
    console.expect(rt::SERVER_ECHO);

    // GetUniverseInformation, as SOCOM CA sends it: [message ID:21][pad:3]
    // [filter:4][character encoding:4][language:4].
    let id = [9u8; width::MESSAGE_ID];
    let mut request = vec![class::MESSAGE_CLASS_LOBBY, lobby::GET_UNIVERSE_INFORMATION];
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0, 0, 0]);
    for field in [0x37Eu32, 2, 1] {
        request.extend_from_slice(&field.to_le_bytes());
    }
    console.write(&Packet::new(rt::CLIENT_APP_TOSERVER, request));
    // The SVO URL first, under the same message ID.
    let svo = console.reply(lobby_ext::UNIVERSE_SVO_URL_RESPONSE);
    assert_eq!(&svo[..21], &id);
    // A counted string: its length with the NUL, then the text.
    assert_eq!(usize::from(svo[21]), svo.len() - 22, "{svo:02X?}");
    assert!(svo[22..].starts_with(b"http://") && svo.ends_with(&[0]), "{svo:02X?}");
    // Then the variable information, packed, with the filter echoed.
    let entry = console.reply(lobby_ext::UNIVERSE_VARIABLE_INFORMATION_RESPONSE);
    assert_eq!(&entry[..21], &id, "the message ID is echoed");
    let mut r = Reader::new(&entry[21..]);
    assert_eq!(r.i32(), 0, "success");
    assert_eq!(r.u32(), 0x37E, "the filter");
    assert_eq!(r.i32(), 1, "universe ID");
    assert_eq!(r.string(128), "Test Universe");
    assert!(r.string(128).parse::<std::net::Ipv4Addr>().is_ok(), "MAS's address");
    assert_eq!(r.i32(), i32::from(mas_port));
    r.skip(256);
    assert_eq!(r.i32(), 1, "up");
    r.skip(8);
    r.skip(128); // extra info (no billing: 0x80 is not asked for)
    assert_eq!(r.bytes(1), [1], "end of list");
    assert_eq!(entry.len(), 21 + 8 + 4 + 128 + 132 + 256 + 12 + 128 + 1);
    console.reply(lobby::UNIVERSE_NEWS_RESPONSE);

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

/// SOCOM: Combined Assault on MLS makes the key exchange; what the server
/// encrypts must be under the client context, the only key it holds then.
#[test]
fn a_v111_console_with_a_session_key_gets_client_context_traffic() {
    let dir = std::env::temp_dir().join(format!("ps2-online-v111-mls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let mls = online.status().into_iter().find(|s| s.name == "MLS").and_then(|s| s.address);
    let socket = TcpStream::connect(mls.unwrap()).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut console = Console { socket, key: [0; 64], pending: Vec::new() };
    console.write(&Packet::new(rt::CLIENT_HELLO, vec![0x6E, 0x00, 111, 0x00]));
    console.expect(rt::SERVER_HELLO);
    let ours = rsa::random_below(&rsa::SERVER.n);
    console.write(&Packet::new(rt::CLIENT_CRYPTKEY_PUBLIC, rsa::encrypt(&rsa::SERVER.n, &ours)));
    console.key = console.expect(rt::SERVER_CRYPTKEY_PEER).payload.try_into().unwrap();
    let mut connect = Writer::new();
    connect.u32(1).i32(20604).pad(64).string("", width::SESSION_KEY).string("", width::ACCESS_KEY);
    console.send(rt::CLIENT_CONNECT_TCP, connect.finish());
    let require = console.expect(rt::SERVER_CONNECT_REQUIRE);
    let hash = require.hash.expect("encrypted under the session key");
    assert_eq!(hash[3] >> 5, context::CLIENT_SESSION, "the client context");
    console.send(rt::CLIENT_CONNECT_READY_REQUIRE, vec![0]);
    console.expect(rt::SERVER_CRYPTKEY_GAME);
    console.expect(rt::SERVER_CONNECT_ACCEPT_TCP);
    console.send(rt::CLIENT_CONNECT_READY_TCP, vec![0x0E, 0x01]);
    console.expect(rt::SERVER_CONNECT_COMPLETE);

    // The briefing rooms: ChannelList_ExtraInfo, [id:21][pad:1][page:2][size:2].
    let id = [3u8; width::MESSAGE_ID];
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::CHANNEL_LIST_EXTRA_INFO];
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0, 1, 0, 0xE7, 0x03]);
    console.send(rt::CLIENT_APP_TOSERVER, request);
    // Every room for the multiplayer briefing screen (generic field level 0),
    // then the first four regional rooms again for the co-op one (level 1),
    // each with a world id of its own.
    let mut rooms = crate::config::retail_rooms();
    let regional = rooms[4..8].to_vec();
    assert_eq!(regional[0].name, "US EAST");
    let multiplayer = rooms.len();
    rooms.extend(regional);
    let total = rooms.len();
    for (i, room) in rooms.iter().enumerate() {
        let coop = i >= multiplayer;
        let entry = console.reply(lobby::CHANNEL_LIST_EXTRA_INFO_RESPONSE);
        assert_eq!(entry.len(), 132, "what SOCOM CA's callback copies");
        assert_eq!(&entry[..21], &id);
        let world = Reader::new(&entry[28..]).i32();
        assert_eq!(world, room.world_id + if coop { 0x1000 } else { 0 });
        assert_eq!(Reader::new(&entry[56..]).i32(), i32::from(coop), "generic field level");
        let name = if coop { format!("{} CO-OP", room.name) } else { room.name.clone() };
        assert_eq!(Reader::new(&entry[64..]).string(64), name, "names the console tells apart");
        assert_eq!(entry[128], u8::from(i == total - 1), "end of list");
    }

    // Outside a briefing room (world 1): no games, one 420-byte entry with
    // MEDIUS_NO_RESULT that ends the list.
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::GAME_LIST_EXTRA_INFO];
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0, 1, 0, 0, 1]);
    console.send(rt::CLIENT_APP_TOSERVER, request);
    let games = console.reply(lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE);
    assert_eq!(games.len(), 420);
    assert_eq!(Reader::new(&games[24..]).i32(), status::MEDIUS_NO_RESULT);
    assert_eq!(games[416], 1);

    // SetLobbyWorldFilter: 52 bytes back.
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, 0x31];
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0; 7]);
    console.send(rt::CLIENT_APP_TOSERVER, request);
    assert_eq!(console.reply(0x32).len(), 52);

    // FileDownload (the player's profile, on the way into the community):
    // there is none, so one 508-byte reply ends it with an error status.
    let mut request = vec![class::MESSAGE_CLASS_LOBBY, lobby::FILE_DOWNLOAD];
    request.extend_from_slice(&[0; 172]);
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0; 3]);
    console.send(rt::CLIENT_APP_TOSERVER, request);
    let download = console.reply(lobby::FILE_DOWNLOAD_RESPONSE);
    assert_eq!(download.len(), 508, "what SOCOM CA's callback reads");
    assert_eq!(Reader::new(&download[476..]).i32(), 3, "transfer status: error");
    assert_ne!(Reader::new(&download[480..]).i32(), 0, "a failed load");
    assert_eq!(&download[484..505], &id);

    // AddToBuddyListConfirmation (lobby ext 0x05, [id:21][session key:17]
    // [pad:2][account:4][type:4]): the lobby 0x44 reply is the 64 bytes
    // SOCOM CA's handler consumes, not SOCOM II's 72.
    let mut add = Writer::new();
    add.bytes(&id).string("", width::SESSION_KEY).pad(2).i32(4).i32(1);
    let mut request =
        vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::ADD_TO_BUDDY_LIST_CONFIRMATION];
    request.extend(add.finish());
    console.send(rt::CLIENT_APP_TOSERVER, request);
    assert_eq!(console.reply(lobby::ADD_TO_BUDDY_LIST_CONFIRMATION_RESPONSE).len(), 64);

    // CreateGame as SOCOM CA sends it (lobby ext 0x2F, 232 bytes), then its
    // WorldReport (lobby ext 0x30, 384 bytes) with the map rotation in the
    // stats: the game list carries them back.
    let mut create = Writer::new();
    create.bytes(&id).string("", width::SESSION_KEY).pad(2).i32(20604).i32(2).i32(32).i32(0);
    create.string("SPECTER$~US EAST", 64).pad(64).pad(8).i32(0x44).pad(28).i32(4).pad(4);
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::CREATE_GAME];
    request.extend(create.finish());
    console.send(rt::CLIENT_APP_TOSERVER, request);
    let created = console.expect(rt::SERVER_APP);
    let world = Reader::new(&created.payload[2 + 28..]).i32();
    let stats = [0x49, 0, 0, 0x7F, 0, 0x0E, 0, 0, 0x64, 0x0B, 0x06, 0x7F, 0x07, 0, 0, 0];
    let mut report = Writer::new();
    report.i32(world).i32(1).string("SPECTER$~US EAST", 64).bytes(&stats).pad(256 - stats.len());
    report.i32(2).i32(32).i32(1).i32(0).i32(0).i32(0x44).i32(1).pad(24).i32(1);
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::WORLD_REPORT];
    request.extend(report.finish());
    console.send(rt::CLIENT_APP_TOSERVER, request);
    let mut request = vec![class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::GAME_LIST_EXTRA_INFO];
    request.extend_from_slice(&id);
    request.extend_from_slice(&[0, 1, 0, 0, 1]);
    console.send(rt::CLIENT_APP_TOSERVER, request);
    let game = console.reply(lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE);
    assert_eq!(game.len(), 420);
    assert_eq!(Reader::new(&game[24..]).i32(), status::MEDIUS_SUCCESS);
    assert_eq!(Reader::new(&game[28..]).i32(), world);
    assert_eq!(Reader::new(&game[96..]).string(64), "SPECTER$~US EAST");
    assert_eq!(&game[160..160 + stats.len()], &stats, "the map rotation");
    assert_eq!(game[416], 1);

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

/// SOCOM: Combined Assault on MAS: the reply sizes its client consumes.
#[test]
fn a_v111_console_begins_a_session_on_mas() {
    let dir = std::env::temp_dir().join(format!("ps2-online-v111-mas-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let mas = online.status().into_iter().find(|s| s.name == "MAS").and_then(|s| s.address);
    let mut console = Console::connect_v111(mas.unwrap(), 20604);

    // ExtendedSessionBegin: [message ID:21][...]; the reply is padded.
    let id = [5u8; width::MESSAGE_ID];
    let mut request = id.to_vec();
    request.extend_from_slice(&[0; 21]);
    console.medius_plain(
        class::MESSAGE_CLASS_LOBBY_EXT,
        lobby_ext::EXTENDED_SESSION_BEGIN_REQUEST,
        &request,
    );
    let begin = console.reply(lobby::SESSION_BEGIN_RESPONSE);
    assert_eq!(begin.len(), 48, "[id:21][pad:3][status:4][key:17][pad:3]");
    assert_eq!(&begin[..21], &id);
    assert_eq!(Reader::new(&begin[24..]).i32(), 0);
    let key = Reader::new(&begin[28..]).string(width::SESSION_KEY);
    assert_eq!(key.len(), 16);

    // GetWorldSecurityLevel: [id:21][pad:3][session key:17][pad:3][world:4][app type:4].
    let mut w = Writer::new();
    w.bytes(&id).pad(3).string(&key, width::SESSION_KEY).pad(3).i32(9).i32(1);
    console.medius_plain(class::MESSAGE_CLASS_LOBBY, lobby::GET_WORLD_SECURITY_LEVEL, &w.finish());
    let level = console.reply(lobby::GET_WORLD_SECURITY_LEVEL_RESPONSE);
    assert_eq!(level.len(), 40);
    let mut r = Reader::new(&level[24..]);
    assert_eq!((r.i32(), r.i32(), r.i32(), r.i32()), (0, 9, 1, 0));

    // Then GetAccessLevelInfo and GetServerTime, [message ID:21] each.
    console.medius_plain(class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::GET_ACCESS_LEVEL_INFO, &id);
    let access = console.reply(lobby_ext::GET_ACCESS_LEVEL_INFO_RESPONSE);
    assert_eq!(access.len(), 32);
    assert_eq!(Reader::new(&access[28..]).i32(), 2, "a verified account");
    console.medius_plain(class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::GET_SERVER_TIME, &id);
    let time = console.reply(lobby_ext::GET_SERVER_TIME_RESPONSE);
    assert_eq!(time.len(), 36);
    assert!(Reader::new(&time[28..]).i32() > 1_700_000_000, "now, in GMT seconds");
    for (request, reply, size) in [(0x0Bu8, 0x0Cu8, 28usize), (0x33, 0x34, 32)] {
        console.medius_plain(class::MESSAGE_CLASS_LOBBY_EXT, request, &id);
        assert_eq!(console.reply(reply).len(), size);
    }

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_console_logs_in_and_lists_the_rooms() {
    let dir = std::env::temp_dir().join(format!("ps2-online-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let address = |name: &str| {
        online.status().into_iter().find(|s| s.name == name).and_then(|s| s.address).unwrap()
    };

    let mut mas = Console::connect(address("MAS"), "");
    let id = [7u8; width::MESSAGE_ID];
    mas.medius(class::MESSAGE_CLASS_LOBBY, lobby::SESSION_BEGIN, &id);
    let begin = mas.reply(lobby::SESSION_BEGIN_RESPONSE);
    assert_eq!(&begin[..21], &id, "the message ID is echoed");
    let session = Reader::new(&begin[28..]).string(width::SESSION_KEY);
    assert_eq!(session.len(), 16);

    let mut login = Writer::new();
    login
        .bytes(&id)
        .string(&session, width::SESSION_KEY)
        .string("Seal", width::ACCOUNT_NAME)
        .string("pw", width::PASSWORD);
    mas.medius(class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGIN, &login.finish());
    let reply = mas.reply(lobby::ACCOUNT_LOGIN_RESPONSE);
    let mut r = Reader::new(&reply);
    r.skip(24);
    assert_eq!(r.i32(), status::MEDIUS_SUCCESS);
    assert!(r.i32() > 0, "an account ID");
    assert_eq!(reply.len(), 24 + 4 + 12 + 156);

    let mut mls = Console::connect(address("MLS"), &session);
    mls.medius(class::MESSAGE_CLASS_LOBBY, lobby::CHANNEL_LIST_EXTRA_INFO0, &id);
    let mut rooms = Vec::new();
    loop {
        let room = mls.reply(lobby::CHANNEL_LIST_EXTRA_INFO_RESPONSE);
        assert_eq!(room.len(), 0x70);
        rooms.push(Reader::new(&room[0x2C..]).string(64));
        if room[0x6C] == 1 {
            break;
        }
    }
    assert_eq!(rooms.len(), 11);
    assert_eq!(rooms[4], "US EAST");
    assert_eq!(online.activity().players_online, 1, "the lobby connection counts as present");

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Logs `name` in on MAS; the session key.
fn login(mas: SocketAddr, name: &str) -> String {
    let mut console = Console::connect(mas, "");
    let id = [1u8; width::MESSAGE_ID];
    console.medius(class::MESSAGE_CLASS_LOBBY, lobby::SESSION_BEGIN, &id);
    let begin = console.reply(lobby::SESSION_BEGIN_RESPONSE);
    let session = Reader::new(&begin[28..]).string(width::SESSION_KEY);
    let mut login = Writer::new();
    login
        .bytes(&id)
        .string(&session, width::SESSION_KEY)
        .string(name, width::ACCOUNT_NAME)
        .string("pw", width::PASSWORD);
    console.medius(class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGIN, &login.finish());
    console.reply(lobby::ACCOUNT_LOGIN_RESPONSE);
    session
}

/// Joins game `game` on `mls`: the DME world and the slot's access key.
fn join(mls: &mut Console, session: &str, game: i32) -> (u8, String) {
    let mut join = Writer::new();
    join.pad(width::MESSAGE_ID)
        .string(session, width::SESSION_KEY)
        .pad(2)
        .i32(game)
        .i32(0)
        .pad(32)
        .i32(0);
    mls.medius(class::MESSAGE_CLASS_LOBBY, lobby::JOIN_GAME, &join.finish());
    let reply = mls.reply(lobby::JOIN_GAME_RESPONSE);
    assert_eq!(Reader::new(&reply[24..]).i32(), status::MEDIUS_SUCCESS);
    // [header:28][host type:4][NetConnectionInfo: type 4, addresses 48, world 4, key 64, session 17, access 17]
    let world = Reader::new(&reply[32 + 52..]).i32();
    let access = Reader::new(&reply[32 + 137..]).string(width::ACCESS_KEY);
    (u8::try_from(world).unwrap(), access)
}

#[test]
fn two_consoles_play_a_game_through_the_dme() {
    let dir = std::env::temp_dir().join(format!("ps2-online-dme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let address = |name: &str| {
        online.status().into_iter().find(|s| s.name == name).and_then(|s| s.address).unwrap()
    };
    let (host_session, guest_session) =
        (login(address("MAS"), "Host"), login(address("MAS"), "Guest"));
    let mut host_mls = Console::connect_world(address("MLS"), 0x44, &host_session);
    let mut guest_mls = Console::connect_world(address("MLS"), 0x44, &guest_session);

    let mut create = Writer::new();
    create.pad(width::MESSAGE_ID).string(&host_session, width::SESSION_KEY).pad(2);
    create.i32(10683).i32(2).i32(8).i32(0x33).string("Ranked", 64).pad(64).i32(0).i32(1).pad(16);
    host_mls.medius(class::MESSAGE_CLASS_LOBBY, lobby::CREATE_GAME_REQUEST0, &create.finish());
    let created = host_mls.reply(lobby::CREATE_GAME_RESPONSE);
    assert_eq!(Reader::new(&created[24..]).i32(), status::MEDIUS_SUCCESS);
    let game = Reader::new(&created[28..]).i32();

    let (world, host_key) = join(&mut host_mls, &host_session, game);
    let (guest_world, guest_key) = join(&mut guest_mls, &guest_session, game);
    assert_eq!(world, guest_world);
    assert_ne!(host_key, guest_key);

    let mut host = Console::connect_world(address("DME"), world, &host_key);
    let version = host.reply(0x00);
    assert_eq!(&version[..9], b"1.22.0140");
    let mut guest = Console::connect_world(address("DME"), world, &guest_key);
    guest.reply(0x00);

    host.send(rt::CLIENT_APP_BROADCAST, b"hello".to_vec());
    let relayed = guest.expect(rt::CLIENT_APP_SINGLE);
    assert_eq!(&relayed.payload[..2], &[0, 0], "from the host's slot");
    assert_eq!(&relayed.payload[2..], b"hello");
    assert_eq!(online.activity().players_in_games, 2);

    drop((host, guest));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(online.activity().players_in_games, 0, "slots are released");
    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nat_patch_and_the_gateway_rules() {
    let dir = std::env::temp_dir().join(format!("ps2-online-patch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("patch")).unwrap();
    std::fs::write(dir.join("patch").join("APACHE00.ZDB"), b"PATCHDATA").unwrap();
    std::fs::write(dir.join("patch").join("TRIDENT0.ZDB"), b"CAPATCH").unwrap();
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let address = |name: &str| {
        online.status().into_iter().find(|s| s.name == name).and_then(|s| s.address).unwrap()
    };

    // NAT: our address and port, the port big-endian.
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let port = udp.local_addr().unwrap().port();
    for name in ["NAT", "NAT (SOCOM 1)"] {
        udp.send_to(&[1, 2, 3, 4], address(name)).unwrap();
        let mut echo = [0u8; 16];
        let n = udp.recv(&mut echo).unwrap();
        assert_eq!(&echo[..n], &[127, 0, 0, 1, (port >> 8) as u8, port as u8]);
    }

    let get = |path: &str| {
        let mut socket = TcpStream::connect(address("Patch")).unwrap();
        write!(socket, "GET {path} HTTP/1.0\r\nHost: updates.pdonline.scea.com\r\n\r\n").unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).unwrap();
        String::from_utf8_lossy(&response).into_owned()
    };
    let patch = get("/_socom2-prod/currentpatch/APACHE00.ZDB");
    assert!(patch.starts_with("HTTP/1.0 200 OK"), "{patch}");
    assert!(patch.ends_with("\r\n\r\nPATCHDATA"));
    assert!(get("/other").starts_with("HTTP/1.1 404"));
    assert!(get("/stats").contains("\"playersOnline\":0"));

    // SVO (SOCOM: Combined Assault's community): the index with its MAC,
    // then the login post.
    let mac = "0123456789abcdef0123456789abcdef";
    let mut socket = TcpStream::connect(address("Patch")).unwrap();
    write!(socket, "GET /SOCOMCA_SVML/index.jsp HTTP/1.0\r\nX-SVOMac: {mac}\r\n\r\n").unwrap();
    let mut index = String::new();
    socket.read_to_string(&mut index).unwrap();
    assert!(index.starts_with("HTTP/1.0 200 OK"), "{index}");
    let expected = crate::svo::server_mac(mac).unwrap();
    assert!(index.contains(&format!("X-SVOMac: {expected}\r\n")), "{index}");
    assert!(index.contains("name=\"loginEncryptedURI\"") && index.contains("<BROWSER_INIT"));
    let form = "userName=SPECTER&passWord=x";
    let mut socket = TcpStream::connect(address("Patch")).unwrap();
    write!(
        socket,
        "POST /SOCOMCA_SVML/account/Account_Encrypted_Login_Submit.jsp HTTP/1.0\r\n\
         Content-Length: {}\r\n\r\n{form}",
        form.len()
    )
    .unwrap();
    let mut login = String::new();
    socket.read_to_string(&mut login).unwrap();
    assert!(login.contains("text/svml"), "{login}");
    assert!(login.contains("<message>ACCT_LOGIN_SUCCESS</message>"), "{login}");
    assert!(login.contains("<userName>SPECTER</userName>"), "{login}");

    // The community pages: the logo, the patch page with its download
    // button, and the patch itself.
    assert!(index.contains("name=\"SOCOMCA_PATCH\""), "a patch to offer: {index}");
    let logo = get("/SOCOMCA_SVML/images/codedesigner-logo.gif");
    assert!(
        logo.contains("Content-Type: image/gif\r\n") && logo.contains("\r\n\r\nGIF89a"),
        "{logo}"
    );
    let logo = get("/SOCOMCA_SVML/images/codedesigner-logo.tm2");
    assert!(
        logo.contains("Content-Type: image/tm2\r\n") && logo.contains("\r\n\r\nTIM2"),
        "{logo}"
    );
    // Data the game reads at login and for its friends' ranks: no page
    // (whose logo would start a background load that never finishes).
    let reply = get("/SOCOMCA_SVML/commerce/Commerce_PurchaseList.jsp?categoryID=default");
    assert!(reply.ends_with("<SVML>\r\n</SVML>") && !reply.contains("<IMAGE"), "{reply}");
    let reply = get("/SOCOMCA_SVML/stats/Stats_CareerRankInfo.jsp?playerList=11,999999");
    assert!(reply.contains("<RankInfo>") && !reply.contains("<IMAGE"), "{reply}");
    let reply = get("/SOCOMCA_SVML/profile/Profile_GetPlayerProfile.jsp?PlayerID=999999");
    assert!(reply.contains("<Profile exists=\"false\"></Profile>"), "{reply}");
    // Creating a game: a form whose action the game posts to next, then
    // the game's SVO ID (a new one each time); a joining player's success.
    let form = get("/SOCOMCA_SVML/game/Game_Create.jsp?gameMode=8");
    assert!(
        form.contains("<Create_Game action=\"http://") && form.contains("Game_Create_Submit.jsp"),
        "{form}"
    );
    let id = |reply: String| {
        assert!(reply.contains("<message>GAME_CREATE_SUCCESS</message>"), "{reply}");
        let at = reply.find("<gameID>").expect("a <gameID>") + 8;
        reply[at..].split('<').next().unwrap_or_default().parse::<u32>().expect("a number")
    };
    let first = id(get("/SOCOMCA_SVML/game/Game_Create_Submit.jsp"));
    assert_ne!(first, id(get("/SOCOMCA_SVML/game/Game_Create_Submit.jsp")));
    let player = get("/SOCOMCA_SVML/game/Game_Create_Player_Submit.jsp?SVOGameID=1&playerSide=1");
    assert!(
        player.contains("<GamePlayer><status><id>20422</id></status></GamePlayer>"),
        "{player}"
    );
    let reply = get("/SOCOMCA_SVML/game/");
    assert!(reply.ends_with("<SVML>\r\n</SVML>") && !reply.contains("<IMAGE"), "{reply}");
    let progress = get("/SOCOMCA_SVML/download/patchDownload_Submit.jsp");
    assert!(progress.contains("name=\"downloadProgressRect\""), "{progress}");
    let page = get("/SOCOMCA_SVML/download/patchDownload.jsp");
    assert!(
        page.contains("<SOCOM_PLUGIN name=\"socom\" type=\"DOWNLOAD\"")
            && page.contains("name=\"download_patch\""),
        "{page}"
    );
    assert!(page.contains("download/patchDownload_Submit.jsp"), "the progress page: {page}");
    let patch = get("/SOCOMCA_SVML/download/TRIDENT0.ZDB");
    assert!(
        patch.contains("application/octet-stream") && patch.ends_with("\r\n\r\nCAPATCH"),
        "{patch}"
    );
    let home = get("/SOCOMCA_SVML/home.jsp");
    assert!(
        home.contains("codedesigner-logo.tm2") && home.contains("players_online.jsp"),
        "{home}"
    );
    assert!(home.contains("type=\"CHAT_LOBBY\"") && home.contains("name=\"chatOutput\""), "{home}");
    for page in [
        "players_online.jsp",
        "players.jsp",
        "clans.jsp",
        "leaderboards.jsp",
        "status.jsp",
        "help.jsp",
    ] {
        let svml = get(&format!("/SOCOMCA_SVML/{page}"));
        assert!(svml.contains("text/svml") && svml.ends_with("</SVML>"), "{page}: {svml}");
    }

    // The emulator's NAT: names to the gateway, canonical ports to ours.
    let gateway = crate::EMULATOR_GATEWAY;
    let services = online.services(gateway);
    assert_eq!(services.resolve("gate1.us.dnas.playstation.org"), Some(gateway));
    assert_eq!(services.resolve("socom2-prod.pdonline.scea.com"), Some(gateway));
    // SOCOM: Combined Assault's Medius name.
    assert_eq!(services.resolve("socomca.ps2.online.scea.com"), Some(gateway));
    assert_eq!(services.resolve("notonline.scea.com"), None);
    assert_eq!(services.resolve("example.com"), None);
    assert_eq!(services.tcp.get(&80), Some(&address("Patch")));
    assert_eq!(services.tcp.get(&10071), Some(&address("MUIS")));
    assert_eq!(services.udp.get(&10069), Some(&address("NAT")));
    assert_eq!(services.udp.get(&10070), Some(&address("NAT (SOCOM 1)")));
    assert!(!services.tcp.contains_key(&443), "DNAS is off in this test");

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `GET path` on the debug API: the status code and the body.
fn debug_get(port: u16, path: &str) -> (u16, String) {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(socket, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    let code = response[9..12].parse().unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_owned();
    (code, body)
}

#[test]
fn the_debug_api_drives_the_lobby_and_a_game() {
    let dir = std::env::temp_dir().join(format!("ps2-online-debug-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        debug_api_port: port,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let address = |name: &str| {
        online.status().into_iter().find(|s| s.name == name).and_then(|s| s.address).unwrap()
    };
    assert!(!online.services(crate::EMULATOR_GATEWAY).tcp.contains_key(&port), "not for consoles");
    let get = |path: &str| debug_get(port, path);

    let (host_session, guest_session) =
        (login(address("MAS"), "Host"), login(address("MAS"), "Guest"));
    let mut host_mls = Console::connect_world(address("MLS"), 0x44, &host_session);
    let mut guest_mls = Console::connect_world(address("MLS"), 0x44, &guest_session);
    let clients = get("/clients").1;
    assert_eq!(clients.lines().count(), 2, "{clients}");
    assert!(clients.contains(" Host 127.0.0.1:"), "{clients}");
    assert_eq!(get("/peek?addr=0x100000").0, 400, "two players: which one?");

    // Virtual players show in the room.
    let (code, joined) = get("/lobby/join?name=BOT1&room=US+EAST");
    assert_eq!(code, 200, "{joined}");
    assert!(joined.ends_with("is now in room 0x44 US EAST"), "{joined}");
    let rooms = get("/rooms").1;
    assert!(rooms.contains("room 0x44 US EAST: 3/256 players"), "{rooms}");
    let bot = rooms.lines().find(|l| l.contains("BOT1")).unwrap();
    assert!(bot.ends_with(") MediusPlayerInChatWorld [virtual]"), "{rooms}");
    assert_eq!(get("/lobby/join?name=Host").0, 400, "a real player");
    assert_eq!(get("/lobby/join?name=X&room=0x99").0, 400);
    assert_eq!(get("/lobby/leave?name=BOT1").1, "'BOT1' left");
    assert_eq!(get("/lobby/leave?name=BOT1").0, 400);

    // Chat as anyone, to the room.
    let (code, chat) = get("/chat?client=Host&name=BOT1&text=hello%20there");
    assert_eq!((code, chat.as_str()), (200, "lobby chat from 'BOT1' sent to 2 player(s)"));
    for console in [&mut host_mls, &mut guest_mls] {
        let forwarded = console.reply(lobby::CHAT_FWD_MESSAGE);
        let mut r = Reader::new(&forwarded[width::MESSAGE_ID + 3 + 4..]);
        assert_eq!(r.string(width::ACCOUNT_NAME), "BOT1");
        assert_eq!(r.i32(), 0, "a broadcast");
        assert_eq!(r.string(width::CHAT_MESSAGE), "hello there");
    }

    // Peek: the console answers the RAW_MEMORY query.
    let peek = std::thread::spawn(move || debug_get(port, "/peek?client=Host&addr=0x44DFA0&len=3"));
    let query = host_mls.expect(rt::SERVER_CHEAT_QUERY);
    assert_eq!(query.payload[0], 0, "RAW_MEMORY");
    assert_eq!(&query.payload[5..13], &[0xA0, 0xDF, 0x44, 0, 3, 0, 0, 0]);
    let mut answer = query.payload.clone();
    answer.extend([0xAB, 0xCD, 0xEF]);
    host_mls.send(rt::SERVER_CHEAT_QUERY, answer);
    assert_eq!(peek.join().unwrap(), (200, "ABCDEF".to_owned()));
    assert_eq!(get("/poke?client=Host&addr=0x100&hex=0102").1, "poked 2 byte(s) at 0x00000100");
    let poke = host_mls.expect(rt::SERVER_MEMORY_POKE);
    assert_eq!(poke.payload, [0, 1, 0, 0, 2, 0, 0, 0, 1, 2]);

    // A game with a fake client in it.
    let mut create = Writer::new();
    create.pad(width::MESSAGE_ID).string(&host_session, width::SESSION_KEY).pad(2);
    create.i32(10683).i32(2).i32(8).i32(0x33).string("Bots", 64).pad(64).i32(0).i32(1).pad(16);
    host_mls.medius(class::MESSAGE_CLASS_LOBBY, lobby::CREATE_GAME_REQUEST0, &create.finish());
    let game = Reader::new(&host_mls.reply(lobby::CREATE_GAME_RESPONSE)[28..]).i32();
    let (world, host_key) = join(&mut host_mls, &host_session, game);
    let (_, guest_key) = join(&mut guest_mls, &guest_session, game);
    let mut host = Console::connect_world(address("DME"), world, &host_key);
    host.reply(0x00);
    let mut guest = Console::connect_world(address("DME"), world, &guest_key);
    guest.reply(0x00);

    let (code, fake) = get("/fake/join?index=5");
    assert_eq!(code, 200, "{fake}");
    assert!(fake.starts_with(&format!("fake client 5 joined DmeWorld(id={world}, game=0x")));
    assert!(fake.ends_with("clients=2/8), notified 2"), "{fake}");
    for console in [&mut host, &mut guest] {
        let notify = console.expect(rt::SERVER_CONNECT_NOTIFY);
        assert_eq!(notify.payload.len(), 2 + 16 + 64);
        assert_eq!(&notify.payload[..11], b"\x05\x00127.0.0.1");
    }
    assert_eq!(get("/fake/join?index=5").1, "slot 5 not free");
    let worlds = get("/worlds").1;
    assert!(worlds.contains("real=[0:acct"), "{worlds}");
    assert!(worlds.ends_with("] fake=[5:fake]"), "{worlds}");

    // What players send the fake client is kept; what it "sends" is relayed.
    guest.send(rt::CLIENT_APP_SINGLE, vec![5, 0, 0xAA, 0xBB]);
    host.send(rt::CLIENT_APP_BROADCAST, vec![0x01]);
    guest.expect(rt::CLIENT_APP_SINGLE);
    // The two come in on different connections, so in either order, and the guest's may still be on its way.
    for _ in 0..100 {
        if get("/fake/inbox").1.lines().count() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let inbox = get(&format!("/fake/inbox?world={world}&clear=1")).1;
    let lines: Vec<&str> = inbox.lines().collect();
    assert_eq!(lines.len(), 2, "{inbox}");
    assert!(lines.iter().any(|l| l.ends_with(" 1->5 [2] AABB")), "{inbox}");
    assert!(lines.iter().any(|l| l.ends_with(" 0->-1 [1] 01")), "{inbox}");
    assert_eq!(get("/fake/inbox").1, "(empty)");
    assert!(get("/app?from=5&hex=00160564").1.starts_with("app payload from 5 relayed to 2"));
    for console in [&mut host, &mut guest] {
        assert_eq!(console.expect(rt::CLIENT_APP_SINGLE).payload, [5, 0, 0x00, 0x16, 0x05, 0x64]);
    }
    assert!(get("/raw?type=0x09&hex=0500").1.starts_with("RT 0x09 sent to 2 client(s)"));
    host.expect(rt::SERVER_DISCONNECT_NOTIFY);
    let (code, left) = get("/fake/leave?index=5");
    assert_eq!(code, 200, "{left}");
    assert_eq!(host.expect(rt::SERVER_DISCONNECT_NOTIFY).payload.len(), 18);

    let (code, unknown) = get("/nothing");
    assert_eq!(code, 400);
    assert!(unknown.starts_with("unknown path; try /clients"));
    assert_eq!(get("/raw?type=0x100").1, "type must be 0..255");
    assert_eq!(get("/app?from=5&hex=XYZ").1, "not hex: XYZ");
    assert_eq!(get("/fake/join?layout=9").1, "layout must be v108, 4 or 8");

    drop((host, guest, host_mls, guest_mls));
    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_debug_api_can_be_switched_off() {
    let dir = std::env::temp_dir().join(format!("ps2-online-debug-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        debug_api_enabled: false,
        debug_api_port: port,
        ..Config::default()
    };
    let online = Online::start(config, Mode::Emulator).unwrap();
    let status = online.status().into_iter().find(|s| s.name == "Debug API").unwrap();
    assert_eq!(status.state, crate::State::Disabled);
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "nothing listens");
    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}
