//! MLS, the Medius Lobby Server: the community screen, the BRIEFING
//! rooms, game lists, creating and joining games (which reserves a DME
//! slot), and through [`social`] chat, friends, ignore lists, ladders and
//! clans.
//!
//! SOCOM II keeps one connection for the community screen and opens one
//! per briefing room (its world ID is the room's); replies that only the
//! room connection gets are marked so.

mod debug;
mod early;
mod presence;
mod social;

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::{
    base::{self, Conn, Handler, Options, Peer, PlayerStatus, message_id},
    io::{Reader, Writer, width},
    mas, net_connection_info,
    store::{Channel, Game, GameStatus},
    types::{class, connection, join_type, lobby, lobby_ext, player_status, status},
};
use crate::{Shared, crypto::hex, log::now_ms};

const NAME: &str = "MLS";
/// Players a default (server-hosted) game holds.
const DEFAULT_GAME_MAX_PLAYERS: i32 = 24;

/// How far above its briefing room the room's co-op twin's world id is.
const COOP_ROOM_OFFSET: i32 = 0x1000;

/// How many briefing rooms get a co-op twin.
const COOP_ROOMS: usize = 4;

/// SOCOM: Combined Assault's default games: a name, the game level (its
/// game type table id: the medleys are 100..=106, and a level its table
/// lacks, or a co-op one, keeps the game out of a multiplayer room's list),
/// and the stats its WorldReport carries: `[49 00 00 7F 00][last:1][00 00]`
/// then `[id:1][0B 06 7F 07 00 00 00]` per map. A medley's maps are the first
/// 15 of its mode in the console's table order; Suppression's matches a game
/// made in the console byte for byte.
const CA_DEFAULT_GAMES: &[(&str, i32, &str)] = &[
    (
        "Suppression Medley",
        100,
        "4900007F000E0000640B067F070000006B0B067F07000000710B067F07000000720B067F07000000\
         760B067F07000000770B067F070000007D0B067F070000007E0B067F07000000830B067F07000000\
         840B067F07000000870B067F07000000880B067F070000008D0B067F07000000700B067F07000000\
         920B067F07",
    ),
    (
        "Breach Medley",
        104,
        "4900007F00060000680B067F07000000780B067F07000000850B067F07000000890B067F07000000\
         8E0B067F070000009E0B067F07000000970B067F07",
    ),
    (
        "Control Medley",
        106,
        "4900007F000A00006A0B067F070000006C0B067F07000000730B067F07000000790B067F07000000\
         810B067F070000008A0B067F070000008F0B067F07000000940B067F070000009F0B067F07000000\
         980B067F07000000A30B067F07",
    ),
    (
        "Convoy Medley",
        105,
        "4900007F00030000690B067F070000006D0B067F07000000740B067F07000000800B067F07",
    ),
    (
        "Demolition Medley",
        103,
        "4900007F00080000670B067F070000006E0B067F07000000750B067F070000007A0B067F07000000\
         8B0B067F07000000950B067F07000000A00B067F07000000990B067F07000000A40B067F07",
    ),
    (
        "Extraction Medley",
        101,
        "4900007F00070000650B067F070000007C0B067F07000000820B067F07000000860B067F07000000\
         8C0B067F07000000910B067F07000000900B067F07000000A50B067F07",
    ),
    (
        "Escort Medley",
        102,
        "4900007F00040000660B067F070000006F0B067F070000009A0B067F070000007B0B067F07000000\
         A80B067F07",
    ),
];
/// A player-made game whose DME world is gone is dropped after this.
const ORPHAN_GAME_GRACE: Duration = Duration::from_secs(60);
const RETAIL_LOBBY_VERSION: &str = "Medius Lobby Server Version 1.52.0019";
/// `[message ID:21][session key:17][pad:2]`: where most request bodies start.
const SESSION_BODY: usize = width::MESSAGE_ID + width::SESSION_KEY + 2;
/// `[message ID:21][pad:3]`.
const PAD3_BODY: usize = width::MESSAGE_ID + 3;

/// A connection, as chat and presence see it.
struct Lobbyist {
    peer: Arc<Peer>,
    app_id: i32,
    account_id: Option<i32>,
    world_id: Option<i32>,
    /// Whether this connection counts in the account's presence.
    present: bool,
    /// SOCOM: Combined Assault's friend and clan-member subscriptions on
    /// this connection, see [`presence`].
    subscriptions: Vec<presence::Subscription>,
}

/// A host's WorldReport0 about its game.
#[derive(Debug, Clone)]
struct WorldReport {
    player_count: i32,
    game_name: String,
    game_stats: Vec<u8>,
    min_players: i32,
    max_players: i32,
    game_level: i32,
    player_skill_level: i32,
    rules_set: i32,
    generic: [i32; 3],
    world_status: i32,
}

/// One row of a game list.
#[derive(Debug, Clone)]
struct Entry {
    world_id: i32,
    player_count: i32,
    min_players: i32,
    max_players: i32,
    game_level: i32,
    player_skill_level: i32,
    rules_set: i32,
    generic: [i32; 3],
    security_level: i32,
    world_status: i32,
    host_type: i32,
    name: String,
    stats: Vec<u8>,
}

pub(crate) struct Mls {
    shared: Arc<Shared>,
    /// Logs in early clients, which use one port for login and lobby.
    login: mas::Mas,
    clients: Mutex<HashMap<u64, Lobbyist>>,
    /// Default games' Medius IDs (`room << 8 | 2 + index`) to their DME world.
    default_worlds: Mutex<HashMap<i32, i32>>,
    reports: Mutex<HashMap<i32, WorldReport>>,
    /// Game ID → account → until when it is banned from that game.
    game_bans: Mutex<HashMap<i32, HashMap<i32, Instant>>>,
    /// The debug API's memory reads waiting for their answer.
    peeks: debug::Peeks,
}

/// A little-endian `i32` at `at` (0 past the end).
fn int(body: &[u8], at: usize) -> i32 {
    body.get(at..at + 4).map_or(0, |b| i32::from_le_bytes(b.try_into().expect("4 bytes")))
}

