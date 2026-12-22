//! What the debug API (`crate::debug_api`) does through the lobby: list
//! the lobby's connections, read and write a console's EE memory (the
//! RAW_MEMORY cheat query and SERVER_MEMORY_POKE), report who is in which
//! briefing room, put virtual players in rooms and speak in lobby chat as
//! anyone. Ported from Code Designer's `MlsServer.Debug.cs`.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

use tokio::sync::oneshot;

use super::{DEFAULT_GAME_MAX_PLAYERS, Mls, NAME};
use crate::medius::{
    base::{self, Peer},
    io::{Writer, width},
    scert::{Packet, context},
    store::{IN_GAME_WORLD, Presence},
    types::{chat, cheat, class, lobby, rt},
    world::World,
};

/// The most one RAW_MEMORY query reads (Code Designer's scanner cap).
const PEEK_CHUNK: usize = 1024;
/// How long a console has to answer one.
const PEEK_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes per SERVER_MEMORY_POKE.
const POKE_CHUNK: usize = 512;
/// Peek sequence numbers start here, apart from the lobby heartbeat's.
const PEEK_SEQUENCE_BASE: i32 = 0x5000_0000;
/// `RAW_MEMORY` query and answer header: `[type:1][sequence:4][address:4][length:4]`.
const QUERY_HEADER: usize = 13;

/// Where a peek's data goes, by connection and sequence number.
type Waiting = HashMap<(u64, i32), oneshot::Sender<Vec<u8>>>;

/// Memory reads waiting for the console's answer.
#[derive(Default)]
pub(super) struct Peeks {
    next: AtomicI32,
    waiting: Mutex<Waiting>,
}

/// A lobby connection, as the debug API sees it.
struct Client {
    id: u64,
    account_id: Option<i32>,
}

/// The name Code Designer's reports give a player status.
fn status_name(status: i32) -> &'static str {
    match status {
        0 => "MediusPlayerDisconnected",
        1 => "MediusPlayerInAuthWorld",
        2 => "MediusPlayerInChatWorld",
        3 => "MediusPlayerInGameWorld",
        _ => "MediusPlayerStatus?",
    }
}

impl Mls {
    fn debug_clients(&self) -> Vec<Client> {
        let clients = self.clients.lock().expect("client lock");
        let mut list: Vec<Client> =
            clients.values().map(|c| Client { id: c.peer.id, account_id: c.account_id }).collect();
        list.sort_by_key(|c| c.id);
        list
    }

    fn peer(&self, id: u64) -> Result<Arc<Peer>, String> {
        let clients = self.clients.lock().expect("client lock");
        clients.get(&id).map(|c| Arc::clone(&c.peer)).ok_or_else(|| format!("client {id} is gone"))
    }

