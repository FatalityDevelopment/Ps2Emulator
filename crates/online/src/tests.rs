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
        types::{class, lobby, rt, status},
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

    fn write(&mut self, packet: &Packet) {
        self.socket.write_all(&packet.serialize()).unwrap();
    }

    /// Sends encrypted as client traffic.
    fn send(&mut self, kind: u8, payload: Vec<u8>) {
        let (cipher, hash) = rc4::encrypt(&self.key, context::CLIENT_SESSION, &payload);
        self.write(&Packet { kind, payload: cipher, hash: Some(hash) });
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
                    let clear = scert::clear_prefix(packet.kind, packet.payload.len());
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
                matches!(packet.kind, rt::CLIENT_ECHO | rt::SERVER_CRYPTKEY_PEER),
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
    udp.send_to(&[1, 2, 3, 4], address("NAT")).unwrap();
    let mut echo = [0u8; 16];
    let n = udp.recv(&mut echo).unwrap();
    let port = udp.local_addr().unwrap().port();
    assert_eq!(&echo[..n], &[127, 0, 0, 1, (port >> 8) as u8, port as u8]);

    let get = |path: &str| {
        let mut socket = TcpStream::connect(address("Patch")).unwrap();
        write!(socket, "GET {path} HTTP/1.0\r\nHost: updates.pdonline.scea.com\r\n\r\n").unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    let patch = get("/_socom2-prod/currentpatch/APACHE00.ZDB");
    assert!(patch.starts_with("HTTP/1.0 200 OK"), "{patch}");
    assert!(patch.ends_with("\r\n\r\nPATCHDATA"));
    assert!(get("/other").starts_with("HTTP/1.1 404"));
    assert!(get("/stats").contains("\"playersOnline\":0"));

    // The emulator's NAT: names to the gateway, canonical ports to ours.
    let gateway = crate::EMULATOR_GATEWAY;
    let services = online.services(gateway);
    assert_eq!(services.resolve("gate1.us.dnas.playstation.org"), Some(gateway));
    assert_eq!(services.resolve("socom2-prod.pdonline.scea.com"), Some(gateway));
    assert_eq!(services.resolve("example.com"), None);
    assert_eq!(services.tcp.get(&80), Some(&address("Patch")));
    assert_eq!(services.tcp.get(&10071), Some(&address("MUIS")));
    assert_eq!(services.udp.get(&10069), Some(&address("NAT")));
    assert!(!services.tcp.contains_key(&443), "DNAS is off in this test");

    drop(online);
    let _ = std::fs::remove_dir_all(&dir);
}