/// A NUL-terminated string at `at`, at most `width` bytes.
fn text(body: &[u8], at: usize, width: usize) -> String {
    let Some(field) = body.get(at..) else { return String::new() };
    let field = &field[..field.len().min(width)];
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// `src` cut or zero-padded to `length`.
fn fixed(src: Option<&[u8]>, length: usize) -> Vec<u8> {
    let mut out = src.map_or_else(Vec::new, <[u8]>::to_vec);
    out.resize(length, 0);
    out
}

impl Mls {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            login: mas::Mas { shared: Arc::clone(&shared) },
            shared,
            clients: Mutex::new(HashMap::new()),
            default_worlds: Mutex::new(HashMap::new()),
            reports: Mutex::new(HashMap::new()),
            game_bans: Mutex::new(HashMap::new()),
            peeks: debug::Peeks::default(),
        }
    }

    fn send(conn: &Conn, kind: u8, w: &mut Writer) {
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, kind, &w.finish());
    }

    fn send_plain(conn: &Conn, kind: u8, w: &mut Writer) {
        conn.peer.send_app_plain(class::MESSAGE_CLASS_LOBBY, kind, &w.finish());
    }

    fn send_status(conn: &Conn, body: &[u8], kind: u8, code: i32) {
        Self::send(conn, kind, &mut mas::status_reply(body, code));
    }

    /// A list reply: one message per row, the last marked; an empty list
    /// is one NoResult row of `size` zero bytes.
    fn send_list<T>(
        conn: &Conn,
        body: &[u8],
        kind: u8,
        rows: &[T],
        size: usize,
        mut row: impl FnMut(&mut Writer, &T),
    ) {
        if rows.is_empty() {
            let mut w = mas::status_reply(body, status::MEDIUS_NO_RESULT);
            w.pad(size).u8(1).pad(3);
            Self::send(conn, kind, &mut w);
            return;
        }
        for (i, item) in rows.iter().enumerate() {
            let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
            row(&mut w, item);
            w.u8(u8::from(i == rows.len() - 1)).pad(3);
            Self::send(conn, kind, &mut w);
        }
    }

    /// Ties the connection to the account MAS logged in and counts it as
    /// present: by the access key the client connected with or, when that
    /// names no session (SOCOM: Combined Assault connects with an empty
    /// one), by the session key a request carries after its message ID.
    fn resolve_account(&self, conn: &mut Conn, body: &[u8]) {
        if conn.state.account_id.is_some() {
            return;
        }
        let mut data = self.shared.store.lock();
        let carried = text(body, width::MESSAGE_ID, width::SESSION_KEY);
        let Some((id, name)) = [conn.state.access_key.as_str(), carried.as_str()]
            .into_iter()
            .filter(|key| !key.is_empty())
            .find_map(|key| data.account_by_session(key))
            .map(|a| (a.account_id, a.account_name.clone()))
        else {
            return;
        };
        conn.state.account_id = Some(id);
        conn.state.account_name = name.clone();
        let world = conn.state.world_id.unwrap_or(0);
        let lobby =
            data.channels.get(&world).map_or_else(|| "Community".to_owned(), |c| c.name.clone());
        let was_online = data.presence.contains_key(&id);
        data.connected(id, world, &lobby);
        drop(data);
        self.with_client(conn, |c| {
            c.account_id = Some(id);
            c.present = true;
        });
        if !was_online {
            self.push_presence(id);
        }
        self.send_lists(conn, None);
        self.shared.log.info(
            NAME,
            format!("client {} is {name:?} (account {id}, world {world:#X})", conn.peer.id),
        );
    }

    /// Runs `f` on this connection's entry, registering it first: SOCOM:
    /// Combined Assault's connections finish their handshake without
    /// [`Handler::on_connect_complete`].
    fn with_client<R>(&self, conn: &Conn, f: impl FnOnce(&mut Lobbyist) -> R) -> R {
        let mut clients = self.clients.lock().expect("client lock");
        let entry = clients.entry(conn.peer.id).or_insert_with(|| Lobbyist {
            peer: Arc::clone(&conn.peer),
            app_id: conn.state.app_id,
            account_id: None,
            world_id: conn.state.world_id,
            present: false,
            subscriptions: Vec::new(),
        });
        f(entry)
    }

    fn is_room_connection(&self, conn: &Conn) -> bool {
        conn.state.world_id.is_some_and(|w| self.shared.store.lock().channels.contains_key(&w))
    }

    /// The briefing rooms, as channels (created on first use).
    fn rooms(&self, app_id: i32) -> Vec<Channel> {
        let mut rooms: Vec<_> =
            self.shared.config.rooms().into_iter().filter(|r| !r.name.trim().is_empty()).collect();
        if rooms.is_empty() {
            rooms = crate::config::retail_rooms();
        }
        let offset = if app_id == early::SOCOM_1 { early::ROOM_OFFSET } else { 0 };
        let mut data = self.shared.store.lock();
        rooms
            .iter()
            .map(|room| {
                let channel = data.channel_or_create(
                    room.world_id + offset,
                    &room.name,
                    app_id,
                    i32::from(room.max_players),
                );
                channel.security_level = room.security_level;
                channel.password.clone_from(&room.password);
                channel.generic_fields[0] = room.generic_field as i32;
                channel.clone()
            })
            .collect()
    }

    /// The rooms a newer (v111) console lists: every briefing room, then a
    /// co-op twin of the first [`COOP_ROOMS`] open to every rank (co-op sees
    /// little play), [`COOP_ROOM_OFFSET`] above it with generic field level 1. SOCOM: Combined Assault puts a room with a non-zero level on
    /// its co-op briefing screen and one with level 0 on the multiplayer one
    /// (EE 0x005CC014); both screens send the same list request. A twin is
    /// named "<room> CO-OP": the console keeps its rooms by name (EE
    /// 0x005CBC28), so a twin of the same name would replace its room.
    fn rooms_v111(&self, app_id: i32) -> Vec<Channel> {
        let rooms = self.rooms(app_id);
        // Rooms open to every rank: the low half of generic field 1 is the
        // rank mask, 0 for the regional rooms.
        let open = rooms.iter().filter(|r| r.generic_fields[0] & 0xFFFF == 0);
        let picks: Vec<&Channel> = if open.clone().next().is_some() {
            open.take(COOP_ROOMS).collect()
        } else {
            rooms.iter().take(COOP_ROOMS).collect()
        };
        let mut data = self.shared.store.lock();
        let coop: Vec<Channel> = picks
            .into_iter()
            .map(|room| {
                let id = room.channel_id + COOP_ROOM_OFFSET;
                let name = format!("{} CO-OP", room.name);
                let channel = data.channel_or_create(id, &name, app_id, room.max_players);
                channel.security_level = room.security_level;
                channel.password.clone_from(&room.password);
                channel.generic_fields = room.generic_fields;
                channel.generic_field_level = 1;
                channel.clone()
            })
            .collect();
        rooms.into_iter().chain(coop).collect()
    }

    fn room_players(&self, room: i32) -> i32 {
        self.shared.store.lock().presence.values().filter(|p| p.lobby_world_id == room).count()
            as i32
    }

    fn default_game_entry(&self, index: usize, room: &Channel, players: i32) -> Option<Entry> {
        let game = self.shared.config.default_games.get(index)?;
        let slot = index as i32 + 2;
        let mut stats = vec![0u8; 256];
        stats[0] = room.channel_id as u8;
        stats[1] = 0x0B;
        stats[2] = 0x05;
        stats[4] = 0x08;
        stats[6] = slot as u8;
        for (i, map) in game.maps.iter().take(4).enumerate() {
            stats[8 + i] = *map as u8;
        }
        Some(Entry {
            world_id: room.channel_id << 8 | slot,
            player_count: players,
            min_players: 2,
            max_players: DEFAULT_GAME_MAX_PLAYERS,
            game_level: game.maps.first().copied().unwrap_or(0),
            player_skill_level: 0,
            rules_set: 1,
            generic: [room.channel_id, 24, 0],
            security_level: 0,
            world_status: 2,
            host_type: 0,
            name: format!("{}$~{}", game.name, room.name),
            stats,
        })
    }

    fn player_game_entry(game: &Game, room: Option<&Channel>, players: i32) -> Entry {
        let name = match room {
            Some(room) if !game.name.contains("$~") => format!("{}$~{}", game.name, room.name),
            _ => game.name.clone(),
        };
        let field1 = if game.generic_fields[0] != 0 {
            game.generic_fields[0]
        } else {
            room.map_or(0, |r| r.channel_id)
        };
        Entry {
            world_id: game.game_id,
            player_count: players,
            min_players: game.min_players,
            max_players: game.max_players,
            game_level: game.game_level,
            player_skill_level: game.player_skill_level,
            rules_set: game.rules_set,
            generic: [field1, game.generic_fields[1], game.generic_fields[2]],
            security_level: i32::from(!game.password.is_empty()),
            world_status: game.status as i32,
            host_type: game.host_type,
            name,
            stats: fixed(Some(&game.stats), 256),
        }
    }

    /// Players connected to default game `medius_id`, if its world lives.
    fn default_world_players(&self, medius_id: i32) -> i32 {
        let defaults = self.default_worlds.lock().expect("default lock");
        let worlds = self.shared.worlds.lock();
        defaults
            .get(&medius_id)
            .filter(|&&world| worlds.alive(world, medius_id))
            .map_or(0, |&world| worlds.connected(world) as i32)
    }
}

impl Handler for Mls {
    fn name(&self) -> &'static str {
        NAME
    }

    fn options(&self) -> Options {
        Options { push_after_complete: true, lobby_cheat_heartbeat: true, ..Options::default() }
    }

    fn on_connect_complete(&self, conn: &mut Conn) {
        self.clients.lock().expect("client lock").insert(
            conn.peer.id,
            Lobbyist {
                peer: Arc::clone(&conn.peer),
                app_id: conn.state.app_id,
                account_id: None,
                world_id: conn.state.world_id,
                present: false,
                subscriptions: Vec::new(),
            },
        );
        self.resolve_account(conn, &[]);
    }

    fn on_session(&self, conn: &mut Conn) {
        if !self.is_room_connection(conn) {
            self.replay_pokes(conn);
        }
        self.inject(conn);
    }

    fn on_cheat_response(&self, conn: &mut Conn, payload: &[u8]) {
        self.peek_answered(conn.peer.id, payload);
    }

    fn on_disconnect(&self, conn: &mut Conn) {
        let entry = self.clients.lock().expect("client lock").remove(&conn.peer.id);
        let mut data = self.shared.store.lock();
        if let Some(account) = conn.state.account_id {
            if let Some(channel) = conn.state.channel_id.and_then(|c| data.channels.get_mut(&c)) {
                channel.players.retain(|&p| p != account);
            }
            if let Some(game) = conn.state.game_id.and_then(|g| data.games.get_mut(&g)) {
                game.players.retain(|&p| p != account);
            }
            if entry.is_some_and(|e| e.present) {
                data.disconnected(account);
                let offline = !data.presence.contains_key(&account);
                drop(data);
                if offline {
                    self.push_presence(account);
                }
            }
        }
    }

    fn on_medius(&self, conn: &mut Conn, message_class: u8, kind: u8, body: &[u8]) {
        if conn.state.early
            && message_class == class::MESSAGE_CLASS_LOBBY
            && mas::is_login_message(kind)
        {
            self.login.on_medius(conn, message_class, kind, body);
            return;
        }
        self.resolve_account(conn, body);
        if message_class == class::MESSAGE_CLASS_LOBBY {
            if self.social(conn, kind, body) {
                return;
            }
            self.lobby(conn, kind, body);
        } else if message_class == class::MESSAGE_CLASS_LOBBY_EXT {
            self.lobby_ext(conn, kind, body);
        } else {
            self.shared
                .log
                .debug(NAME, || format!("unhandled class {message_class} type {kind:#04X}"));
        }
    }
}