    /// The lobby connections: `id account address`, one a line.
    pub(crate) fn debug_client_list(&self) -> String {
        let lines: Vec<(u64, Option<i32>, String)> = {
            let clients = self.clients.lock().expect("client lock");
            let mut lines: Vec<_> = clients
                .values()
                .map(|c| (c.peer.id, c.account_id, c.peer.address.to_string()))
                .collect();
            lines.sort_by_key(|l| l.0);
            lines
        };
        if lines.is_empty() {
            return "(no lobby clients)".into();
        }
        let data = self.shared.store.lock();
        lines
            .iter()
            .map(|(id, account, address)| {
                let name = account
                    .and_then(|a| data.accounts.get(&a))
                    .map_or("(not logged in)", |a| a.account_name.as_str());
                format!("{id} {name} {address}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The connection `selector` names: a connection ID, or an account
    /// name. Without one, the only logged-in player. A player has a
    /// connection for the community screen and one for the room it is in;
    /// the newest (the room's) is the one picked.
    pub(crate) fn debug_resolve_client(&self, selector: Option<&str>) -> Result<u64, String> {
        let clients = self.debug_clients();
        let selector = selector.map(str::trim).filter(|s| !s.is_empty());
        let Some(selector) = selector else {
            let logged_in: Vec<&Client> =
                clients.iter().filter(|c| c.account_id.is_some()).collect();
            let mut accounts: Vec<i32> = logged_in.iter().filter_map(|c| c.account_id).collect();
            accounts.sort_unstable();
            accounts.dedup();
            if accounts.len() != 1 {
                return Err(format!(
                    "{} logged-in lobby clients; pass client=<account or connection id>",
                    accounts.len()
                ));
            }
            return Ok(logged_in.last().expect("one account").id);
        };
        if let Some(hit) = clients.iter().find(|c| c.id.to_string() == selector) {
            return Ok(hit.id);
        }
        let account = {
            let data = self.shared.store.lock();
            data.account_by_name(selector).map(|a| a.account_id)
        };
        clients
            .iter()
            .rev()
            .find(|c| account.is_some() && c.account_id == account)
            .map(|c| c.id)
            .ok_or_else(|| format!("no lobby client '{selector}'"))
    }

    /// Reads `length` bytes of the console's EE memory at `address`, in
    /// RAW_MEMORY queries of at most 1 KB.
    pub(crate) async fn debug_peek(
        &self,
        client: u64,
        address: u32,
        length: usize,
    ) -> Result<Vec<u8>, String> {
        let peer = self.peer(client)?;
        let mut result = vec![0; length];
        for offset in (0..length).step_by(PEEK_CHUNK) {
            let n = PEEK_CHUNK.min(length - offset);
            let at = address.wrapping_add(offset as u32);
            let sequence =
                PEEK_SEQUENCE_BASE.wrapping_add(self.peeks.next.fetch_add(1, Ordering::Relaxed));
            let (answer, answered) = oneshot::channel();
            self.peeks.waiting.lock().expect("peek lock").insert((client, sequence), answer);
            let mut query = Writer::new();
            query.u8(cheat::RAW_MEMORY).i32(sequence).u32(at).i32(n as i32);
            peer.send(Packet::new(rt::SERVER_CHEAT_QUERY, query.finish()), context::SERVER_SESSION);
            let reply = tokio::time::timeout(PEEK_TIMEOUT, answered).await;
            self.peeks.waiting.lock().expect("peek lock").remove(&(client, sequence));
            match reply {
                Ok(Ok(data)) => {
                    let n = n.min(data.len());
                    result[offset..offset + n].copy_from_slice(&data[..n]);
                }
                Ok(Err(_)) => return Err(format!("client {client} is gone")),
                Err(_) => {
                    return Err(format!(
                        "no reply for 0x{at:08X}+{n} within {}s",
                        PEEK_TIMEOUT.as_secs()
                    ));
                }
            }
        }
        Ok(result)
    }

    /// A console's cheat-query answer: a debug peek's data when it carries
    /// a waiting sequence number.
    pub(super) fn peek_answered(&self, client: u64, payload: &[u8]) {
        if payload.len() <= QUERY_HEADER || payload[0] != cheat::RAW_MEMORY {
            return;
        }
        let sequence = i32::from_le_bytes(payload[1..5].try_into().expect("4 bytes"));
        let waiter = self.peeks.waiting.lock().expect("peek lock").remove(&(client, sequence));
        if let Some(waiter) = waiter {
            let _ = waiter.send(payload[QUERY_HEADER..].to_vec());
        }
    }

    /// Writes `data` into the console's EE memory at `address` with
    /// SERVER_MEMORY_POKEs of 512 bytes.
    pub(crate) fn debug_poke(&self, client: u64, address: u32, data: &[u8]) -> Result<(), String> {
        let peer = self.peer(client).map_err(|_| "client is gone".to_owned())?;
        for (i, part) in data.chunks(POKE_CHUNK).enumerate() {
            peer.send_raw(&base::poke(address.wrapping_add((i * POKE_CHUNK) as u32), part));
        }
        Ok(())
    }

    /// Any application message to a lobby connection.
    pub(crate) fn debug_app(
        &self,
        client: u64,
        message_class: u8,
        kind: u8,
        body: &[u8],
    ) -> Result<(), String> {
        let peer = self.peer(client).map_err(|_| "client is gone".to_owned())?;
        peer.send_app(message_class, kind, body);
        Ok(())
    }

    /// A friends-list push to `client` (see `presence`): `event` about
    /// `account`, with the connection's subscription slots.
    pub(crate) fn debug_friend_push(
        &self,
        client: u64,
        event: u8,
        account: i32,
    ) -> Result<String, String> {
        let peer = self.peer(client).map_err(|_| "client is gone".to_owned())?;
        let slots = self
            .clients
            .lock()
            .expect("client lock")
            .get(&client)
            .and_then(|c| c.subscriptions.iter().find(|s| s.list == super::presence::List::Friends))
            .map_or(0, |s| s.slots);
        if slots == 0 {
            return Err("that connection has no buddy subscription".into());
        }
        let message =
            super::presence::push_raw(&self.shared.store.lock(), slots, event, &[account]);
        peer.send_app(class::MESSAGE_CLASS_LOBBY_EXT, super::presence::PUSH, &message);
        Ok(format!("event {event} about account {account} pushed (slots {slots:#X})"))
    }

    /// Lobby chat from anyone: a ChatFwdMessage (broadcast) to every lobby
    /// connection in `client`'s world, `client` included. Returns how many
    /// got it.
    pub(crate) fn debug_chat(
        &self,
        client: u64,
        from: &str,
        text: &str,
        from_account: i32,
    ) -> Result<usize, String> {
        let world = {
            let clients = self.clients.lock().expect("client lock");
            clients.get(&client).ok_or_else(|| format!("client {client} is gone"))?.world_id
        };
        let mut w = Writer::new();
        w.pad(width::MESSAGE_ID + 3)
            .i32(from_account)
            .string(from, width::ACCOUNT_NAME)
            .i32(chat::BROADCAST)
            .string(text, width::CHAT_MESSAGE);
        let message = w.finish();
        let clients = self.clients.lock().expect("client lock");
        let mut sent = 0;
        for other in clients.values().filter(|c| c.world_id == world) {
            other.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::CHAT_FWD_MESSAGE, &message);
            sent += 1;
        }
        drop(clients);
        self.shared.log.info(NAME, format!("debug chat from {from:?} to {sent}: {text}"));
        Ok(sent)
    }

    /// The AppId the debug reports use: a connected console's, else the
    /// first allowed one.
    fn debug_app_id(&self) -> i32 {
        let connected =
            self.clients.lock().expect("client lock").values().map(|c| c.app_id).find(|&a| a != 0);
        connected
            .or_else(|| self.shared.config.allowed_app_ids.first().copied())
            .unwrap_or_default()
    }

    /// Each briefing room with the players in it and the games listed
    /// there, then the players on the community screen.
    pub(crate) fn debug_rooms_report(&self) -> String {
        let app_id = self.debug_app_id();
        let rooms = self.rooms(app_id);
        let defaults: Vec<(i32, i32)> = {
            let defaults = self.default_worlds.lock().expect("default lock");
            let mut list: Vec<_> = defaults.iter().map(|(&m, &w)| (m, w)).collect();
            list.sort_unstable();
            list
        };
        let data = self.shared.store.lock();
        let worlds = self.shared.worlds.lock();
        let player = |out: &mut String, account: i32, presence: &Presence| {
            let name = data.accounts.get(&account).map_or("?", |a| a.account_name.as_str());
            let place = if presence.status == IN_GAME_WORLD {
                format!(" in game 0x{:X} '{}'", presence.game_world_id, presence.game_name)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "    {name} (acct {account}) {}{place}{}",
                status_name(presence.status),
                if presence.virtual_player { " [virtual]" } else { "" }
            );
        };
        let by_name = |players: &mut Vec<(i32, &Presence)>| {
            players.sort_by_cached_key(|(account, _)| {
                data.accounts.get(account).map(|a| a.account_name.clone())
            });
        };
        let mut out = String::new();
        for room in &rooms {
            let mut players: Vec<(i32, &Presence)> = data
                .presence
                .iter()
                .filter(|(_, p)| p.lobby_world_id == room.channel_id)
                .map(|(&a, p)| (a, p))
                .collect();
            by_name(&mut players);
            let _ = writeln!(
                out,
                "room 0x{:X} {}: {}/{} players",
                room.channel_id,
                room.name,
                players.len(),
                room.max_players
            );
            for (account, presence) in players {
                player(&mut out, account, presence);
            }
            let mut games: Vec<_> =
                data.games(room.app_id).filter(|g| g.lobby_channel_id == room.channel_id).collect();
            games.sort_by_key(|g| g.game_id);
            for game in games {
                let world = game
                    .dme_world_id
                    .filter(|&w| worlds.alive(w, game.game_id))
                    .and_then(|w| worlds.worlds.get(&w));
                let count = world.map_or(game.players.len(), World::connected);
                let spectators = world.map_or(0, World::spectators);
                let _ = writeln!(
                    out,
                    "    game 0x{:X} '{}' host {}: {count}/{}{}{}{}",
                    game.game_id,
                    game.name,
                    game.host_name,
                    game.max_players,
                    spectating(spectators),
                    if game.password.is_empty() { "" } else { " [password]" },
                    if game.spectator_password.is_empty() { "" } else { " [spectator password]" },
                );
            }
            for &(medius_id, world) in &defaults {
                let Some(world) = worlds.worlds.get(&world).filter(|w| {
                    medius_id >> 8 == room.channel_id
                        && w.medius_world_id == medius_id
                        && w.connected() > 0
                }) else {
                    continue;
                };
                let index = (medius_id & 0xFF) - 2;
                let name = usize::try_from(index)
                    .ok()
                    .and_then(|i| self.shared.config.default_games.get(i))
                    .map_or("?", |g| g.name.as_str());
                let _ = writeln!(
                    out,
                    "    default game 0x{medius_id:X} '{name}': {}/{DEFAULT_GAME_MAX_PLAYERS}{}",
                    world.connected(),
                    spectating(world.spectators())
                );
            }
        }
        let mut community: Vec<(i32, &Presence)> = data
            .presence
            .iter()
            .filter(|(_, p)| rooms.iter().all(|r| r.channel_id != p.lobby_world_id))
            .map(|(&a, p)| (a, p))
            .collect();
        by_name(&mut community);
        let _ = writeln!(out, "community (world 1): {} players", community.len());
        for (account, presence) in community {
            player(&mut out, account, presence);
        }
        out.trim_end().to_owned()
    }

    /// Puts virtual player `name` (an account, created if new) in briefing
    /// room `room` (a world ID or a room name; the first room without one).
    pub(crate) fn debug_virtual_join(
        &self,
        name: &str,
        room: Option<&str>,
    ) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("name= is required".into());
        }
        let rooms = self.rooms(self.debug_app_id());
        let room = room.map(str::trim).filter(|r| !r.is_empty());
        let target = match room {
            None => rooms.first(),
            Some(room) => rooms.iter().find(|r| r.name.eq_ignore_ascii_case(room)).or_else(|| {
                let id = base::parse_address(room)?;
                rooms.iter().find(|r| r.channel_id as u32 == id)
            }),
        };
        let Some(target) = target else {
            let list: Vec<String> =
                rooms.iter().map(|r| format!("0x{:X} {}", r.channel_id, r.name)).collect();
            return Err(format!(
                "no briefing room '{}'; rooms: {}",
                room.unwrap_or_default(),
                list.join(", ")
            ));
        };
        let mut data = self.shared.store.lock();
        let (account, account_name) = match data.account_by_name(name) {
            Some(a) => (a.account_id, a.account_name.clone()),
            None => {
                let a = data.create_account(name, String::new());
                (a.account_id, a.account_name.clone())
            }
        };
        if data.presence.get(&account).is_some_and(|p| !p.virtual_player) {
            return Err(format!("'{account_name}' is a real online player"));
        }
        data.add_virtual(account, target.channel_id, &target.name);
        drop(data);
        // Its friends see it come online (or change rooms).
        self.push_presence(account);
        self.shared.log.info(
            NAME,
            format!(
                "virtual player {account_name:?} (account {account}) placed in room 0x{:X} {}",
                target.channel_id, target.name
            ),
        );
        Ok(format!(
            "'{account_name}' (acct {account}) is now in room 0x{:X} {}",
            target.channel_id, target.name
        ))
    }

    /// Answers virtual player `name`'s open clan invitation as it would:
    /// accepted (it joins the clan, whose roster sees it come in) or
    /// declined.
    pub(crate) fn debug_clan_respond(&self, name: &str, accept: bool) -> Result<String, String> {
        use crate::medius::types::invitation;
        let (account, clan, clan_name) = {
            let mut data = self.shared.store.lock();
            let account = data
                .account_by_name(name.trim())
                .map(|a| a.account_id)
                .ok_or_else(|| format!("no account '{name}'"))?;
            let id = data
                .invitations
                .values()
                .find(|i| {
                    i.account_id == account && i.status == invitation::CLAN_INVITATION_UNDECIDED
                })
                .map(|i| i.invitation_id)
                .ok_or_else(|| format!("'{name}' has no open clan invitation"))?;
            let invitation = data.invitations.get_mut(&id).expect("found");
            invitation.status = if accept { invitation::CLAN_INVITATION_ACCEPT } else { 2 };
            invitation.response_ms = crate::log::now_ms();
            let clan = invitation.clan_id;
            if accept {
                if let Some(c) = data.clan_mut(clan)
                    && !c.members.contains(&account)
                {
                    c.members.push(account);
                }
                if let Some(a) = data.accounts.get_mut(&account) {
                    a.clan_id = clan;
                }
            }
            data.mark_dirty();
            let clan_name = data.clan(clan).map(|c| c.clan_name.clone()).unwrap_or_default();
            (account, clan, clan_name)
        };
        if accept {
            self.push_clan(clan, super::presence::Event::Added, account);
            Ok(format!("'{name}' joined clan {clan} {clan_name}"))
        } else {
            Ok(format!("'{name}' declined clan {clan} {clan_name}"))
        }
    }

    /// Takes virtual player `name` out.
    pub(crate) fn debug_virtual_leave(&self, name: &str) -> Result<String, String> {
        let mut data = self.shared.store.lock();
        let Some((account, account_name)) =
            data.account_by_name(name.trim()).map(|a| (a.account_id, a.account_name.clone()))
        else {
            return Err(format!("no account '{name}'"));
        };
        if !data.remove_virtual(account) {
            return Err(format!("'{account_name}' is not a virtual player"));
        }
        drop(data);
        self.push_presence(account);
        self.shared.log.info(NAME, format!("virtual player {account_name:?} removed"));
        Ok(format!("'{account_name}' left"))
    }
}

fn spectating(count: usize) -> String {
    if count > 0 { format!(" ({count} spectating)") } else { String::new() }
}