impl Mls {
    fn lobby(&self, conn: &mut Conn, kind: u8, body: &[u8]) {
        match kind {
            lobby::SESSION_BEGIN => {
                conn.state.session_key = super::session_key();
                conn.state.status = PlayerStatus::InChatWorld;
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS).string(&conn.state.session_key, 64);
                Self::send_plain(conn, lobby::SESSION_BEGIN_RESPONSE, &mut w);
            }
            lobby::ACCOUNT_LOGOUT => {
                conn.state.status = PlayerStatus::Disconnected;
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS);
                Self::send_plain(conn, lobby::ACCOUNT_LOGOUT_RESPONSE, &mut w);
            }
            lobby::GET_ANNOUNCEMENTS | lobby::GET_ALL_ANNOUNCEMENTS => {
                self.announcements(conn, body);
            }
            lobby::CHANNEL_LIST | lobby::CHANNEL_LIST_EXTRA_INFO0 => {
                self.channel_list(conn, kind, body);
            }
            lobby::JOIN_CHANNEL => self.join_channel(conn, body),
            lobby::GAME_LIST | lobby::GAME_LIST_EXTRA_INFO0 => self.game_list(conn, kind, body),
            lobby::CREATE_GAME_REQUEST0 | lobby::CREATE_GAME1 => self.create_game(conn, kind, body),
            lobby::JOIN_GAME_REQUEST0 | lobby::JOIN_GAME => self.join_game(conn, body),
            lobby::PLAYER_INFO => self.player_info(conn, body),
            lobby::GAME_INFO0 => self.game_info(conn, body),
            lobby::WORLD_REPORT0 => self.world_report(conn, body),
            lobby::PLAYER_REPORT | lobby::UPDATE_USER_STATE => {}
            lobby::END_GAME_REPORT => {
                self.shared
                    .log
                    .info(NAME, format!("EndGameReport from {:?}", conn.state.account_name));
            }
            lobby::TEXT_FILTER => {
                // Every text passes.
                let filtered = text(body, SESSION_BODY + 4, 64);
                let mut w = Writer::new();
                w.bytes(&message_id(body)).string(&filtered, 64).pad(3).i32(status::MEDIUS_SUCCESS);
                Self::send(conn, lobby::TEXT_FILTER_RESPONSE, &mut w);
            }
            lobby::GET_LOCATIONS => {
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS).u8(1).i32(0).string("Default", 64);
                Self::send_plain(conn, lobby::GET_LOCATIONS_RESPONSE, &mut w);
            }
            lobby::PICK_LOCATION => {
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS);
                Self::send_plain(conn, lobby::PICK_LOCATION_RESPONSE, &mut w);
            }
            lobby::VERSION_SERVER => {
                // The community connection takes it as a notification; rooms answer.
                if self.retail_replies(conn) {
                    let mut w = Writer::new();
                    w.bytes(&message_id(body)).string(RETAIL_LOBBY_VERSION, width::VERSION_SERVER);
                    Self::send_plain(conn, lobby::VERSION_SERVER_RESPONSE, &mut w);
                }
            }
            lobby::SET_GAME_LIST_FILTER0 => {
                if self.retail_replies(conn) {
                    Self::send_plain(
                        conn,
                        lobby::SET_GAME_LIST_FILTER_RESPONSE0,
                        &mut mas::status_reply(body, status::MEDIUS_SUCCESS),
                    );
                }
            }
            lobby::CLEAR_GAME_LIST_FILTER0 => {
                if self.retail_replies(conn) {
                    Self::send_status(
                        conn,
                        body,
                        lobby::CLEAR_GAME_LIST_FILTER_RESPONSE,
                        status::MEDIUS_SUCCESS,
                    );
                }
            }
            lobby::ACCOUNT_UPDATE_STATS => self.update_stats(conn, body),
            lobby::UPDATE_LADDER_STATS => self.update_ladder(conn, body),
            lobby::FILE_LIST_FILES => self.file_list(conn, body),
            lobby::FILE_DOWNLOAD => self.file_download(conn, body),
            lobby::POLICY => mas::policy(&self.shared, conn, body),
            lobby::GET_CLAN_MEMBER_LIST => {
                let mut w = mas::status_reply(body, status::MEDIUS_NO_RESULT);
                w.u8(1).pad(3).pad(256);
                Self::send_plain(conn, lobby::GET_CLAN_MEMBER_LIST_RESPONSE, &mut w);
            }
            lobby::FIND_WORLD_BY_NAME => self.find_world(conn, body),
            lobby::GET_TOTAL_USERS | lobby::GET_TOTAL_GAMES | lobby::GET_TOTAL_CHANNELS => {
                self.totals(conn, kind, body);
            }
            lobby::SESSION_END => {
                conn.state.status = PlayerStatus::Disconnected;
                Self::send_status(conn, body, lobby::SESSION_END_RESPONSE, status::MEDIUS_SUCCESS);
            }
            lobby::SET_LOCALIZATION_PARAMS => {
                Self::send_status(
                    conn,
                    body,
                    lobby::SET_LOCALIZATION_PARAMS_RESPONSE,
                    status::MEDIUS_SUCCESS,
                );
            }
            _ => self
                .shared
                .log
                .info(NAME, format!("unhandled lobby message {kind:#04X} ({} bytes)", body.len())),
        }
    }

    fn lobby_ext(&self, conn: &mut Conn, kind: u8, body: &[u8]) {
        match kind {
            lobby_ext::GET_UNIVERSE_EXTRA_INFO => {
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS)
                    .u8(1)
                    .string(&self.shared.config.universe_name, 64)
                    .string("http://localhost/", 128);
                conn.peer.send_app_plain(
                    class::MESSAGE_CLASS_LOBBY_EXT,
                    lobby_ext::UNIVERSE_STATUS_LIST_EXTRA_INFO_RESPONSE,
                    &w.finish(),
                );
            }
            lobby_ext::CHANNEL_LIST_EXTRA_INFO if conn.state.medius_version > 108 => {
                self.channel_list_v111(conn, body);
            }
            lobby_ext::CHANNEL_LIST_EXTRA_INFO => {
                let mut channels: Vec<Channel> = {
                    let data = self.shared.store.lock();
                    data.channels
                        .values()
                        .filter(|c| c.app_id == conn.state.app_id)
                        .cloned()
                        .collect()
                };
                if channels.is_empty() {
                    let id =
                        self.shared.store.lock().create_channel("Lobby", conn.state.app_id, 256);
                    channels =
                        self.shared.store.lock().channels.get(&id).cloned().into_iter().collect();
                }
                channels.sort_by_key(|c| c.channel_id);
                for (i, c) in channels.iter().enumerate() {
                    let mut w = Writer::new();
                    w.i32(status::MEDIUS_SUCCESS)
                        .u8(u8::from(i == channels.len() - 1))
                        .i32(c.channel_id);
                    w.string(&c.name, 64).i32(c.players.len() as i32).i32(c.max_players);
                    w.i32(c.generic_fields[0]).i32(c.generic_fields[1]).i32(c.generic_fields[2]);
                    conn.peer.send_app_plain(
                        class::MESSAGE_CLASS_LOBBY_EXT,
                        lobby_ext::CHANNEL_LIST_EXTRA_INFO,
                        &w.finish(),
                    );
                }
            }
            lobby_ext::GAME_LIST_EXTRA_INFO if conn.state.medius_version > 108 => {
                self.game_list_v111(conn, body);
            }
            // SetLobbyWorldFilter: the 52-byte reply echoes the request's filter.
            0x31 => {
                let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
                let mut filter = body.get(24..).unwrap_or_default().to_vec();
                filter.resize(24, 0);
                w.bytes(&filter);
                conn.peer.send_app(class::MESSAGE_CLASS_LOBBY_EXT, 0x32, &w.finish());
            }
            // SOCOM CA's buddy-update subscription (answered by pushes) and
            // the matching request its client sends before it reconnects.
            presence::SUBSCRIBE => self.subscribe(conn, body),
            0x21 => {}
            lobby_ext::GAME_LIST_EXTRA_INFO | lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE => {
                let games: Vec<Game> =
                    self.shared.store.lock().games(conn.state.app_id).cloned().collect();
                if games.is_empty() {
                    let mut w = Writer::new();
                    w.i32(status::MEDIUS_NO_RESULT).u8(1);
                    conn.peer.send_app_plain(
                        class::MESSAGE_CLASS_LOBBY_EXT,
                        lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE,
                        &w.finish(),
                    );
                }
                for (i, g) in games.iter().enumerate() {
                    let mut w = Writer::new();
                    w.i32(status::MEDIUS_SUCCESS)
                        .u8(u8::from(i == games.len() - 1))
                        .i32(g.game_id)
                        .string(&g.name, 64);
                    w.i32(g.players.len() as i32).i32(g.max_players).i32(g.status as i32);
                    for field in g.generic_fields {
                        w.i32(field);
                    }
                    conn.peer.send_app_plain(
                        class::MESSAGE_CLASS_LOBBY_EXT,
                        lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE,
                        &w.finish(),
                    );
                }
            }
            lobby_ext::CREATE_GAME => self.create_game(conn, kind, body),
            lobby_ext::GENERIC_CHAT_MESSAGE => {
                let message = text(body, 64, 512);
                self.shared.log.info(
                    NAME,
                    format!("generic chat from {:?}: {message}", conn.state.account_name),
                );
            }
            lobby_ext::UTIL_GET_SERVER_VERSION => {
                let mut w = Writer::new();
                w.i32(status::MEDIUS_SUCCESS).string("Ps2Emulator MLS 1.0", 64);
                conn.peer.send_app_plain(
                    class::MESSAGE_CLASS_LOBBY_EXT,
                    lobby_ext::UTIL_GET_SERVER_VERSION_RESPONSE,
                    &w.finish(),
                );
            }
            lobby_ext::WORLD_REPORT => self.world_report_ext(conn, body),
            lobby_ext::DNAS_SIGNATURE_POST => {}
            lobby_ext::VOTE_TO_BAN_PLAYER_REQUEST => {
                self.shared.log.info(
                    NAME,
                    format!("VoteToBanPlayer from {:?}: {}", conn.state.account_name, hex(body)),
                );
            }
            lobby_ext::ADD_TO_BUDDY_LIST_CONFIRMATION => self.buddy_confirmation(conn, body),
            lobby_ext::GET_BUDDY_INVITATIONS => {
                let mut w = mas::status_reply(body, status::MEDIUS_NO_RESULT);
                w.i32(0).string("", width::ACCOUNT_NAME).i32(0).u8(1).pad(3);
                conn.peer.send_app(
                    class::MESSAGE_CLASS_LOBBY_EXT,
                    lobby_ext::GET_BUDDY_INVITATIONS_RESPONSE,
                    &w.finish(),
                );
            }
            kind if super::mas::lobby_ext_info(conn, kind, body) => {}
            _ => self.shared.log.info(NAME, format!("unhandled lobby-ext message {kind:#04X}")),
        }
    }

    /// Whether this connection gets the replies only rooms got on retail
    /// (or every connection, with `communityRetailReplies`).
    fn retail_replies(&self, conn: &Conn) -> bool {
        self.is_room_connection(conn) || self.shared.config.community_retail_replies
    }

    fn announcements(&self, conn: &Conn, body: &[u8]) {
        let config = &self.shared.config;
        let items: Vec<&str> = std::iter::once(config.server_news.as_str())
            .chain(config.announcements.iter().map(String::as_str))
            .collect();
        for (i, item) in items.iter().enumerate() {
            let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
            w.i32(i as i32 + 1).string(item, 1000).u8(u8::from(i == items.len() - 1)).pad(3);
            Self::send(conn, lobby::GET_ANNOUNCEMENTS_RESPONSE, &mut w);
        }
    }

    fn channel_list(&self, conn: &mut Conn, kind: u8, body: &[u8]) {
        conn.state.community_reached = true;
        let extra = kind == lobby::CHANNEL_LIST_EXTRA_INFO0;
        let rooms = self.rooms(conn.state.app_id);
        if conn.state.early {
            self.early_channel_list(conn, body, &rooms);
            return;
        }
        for (i, room) in rooms.iter().enumerate() {
            let last = u8::from(i == rooms.len() - 1);
            let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
            if extra {
                // The 0x70-byte entry SOCOM II's RoomList callback (EE 0x003009B0) reads.
                w.i32(room.channel_id)
                    .u16(self.room_players(room.channel_id) as u16)
                    .u16(room.max_players as u16);
                w.i32(room.security_level)
                    .i32(room.generic_fields[0])
                    .string(&room.name, 64)
                    .u8(last)
                    .pad(3);
                Self::send_plain(conn, lobby::CHANNEL_LIST_EXTRA_INFO_RESPONSE, &mut w);
            } else {
                w.u8(last)
                    .i32(room.channel_id)
                    .string(&room.name, 64)
                    .i32(room.players.len() as i32)
                    .i32(room.max_players);
                Self::send_plain(conn, lobby::CHANNEL_LIST_RESPONSE, &mut w);
            }
        }
    }

    /// ChannelList_ExtraInfo for SOCOM: Combined Assault (lobby ext 0x1F,
    /// `[message ID:21][pad:1][page:2][page size:2]`): one lobby 0xED per
    /// room of [`Self::rooms_v111`], the 132 bytes its callback (EE
    /// 0x005CBBD0) copies: `[...status][world:4][players:2][max:2][security
    /// level:2][pad:2][generic fields:4x4][generic field level:4][0:4]
    /// [name:64][end of list:1][pad:3]`.
    fn channel_list_v111(&self, conn: &mut Conn, body: &[u8]) {
        conn.state.community_reached = true;
        let rooms = self.rooms_v111(conn.state.app_id);
        for (i, room) in rooms.iter().enumerate() {
            let last = u8::from(i == rooms.len() - 1);
            let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
            w.i32(room.channel_id)
                .u16(self.room_players(room.channel_id) as u16)
                .u16(room.max_players as u16)
                .u16(room.security_level as u16)
                .pad(2);
            let [a, b, c] = room.generic_fields;
            w.i32(a).i32(b).i32(c).i32(0);
            w.i32(room.generic_field_level).i32(0);
            w.string(&room.name, 64).u8(last).pad(3);
            Self::send(conn, lobby::CHANNEL_LIST_EXTRA_INFO_RESPONSE, &mut w);
        }
    }

    /// GameList_ExtraInfo for SOCOM: Combined Assault: lobby ext 0x38 per
    /// game, the 420 bytes its callback (EE 0x005CA6E0) reads: `[...status]
    /// [world:4][players:2][min:2][max:2][pad:2][game level:4][skill:4]
    /// [rules:4][generic fields:8x4][security level:4][world status:4][host
    /// type:4][name:64][stats:256][end of list:1][pad:3]`. No games: one
    /// entry with MEDIUS_NO_RESULT, which ends its list.
    fn game_list_v111(&self, conn: &mut Conn, body: &[u8]) {
        let mut games: Vec<Game> =
            self.shared.store.lock().games(conn.state.app_id).cloned().collect();
        games.retain(|game| {
            let alive = game
                .dme_world_id
                .is_some_and(|id| self.shared.worlds.lock().alive(id, game.game_id));
            alive || !self.drop_if_orphaned(game)
        });
        games.extend(self.default_games_v111(conn.state.world_id.unwrap_or(0)));
        let entry = |code: i32, game: Option<&Game>, last: bool| {
            let mut w = mas::status_reply(body, code);
            let g = game.cloned().unwrap_or_default();
            w.i32(g.game_id)
                .u16(g.players.len() as u16)
                .u16(g.min_players as u16)
                .u16(g.max_players as u16)
                .pad(2);
            w.i32(g.game_level).i32(g.player_skill_level).i32(g.rules_set);
            for field in g.generic_fields {
                w.i32(field);
            }
            w.pad(16);
            let security = i32::from(!g.password.is_empty());
            w.i32(security).i32(g.status as i32).i32(g.host_type);
            let mut stats = g.stats.clone();
            stats.resize(256, 0);
            w.string(&g.name, 64).bytes(&stats).u8(u8::from(last)).pad(3);
            w
        };
        if games.is_empty() {
            let mut w = entry(status::MEDIUS_NO_RESULT, None, true);
            conn.peer.send_app(
                class::MESSAGE_CLASS_LOBBY_EXT,
                lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE,
                &w.finish(),
            );
        }
        for (i, g) in games.iter().enumerate() {
            let mut w = entry(status::MEDIUS_SUCCESS, Some(g), i == games.len() - 1);
            conn.peer.send_app(
                class::MESSAGE_CLASS_LOBBY_EXT,
                lobby_ext::GAME_LIST_EXTRA_INFO_RESPONSE,
                &w.finish(),
            );
        }
    }

    /// SOCOM: Combined Assault's default games in briefing room `room`:
    /// world `room << 8 | slot` (slots from 2, as SOCOM II's), named
    /// `Name$~Room` and carrying the map rotation stats its WorldReport
    /// sends for that medley.
    fn default_games_v111(&self, room: i32) -> Vec<Game> {
        let Some(channel) = self.shared.store.lock().channels.get(&room).cloned() else {
            return Vec::new();
        };
        if channel.generic_field_level != 0 {
            // A co-op room: the medleys are multiplayer games.
            return Vec::new();
        }
        CA_DEFAULT_GAMES
            .iter()
            .enumerate()
            .map(|(i, (name, level, stats))| Game {
                game_id: room << 8 | (i as i32 + 2),
                name: format!("{name}$~{}", channel.name),
                app_id: channel.app_id,
                lobby_channel_id: room,
                min_players: 2,
                max_players: 32,
                game_level: *level,
                generic_fields: [room, 1, 0, 0],
                stats: (0..stats.len() / 2)
                    .filter_map(|i| u8::from_str_radix(&stats[2 * i..2 * i + 2], 16).ok())
                    .collect(),
                ..Game::default()
            })
            .collect()
    }

    fn join_channel(&self, conn: &mut Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::MESSAGE_ID);
        let mut session = r.string(width::SESSION_KEY);
        r.skip(2);
        let world = r.i32();
        let password = r.string(width::WORLD_PASSWORD);
        let mut data = self.shared.store.lock();
        let code = match data.channels.get(&world) {
            None => status::MEDIUS_CHANNEL_NOT_FOUND,
            Some(c) if !c.password.is_empty() && password != c.password => {
                status::MEDIUS_INVALID_PASSWORD
            }
            Some(c) if c.players.len() as i32 >= c.max_players => status::MEDIUS_WORLD_IS_FULL,
            Some(_) => status::MEDIUS_SUCCESS,
        };
        let name = data.channels.get(&world).map(|c| c.name.clone()).unwrap_or_default();
        let mut w = mas::status_reply(body, code);
        if code == status::MEDIUS_SUCCESS {
            if let (Some(account), Some(channel)) =
                (conn.state.account_id, data.channels.get_mut(&world))
                && !channel.players.contains(&account)
            {
                channel.players.push(account);
            }
            conn.state.channel_id = Some(world);
            conn.state.status = PlayerStatus::InChatWorld;
            if session.is_empty() {
                session.clone_from(&conn.state.session_key);
            }
            let ip = self.shared.server_ip;
            let config = &self.shared.config;
            net_connection_info(
                &mut w,
                Some((ip, config.mls_port)),
                Some((ip, config.nat_port)),
                world,
                true,
                &session,
                &session,
            );
        } else {
            net_connection_info(&mut w, None, None, 0, false, "", "");
        }
        drop(data);
        self.shared.log.info(
            NAME,
            format!("JoinChannel {world:#X} ({name}) by {:?}: {code}", conn.state.account_name),
        );
        Self::send(conn, lobby::JOIN_CHANNEL_RESPONSE, &mut w);
    }

    /// Removes `game`, whose DME world is gone, once it is older than
    /// [`ORPHAN_GAME_GRACE`] (its host may still be connecting). Returns
    /// whether it was removed.
    fn drop_if_orphaned(&self, game: &Game) -> bool {
        let age = Duration::from_millis(now_ms().saturating_sub(game.created_ms));
        if age <= ORPHAN_GAME_GRACE {
            return false;
        }
        self.shared.store.lock().games.remove(&game.game_id);
        self.shared.log.info(
            NAME,
            format!("game {:#X} {:?} removed (its DME world is gone)", game.game_id, game.name),
        );
        true
    }

    fn game_list(&self, conn: &mut Conn, kind: u8, body: &[u8]) {
        let response = if kind == lobby::GAME_LIST_EXTRA_INFO0 {
            lobby::GAME_LIST_EXTRA_INFO_RESPONSE0
        } else {
            lobby::GAME_LIST_RESPONSE
        };
        let room =
            conn.state.world_id.and_then(|w| self.shared.store.lock().channels.get(&w).cloned());
        let mut entries = Vec::new();
        // The default games are SOCOM II's maps.
        if let Some(room) = room.as_ref().filter(|_| !conn.state.early) {
            for index in 0..self.shared.config.default_games.len() {
                let players = self.default_world_players(room.channel_id << 8 | (index as i32 + 2));
                entries.extend(self.default_game_entry(index, room, players));
            }
        }
        let games: Vec<Game> = self.shared.store.lock().games(conn.state.app_id).cloned().collect();
        for game in games {
            let (alive, players) = {
                let worlds = self.shared.worlds.lock();
                match game.dme_world_id {
                    Some(id) if worlds.alive(id, game.game_id) => {
                        (true, worlds.connected(id) as i32)
                    }
                    _ => (false, game.players.len() as i32),
                }
            };
            if !alive && self.drop_if_orphaned(&game) {
                continue;
            }
            if let Some(room) = &room
                && game.lobby_channel_id != 0
                && game.lobby_channel_id != room.channel_id
            {
                continue;
            }
            entries.push(Self::player_game_entry(&game, room.as_ref(), players));
        }
        if conn.state.early {
            Self::early_game_list(conn, body, &entries);
            return;
        }
        if entries.is_empty() {
            let mut w = mas::status_reply(body, status::MEDIUS_NO_RESULT);
            w.u8(1).pad(3).pad(256);
            Self::send_plain(conn, response, &mut w);
            return;
        }
        for (i, e) in entries.iter().enumerate() {
            // The 0x190-byte GameList_ExtraInfoResponse0 row.
            let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
            w.i32(e.world_id)
                .u16(e.player_count as u16)
                .u16(e.min_players as u16)
                .u16(e.max_players as u16)
                .pad(2);
            w.i32(e.game_level).i32(e.player_skill_level).i32(e.rules_set);
            w.i32(e.generic[0]).i32(e.generic[1]).i32(e.generic[2]);
            w.i32(e.security_level).i32(e.world_status).i32(e.host_type).string(&e.name, 64);
            w.bytes(&fixed(Some(&e.stats), 256)).u8(u8::from(i == entries.len() - 1)).pad(3);
            Self::send_plain(conn, response, &mut w);
        }
    }

    fn create_game(&self, conn: &mut Conn, kind: u8, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(SESSION_BODY);
        let app_id = r.i32();
        let min_players = r.i32();
        let max_players = r.i32();
        let game_level = r.i32();
        let name = r.string(width::GAME_NAME);
        let password = r.string(width::GAME_PASSWORD);
        // An early client has no spectators, and always three generic fields.
        let spectator_password =
            if conn.state.early { String::new() } else { r.string(width::GAME_PASSWORD) };
        let skill = r.i32();
        let rules = r.i32();
        let count = if conn.state.early { 3 } else { (r.remaining() / 4).saturating_sub(2).min(8) };
        let mut generic = [0i32; 8];
        for field in generic.iter_mut().take(count) {
            *field = r.i32();
        }
        let host_type = if r.remaining() >= 4 { r.i32() } else { 0 };
        let room = conn.state.world_id.unwrap_or(0);
        let id = {
            let mut data = self.shared.store.lock();
            let host = conn.state.account_id.unwrap_or(0);
            let id = data.create_game(
                &name,
                conn.state.app_id,
                host,
                &conn.state.account_name,
                max_players,
            );
            let game = data.games.get_mut(&id).expect("just created");
            game.min_players = min_players;
            game.game_level = game_level;
            game.player_skill_level = skill;
            game.rules_set = rules;
            game.password = password;
            game.spectator_password = spectator_password;
            game.generic_fields = [generic[0], generic[1], generic[2], generic[3]];
            game.host_type = host_type;
            game.lobby_channel_id = room;
            game.status = GameStatus::Staging;
            game.stats[0] = room as u8;
            game.stats[6] = 0x7F; // retail player-made games carry index 0x7F
            game.dme_world_id =
                self.shared.worlds.lock().create(id, conn.state.app_id, max_players);
            id
        };
        self.shared.log.info(
            NAME,
            format!(
                "CreateGame ({kind:#04X}) {name:?} by {:?}: app {app_id}, {min_players}-{max_players} players, level {game_level:#X}, room {room:#X} → game {id:#X}",
                conn.state.account_name
            ),
        );
        let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
        w.i32(id);
        Self::send(conn, lobby::CREATE_GAME_RESPONSE, &mut w);
    }

    /// The live DME world of default game `medius_id`, created on demand.
    fn default_world(&self, medius_id: i32, app_id: i32) -> Option<i32> {
        let (room, index) = (medius_id >> 8, (medius_id & 0xFF) as usize);
        if !self.shared.store.lock().channels.contains_key(&room)
            || index < 2
            || index - 2 >= self.shared.config.default_games.len()
        {
            return None;
        }
        let mut defaults = self.default_worlds.lock().expect("default lock");
        let mut worlds = self.shared.worlds.lock();
        if let Some(&world) = defaults.get(&medius_id)
            && worlds.alive(world, medius_id)
        {
            return Some(world);
        }
        let world = worlds.create(medius_id, app_id, DEFAULT_GAME_MAX_PLAYERS)?;
        defaults.insert(medius_id, world);
        // A fresh session of a default room starts with no vote-outs.
        self.game_bans.lock().expect("ban lock").remove(&medius_id);
        Some(world)
    }

    fn join_game(&self, conn: &mut Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::MESSAGE_ID);
        let mut session = r.string(width::SESSION_KEY);
        r.skip(2);
        let world_id = r.i32();
        // An early client only joins to play.
        let join = if conn.state.early { join_type::MEDIUS_JOIN_AS_PLAYER } else { r.i32() };
        let password = r.string(width::GAME_PASSWORD);
        if session.is_empty() {
            session.clone_from(&conn.state.session_key);
        }
        let spectator = matches!(
            join,
            join_type::MEDIUS_JOIN_AS_SPECTATOR | join_type::MEDIUS_JOIN_AS_MASS_SPECTATOR
        );
        let game = self.shared.store.lock().games.get(&world_id).cloned();
        let world = match &game {
            Some(game) => {
                let mut worlds = self.shared.worlds.lock();
                match game.dme_world_id {
                    Some(id) if worlds.alive(id, game.game_id) => Some(id),
                    _ => {
                        let id = worlds.create(game.game_id, game.app_id, game.max_players);
                        drop(worlds);
                        if let Some(stored) = self.shared.store.lock().games.get_mut(&game.game_id)
                        {
                            stored.dme_world_id = id;
                        }
                        id
                    }
                }
            }
            None => self.default_world(world_id, conn.state.app_id),
        };
        let banned = conn.state.account_id.is_some_and(|who| {
            self.game_bans
                .lock()
                .expect("ban lock")
                .get(&world_id)
                .and_then(|bans| bans.get(&who))
                .is_some_and(|until| *until > Instant::now())
        });
        let password_ok = game.as_ref().is_none_or(|g| {
            let required = if spectator { &g.spectator_password } else { &g.password };
            required.is_empty() || *required == password
        });
        let mut code = match world {
            None => status::MEDIUS_GAME_NOT_FOUND,
            Some(_) if banned => status::MEDIUS_PLAYER_BANNED,
            Some(_) if !password_ok => status::MEDIUS_INVALID_PASSWORD,
            Some(_) => status::MEDIUS_SUCCESS,
        };
        let mut slot = None;
        if let (status::MEDIUS_SUCCESS, Some(world)) = (code, world) {
            slot = self.shared.worlds.lock().reserve(
                world,
                &session,
                conn.state.account_id.unwrap_or(0),
                spectator,
            );
            if slot.is_none() {
                code = status::MEDIUS_WORLD_IS_FULL;
            }
        }
        let mut w = mas::status_reply(body, code);
        w.i32(game.as_ref().map_or(0, |g| g.host_type));
        match (slot, world) {
            (Some((_, access_key)), Some(world)) => {
                conn.state.game_id = Some(world_id);
                conn.state.status = PlayerStatus::InGameWorld;
                if let Some(account) = conn.state.account_id {
                    let mut data = self.shared.store.lock();
                    if let Some(game) = data.games.get_mut(&world_id)
                        && !game.players.contains(&account)
                    {
                        game.players.push(account);
                    }
                    let index = (world_id & 0xFF) - 2;
                    let name = game.as_ref().map(|g| g.name.clone()).or_else(|| {
                        usize::try_from(index)
                            .ok()
                            .and_then(|i| self.shared.config.default_games.get(i))
                            .map(|g| g.name.clone())
                    });
                    data.joined_game(account, world_id, &name.unwrap_or_default());
                }
                let ip = self.shared.server_ip;
                let config = &self.shared.config;
                net_connection_info(
                    &mut w,
                    Some((ip, config.dme_port)),
                    Some((ip, config.nat_port)),
                    world,
                    true,
                    &session,
                    &access_key,
                );
            }
            _ => net_connection_info(&mut w, None, None, 0, false, "", ""),
        }
        self.shared.log.info(
            NAME,
            format!(
                "JoinGame {world_id:#X} by {:?}{}: {code}",
                conn.state.account_name,
                if spectator { " as spectator" } else { "" }
            ),
        );
        Self::send(conn, lobby::JOIN_GAME_RESPONSE, &mut w);
    }

    fn player_info(&self, conn: &Conn, body: &[u8]) {
        let retail = self.retail_replies(conn);
        if !conn.state.community_reached && !retail {
            return; // the login batch: no reply
        }
        let mut account_id = int(body, SESSION_BODY);
        if account_id <= 0 {
            account_id = conn.state.account_id.unwrap_or(0);
        }
        let (name, stats) = {
            let data = self.shared.store.lock();
            let account = data.accounts.get(&account_id);
            (
                account.map_or_else(|| conn.state.account_name.clone(), |a| a.account_name.clone()),
                fixed(account.map(|a| a.account_stats.as_slice()), width::ACCOUNT_STATS),
            )
        };
        let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
        if retail {
            w.string(&name, width::ACCOUNT_NAME)
                .i32(conn.state.app_id)
                .i32(player_status::MEDIUS_PLAYER_IN_CHAT_WORLD);
            w.i32(connection::ETHERNET).bytes(&stats);
        } else {
            w.i32(account_id).string(&name, width::ACCOUNT_NAME).pad(width::ACCOUNT_STATS);
            w.i32(player_status::MEDIUS_PLAYER_IN_CHAT_WORLD).i32(connection::ETHERNET).pad(32);
        }
        Self::send_plain(conn, lobby::PLAYER_INFO_RESPONSE, &mut w);
    }

    /// WorldReport as SOCOM: Combined Assault sends it (lobby ext 0x30, 384
    /// bytes): `[world:4][players:4][name:64][stats:256][min:4][max:4]
    /// [game level:4][skill:4][rules:4][generic fields:8x4][world status:4]`.
    /// Its stats hold the map rotation; they are logged when they change, so
    /// a game made in the console gives the bytes for a default game.
    fn world_report_ext(&self, conn: &Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        let world = r.i32();
        let report = WorldReport {
            player_count: r.i32(),
            game_name: r.string(64),
            game_stats: r.bytes(256),
            min_players: r.i32(),
            max_players: r.i32(),
            game_level: r.i32(),
            player_skill_level: r.i32(),
            rules_set: r.i32(),
            generic: [r.i32(), r.i32(), r.i32()],
            world_status: {
                r.skip(5 * 4);
                r.i32()
            },
        };
        let changed = self
            .reports
            .lock()
            .expect("report lock")
            .get(&world)
            .is_none_or(|old| old.game_stats != report.game_stats);
        if changed {
            let used = report.game_stats.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            self.shared.log.info(
                NAME,
                format!(
                    "WorldReport {world:#X} {:?} stats: {}",
                    report.game_name,
                    crate::crypto::hex(&report.game_stats[..used])
                ),
            );
        }
        self.apply_report(conn, world, report);
    }

    fn world_report(&self, conn: &Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::SESSION_KEY + 3);
        let world = r.i32();
        let report = WorldReport {
            player_count: r.i32(),
            game_name: r.string(64),
            game_stats: r.bytes(256),
            min_players: r.i32(),
            max_players: r.i32(),
            game_level: r.i32(),
            player_skill_level: r.i32(),
            rules_set: r.i32(),
            generic: [r.i32(), r.i32(), r.i32()],
            world_status: r.i32(),
        };
        self.apply_report(conn, world, report);
    }

    fn apply_report(&self, conn: &Conn, world: i32, report: WorldReport) {
        if let Some(game) = self.shared.store.lock().games.get_mut(&world) {
            game.name.clone_from(&report.game_name);
            game.stats.clone_from(&report.game_stats);
            game.min_players = report.min_players;
            game.max_players = report.max_players;
            game.game_level = report.game_level;
            game.player_skill_level = report.player_skill_level;
            game.rules_set = report.rules_set;
            game.generic_fields[..3].copy_from_slice(&report.generic);
            game.status = match report.world_status {
                0 => GameStatus::Inactive,
                2 => GameStatus::Active,
                3 => GameStatus::Closed,
                4 => GameStatus::PendingCreation,
                _ => GameStatus::Staging,
            };
        }
        let first =
            self.reports.lock().expect("report lock").insert(world, report.clone()).is_none();
        if first {
            self.shared.log.info(
                NAME,
                format!(
                    "WorldReport {world:#X} {:?}: {} players, status {} (from {:?})",
                    report.game_name,
                    report.player_count,
                    report.world_status,
                    conn.state.account_name
                ),
            );
        }
    }

    fn game_info(&self, conn: &Conn, body: &[u8]) {
        let world = int(body, SESSION_BODY);
        let game = self.shared.store.lock().games.get(&world).cloned();
        let room = self.shared.store.lock().channels.get(&(world >> 8)).cloned();
        let listed = match (&game, &room) {
            (Some(game), _) => {
                let room = self.shared.store.lock().channels.get(&game.lobby_channel_id).cloned();
                Some(Self::player_game_entry(game, room.as_ref(), game.players.len() as i32))
            }
            (None, Some(room)) => {
                let index = (world & 0xFF) - 2;
                usize::try_from(index).ok().and_then(|i| self.default_game_entry(i, room, 0))
            }
            _ => None,
        };
        let (alive, players) = {
            let worlds = self.shared.worlds.lock();
            worlds.serving(world).map_or((false, 0), |w| (true, w.connected() as i32))
        };
        let report = if alive {
            self.reports.lock().expect("report lock").get(&world).cloned()
        } else {
            self.reports.lock().expect("report lock").remove(&world);
            None
        };
        let mut w;
        match (&listed, &report) {
            (None, None) => {
                w = mas::status_reply(body, status::MEDIUS_GAME_NOT_FOUND);
                w.pad(4 * 6 + 256 + 64 + 4 * 6);
            }
            _ => {
                w = mas::status_reply(body, status::MEDIUS_SUCCESS);
                let pick = |from_report: fn(&WorldReport) -> i32, from_list: fn(&Entry) -> i32| {
                    report.as_ref().map(from_report).or(listed.as_ref().map(from_list)).unwrap_or(0)
                };
                w.i32(conn.state.app_id);
                w.i32(pick(|r| r.min_players, |e| e.min_players));
                w.i32(pick(|r| r.max_players, |e| e.max_players));
                w.i32(pick(|r| r.game_level, |e| e.game_level));
                w.i32(pick(|r| r.player_skill_level, |e| e.player_skill_level));
                w.i32(players.max(report.as_ref().map_or(0, |r| r.player_count)));
                let stats = report
                    .as_ref()
                    .map(|r| r.game_stats.clone())
                    .or(listed.as_ref().map(|e| e.stats.clone()));
                w.bytes(&fixed(stats.as_deref(), 256));
                let name = report
                    .as_ref()
                    .map(|r| r.game_name.clone())
                    .or(listed.as_ref().map(|e| e.name.clone()));
                w.string(&name.unwrap_or_default(), 64);
                w.i32(pick(|r| r.rules_set, |e| e.rules_set));
                w.i32(pick(|r| r.generic[0], |e| e.generic[0]));
                w.i32(pick(|r| r.generic[1], |e| e.generic[1]));
                w.i32(pick(|r| r.generic[2], |e| e.generic[2]));
                w.i32(pick(|r| r.world_status, |e| e.world_status));
                w.i32(game.as_ref().map_or(0, |g| g.host_type));
            }
        }
        Self::send(conn, lobby::GAME_INFO_RESPONSE0, &mut w);
    }

    fn update_stats(&self, conn: &Conn, body: &[u8]) {
        let at = width::MESSAGE_ID + width::SESSION_KEY;
        if let (Some(account), Some(stats)) =
            (conn.state.account_id, body.get(at..at + width::ACCOUNT_STATS))
        {
            let mut data = self.shared.store.lock();
            if let Some(a) = data.accounts.get_mut(&account) {
                a.account_stats = stats.to_vec();
                data.mark_dirty();
            }
        }
        Self::send_plain(
            conn,
            lobby::ACCOUNT_UPDATE_STATS_RESPONSE,
            &mut mas::status_reply(body, status::MEDIUS_SUCCESS),
        );
    }

    fn update_ladder(&self, conn: &Conn, body: &[u8]) {
        let (type_at, stats_at) = (width::MESSAGE_ID + 3, width::MESSAGE_ID + 7);
        if let Some(account) = conn.state.account_id
            && body.len() >= stats_at + 4
        {
            let stats: Vec<i32> = body[stats_at..]
                .chunks_exact(4)
                .map(|c| i32::from_le_bytes(c.try_into().expect("4")))
                .collect();
            let mut data = self.shared.store.lock();
            if int(body, type_at) == super::types::ladder::MEDIUS_LADDER_TYPE_CLAN {
                let clan = data.accounts.get(&account).map_or(0, |a| a.clan_id);
                if let Some(clan) = data.clan_mut(clan) {
                    clan.ladder_stats = Some(stats);
                }
            } else if let Some(a) = data.accounts.get_mut(&account) {
                a.ladder_stats = Some(stats);
            }
            data.mark_dirty();
        }
        Self::send_plain(
            conn,
            lobby::UPDATE_LADDER_STATS_RESPONSE,
            &mut mas::status_reply(body, status::MEDIUS_SUCCESS),
        );
    }

    /// FileListFiles: there are no files; the empty list SOCOM II expects.
    fn file_list(&self, conn: &Conn, body: &[u8]) {
        const ID_AT: usize = 152;
        let id = match body.get(ID_AT..ID_AT + width::MESSAGE_ID) {
            Some(id) => id.to_vec(),
            None => {
                // The last string of the request.
                let end = body.iter().rposition(|&b| b != 0).map_or(0, |e| e + 1);
                let start = body[..end].iter().rposition(|&b| b == 0).map_or(0, |s| s + 1);
                fixed(Some(&body[start..end]), width::MESSAGE_ID)
            }
        };
        let mut w = Writer::new();
        w.pad(128 + 16).i32(0).i32(0).i32(0).i32(0).i32(0).u16(0).u16(0).u16(0).u16(0);
        w.i32(status::MEDIUS_SUCCESS).bytes(&id).u8(1).pad(2);
        self.shared.log.info(NAME, format!("FileListFiles {:?}: empty", text(body, 0, 128)));
        Self::send(conn, lobby::FILE_LIST_FILES_RESPONSE, &mut w);
    }

    /// FileDownload: no file is kept, so the one reply ends the transfer
    /// with an error. SOCOM: Combined Assault loads the player's profile
    /// this way on the way into its online community (CLobbyFileIO); its
    /// callback (EE 0x005F0900) reads `[data:464][start:4][size:4]
    /// [packet:4][transfer status:4][callback status:4][message ID:21]
    /// [pad:3]` and takes any status but 0 as the load failing with it.
    fn file_download(&self, conn: &Conn, body: &[u8]) {
        const ID_AT: usize = 172;
        const XFER_ERROR: i32 = 3;
        let id = fixed(body.get(ID_AT..ID_AT + width::MESSAGE_ID), width::MESSAGE_ID);
        let mut w = Writer::new();
        w.pad(464).i32(0).i32(0).i32(0).i32(XFER_ERROR).i32(-1).bytes(&id).pad(3);
        self.shared.log.info(NAME, format!("FileDownload {:?}: no such file", text(body, 0, 128)));
        Self::send(conn, lobby::FILE_DOWNLOAD_RESPONSE, &mut w);
    }

    fn games_in_room(&self, room: i32, app_id: i32) -> i32 {
        let games: Vec<(i32, Option<i32>)> = self
            .shared
            .store
            .lock()
            .games(app_id)
            .filter(|g| g.lobby_channel_id == room)
            .map(|g| (g.game_id, g.dme_world_id))
            .collect();
        let worlds = self.shared.worlds.lock();
        let player_games =
            games.iter().filter(|(id, world)| world.is_some_and(|w| worlds.alive(w, *id))).count();
        let defaults = self.default_worlds.lock().expect("default lock");
        let default_games = defaults
            .iter()
            .filter(|(medius, world)| {
                *medius >> 8 == room
                    && worlds.alive(**world, **medius)
                    && worlds.connected(**world) > 0
            })
            .count();
        (player_games + default_games) as i32
    }

    fn find_world(&self, conn: &Conn, body: &[u8]) {
        let name_at = width::MESSAGE_ID + width::SESSION_KEY;
        let name = text(body, name_at, 64);
        let lobby_search = int(body, name_at + 64 + 2) == 1;
        let found = if lobby_search {
            self.rooms(conn.state.app_id)
                .into_iter()
                .find(|r| r.name.eq_ignore_ascii_case(&name))
                .map(|room| {
                    let players = self.room_players(room.channel_id);
                    let games = self.games_in_room(room.channel_id, conn.state.app_id);
                    (room.channel_id, room.name, 2, players, room.max_players, games)
                })
        } else {
            self.find_game(&name, conn).map(|(id, name, world_status, players, max)| {
                (id, name, world_status, players, max, 0)
            })
        };
        let code = match (&found, lobby_search) {
            (Some(_), _) => status::MEDIUS_SUCCESS,
            (None, true) => status::MEDIUS_CHANNEL_NOT_FOUND,
            (None, false) => status::MEDIUS_GAME_NOT_FOUND,
        };
        let (id, world_name, world_status, players, max, games) = found.unwrap_or_default();
        let mut w = mas::status_reply(body, code);
        let app_name = if code == status::MEDIUS_SUCCESS {
            self.shared.config.application_name.as_str()
        } else {
            ""
        };
        w.i32(if code == status::MEDIUS_SUCCESS { conn.state.app_id } else { 0 })
            .string(app_name, width::APP_NAME)
            .i32(0);
        w.i32(id).string(&world_name, 64).i32(world_status);
        if !conn.state.early {
            w.i32(players).i32(max).i32(games);
        }
        w.u8(1).pad(3);
        self.shared.log.info(
            NAME,
            format!(
                "FindWorldByName {name:?} ({}): {code}",
                if lobby_search { "room" } else { "game" }
            ),
        );
        Self::send(conn, lobby::FIND_WORLD_BY_NAME_RESPONSE, &mut w);
    }

    /// A game by name (without its `$~ROOM` suffix): a player-made game,
    /// else a default game in the named (or the player's own) room.
    fn find_game(&self, name: &str, conn: &Conn) -> Option<(i32, String, i32, i32, i32)> {
        let base = |s: &str| s.split("$~").next().unwrap_or_default().trim().to_owned();
        let wanted = base(name);
        if wanted.is_empty() {
            return None;
        }
        let game = self
            .shared
            .store
            .lock()
            .games(conn.state.app_id)
            .find(|g| base(&g.name).eq_ignore_ascii_case(&wanted))
            .cloned();
        if let Some(g) = game {
            let players =
                g.dme_world_id.map_or(g.players.len(), |w| self.shared.worlds.lock().connected(w))
                    as i32;
            return Some((g.game_id, g.name, g.status as i32, players, g.max_players));
        }
        let room_name =
            name.split_once("$~").map(|(_, room)| room.trim().to_owned()).unwrap_or_default();
        let mut rooms = self.rooms(conn.state.app_id);
        if let Some(here) = conn.state.world_id {
            rooms.sort_by_key(|r| r.channel_id != here);
        }
        for room in rooms {
            if !room_name.is_empty() && !room.name.eq_ignore_ascii_case(&room_name) {
                continue;
            }
            for (i, game) in self.shared.config.default_games.iter().enumerate() {
                if game.name.trim().eq_ignore_ascii_case(&wanted) {
                    let id = room.channel_id << 8 | (i as i32 + 2);
                    let players = self.default_world_players(id);
                    return Some((
                        id,
                        format!("{}$~{}", game.name, room.name),
                        2,
                        players,
                        DEFAULT_GAME_MAX_PLAYERS,
                    ));
                }
            }
        }
        None
    }

    fn totals(&self, conn: &Conn, kind: u8, body: &[u8]) {
        let (response, total) = match kind {
            lobby::GET_TOTAL_GAMES => {
                let worlds = self.shared.worlds.lock();
                let n = worlds
                    .worlds
                    .values()
                    .filter(|w| w.app_id == conn.state.app_id && w.connected() > 0)
                    .count();
                (lobby::GET_TOTAL_GAMES_RESPONSE, n as i32)
            }
            lobby::GET_TOTAL_CHANNELS => {
                (lobby::GET_TOTAL_CHANNELS_RESPONSE, self.rooms(conn.state.app_id).len() as i32)
            }
            _ => (lobby::GET_TOTAL_USERS_RESPONSE, self.shared.store.lock().presence.len() as i32),
        };
        let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
        w.i32(total);
        Self::send(conn, response, &mut w);
    }

    /// Replays the captured online-code poke stream (`[len:4][poke]...`).
    fn replay_pokes(&self, conn: &Conn) {
        let path = self.shared.config.lobby_poke_stream_file.trim();
        if path.is_empty() {
            return;
        }
        let Ok(data) = std::fs::read(path) else {
            self.shared.log.warn(NAME, format!("lobby poke stream {path:?} not found"));
            return;
        };
        let (mut at, mut count) = (0, 0);
        while at + 4 <= data.len() {
            let length = u32::from_le_bytes(data[at..at + 4].try_into().expect("4 bytes")) as usize;
            at += 4;
            if length == 0 || at + length > data.len() {
                break;
            }
            let poke = super::scert::Packet::new(
                super::types::rt::SERVER_MEMORY_POKE,
                data[at..at + length].to_vec(),
            );
            conn.peer.send_raw(&poke);
            at += length;
            count += 1;
        }
        self.shared.log.info(NAME, format!("replayed {count} memory pokes from {path:?}"));
    }

    /// Sends the configured binaries as SERVER_MEMORY_POKEs, with a `J`
    /// hook where asked.
    fn inject(&self, conn: &Conn) {
        for injection in self.shared.config.injections.iter().filter(|i| i.enabled) {
            let label = if injection.name.is_empty() {
                injection.file.as_str()
            } else {
                injection.name.as_str()
            };
            let Some(load) = base::parse_address(&injection.load_address) else {
                self.shared.log.warn(NAME, format!("injection {label:?}: bad load address"));
                continue;
            };
            let Ok(blob) = std::fs::read(Path::new(injection.file.trim())) else {
                self.shared
                    .log
                    .warn(NAME, format!("injection {label:?}: cannot read {:?}", injection.file));
                continue;
            };
            let chunk = injection.chunk_size.clamp(1, 1024);
            for (i, part) in blob.chunks(chunk).enumerate() {
                conn.peer.send_raw(&base::poke(load + (i * chunk) as u32, part));
            }
            if let Some(hook) = base::parse_address(&injection.hook_address) {
                let target = base::parse_address(&injection.entry_point).unwrap_or(load);
                let jump = 0x0800_0000 | ((target >> 2) & 0x03FF_FFFF);
                conn.peer.send_raw(&base::poke(hook, &jump.to_le_bytes()));
            }
            self.shared
                .log
                .info(NAME, format!("injected {label:?}: {} bytes at {load:#010X}", blob.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socom_ca_default_games_are_whole_map_entries() {
        for (name, level, stats) in CA_DEFAULT_GAMES {
            assert!((100..=106).contains(level), "{name}");
            assert!(stats.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
            // An 8-byte header, then 8-byte map entries (the last may end early).
            assert!(stats.len() / 2 > 8 && stats.len() / 2 <= 256, "{name}");
            assert!(stats.starts_with("4900007F"), "{name}");
        }
    }

    #[test]
    fn fields_read_safely() {
        let body = [1, 0, 0, 0, b'h', b'i', 0, b'x'];
        assert_eq!(int(&body, 0), 1);
        assert_eq!(int(&body, 6), 0, "past the end");
        assert_eq!(text(&body, 4, 10), "hi");
        assert_eq!(text(&body, 7, 10), "x");
        assert_eq!(text(&body, 20, 10), "");
        assert_eq!(fixed(Some(&[1, 2, 3]), 2), [1, 2]);
    }
}
