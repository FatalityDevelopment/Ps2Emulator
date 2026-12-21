//! DME, the game-world server: a console that joined a game on MLS
//! connects here with the world ID and the access key MLS gave it, takes
//! its reserved slot, and from then on its game traffic
//! (CLIENT_APP_BROADCAST / SINGLE / LIST) is relayed to the world's other
//! players.
//!
//! The v108 connect (from the retail Join_Medley capture): CRYPTKEY_GAME,
//! CRYPTKEY_PEER, CONNECT_ACCEPT_TCP (player ID = slot, player count),
//! CONNECT_COMPLETE (the same count), then the DME server version.

use std::sync::Arc;

use super::{
    base::{Conn, Handler, Options},
    scert::{self, Packet, context},
    types::{class, dme_app, rt},
    world::{Data, recv},
};
use crate::{Shared, crypto::hex};

const NAME: &str = "DME";
/// The retail DME version (hash-verified against Join_Medley).
const RETAIL_VERSION: &str = "1.22.0140";
const VERSION_LENGTH: usize = 16;

pub(crate) struct Dme {
    pub(crate) shared: Arc<Shared>,
}

/// SERVER_CONNECT_NOTIFY (v108): `[index:2][ip:16][public key:64]`.
pub(crate) fn connect_notify(index: u16, ip: &str, public_key: &[u8]) -> Vec<u8> {
    let mut payload = disconnect_notify(index, ip);
    let mut key = public_key[..public_key.len().min(64)].to_vec();
    key.resize(64, 0);
    payload.extend(key);
    payload
}

/// SERVER_DISCONNECT_NOTIFY (v108): `[index:2][ip:16]`, the address as
/// text.
pub(crate) fn disconnect_notify(index: u16, ip: &str) -> Vec<u8> {
    let mut payload = index.to_le_bytes().to_vec();
    let mut ip = ip.as_bytes()[..ip.len().min(15)].to_vec();
    ip.resize(16, 0);
    payload.extend(ip);
    payload
}

/// The notifications for a newer (v > 108) client, which reads a 4-byte
/// ID after the index (SOCOM: Combined Assault's parser, EE 0x849DB0,
/// refuses any other length): `[index:2][id:4][ip:16]`, then the public
/// key (64) for a connect. The ID is the player's index; the game does not
/// use it.
fn newer_notify(v108: &[u8], index: u16) -> Vec<u8> {
    let mut payload = v108[..2].to_vec();
    payload.extend(u32::from(index).to_le_bytes());
    payload.extend(&v108[2..]);
    payload
}

impl Dme {
    /// Tells the world's other joined players about `index` (when player
    /// notifications are on).
    fn notify(&self, data: &Data, world: i32, index: u16, joined: bool) {
        if !self.shared.config.dme_player_notifications {
            return;
        }
        let Some(world) = data.worlds.get(&world) else { return };
        let Some(subject) = world.slots.get(&index) else { return };
        let (kind, payload) = if joined {
            (rt::SERVER_CONNECT_NOTIFY, connect_notify(index, &subject.ip, &subject.public_key))
        } else {
            (rt::SERVER_DISCONNECT_NOTIFY, disconnect_notify(index, &subject.ip))
        };
        for slot in world.slots.values() {
            if slot.index != index
                && slot.joined
                && slot.receives(recv::NOTIFICATION)
                && let Some(peer) = &slot.peer
            {
                let payload = if slot.medius_version > 108 {
                    newer_notify(&payload, index)
                } else {
                    payload.clone()
                };
                peer.send(Packet::new(kind, payload), context::SERVER_SESSION);
            }
        }
    }

    /// Tells a newer (v > 108) joiner about the players already in its
    /// world: SOCOM: Combined Assault waits for them before it goes on
    /// joining (older clients do not need this).
    fn introduce(&self, data: &Data, world: i32, index: u16) {
        if !self.shared.config.dme_player_notifications {
            return;
        }
        let Some(world) = data.worlds.get(&world) else { return };
        let Some(joiner) = world.slots.get(&index) else { return };
        let Some(peer) = joiner.peer.as_ref().filter(|_| joiner.medius_version > 108) else {
            return;
        };
        for slot in world.slots.values().filter(|s| s.index != index && s.joined) {
            let payload =
                newer_notify(&connect_notify(slot.index, &slot.ip, &slot.public_key), slot.index);
            peer.send(Packet::new(rt::SERVER_CONNECT_NOTIFY, payload), context::SERVER_SESSION);
        }
    }
}

impl Handler for Dme {
    fn name(&self) -> &'static str {
        NAME
    }

    fn options(&self) -> Options {
        Options { cryptkey_peer_after_game: true, reject_unbound: true, ..Options::default() }
    }

    /// Binds the connection to the slot its access key reserved.
    fn on_bind(&self, conn: &mut Conn) -> Option<(u16, u16)> {
        let world_id = conn.state.world_id?;
        let mut worlds = self.shared.worlds.lock();
        let Some(world) = worlds.worlds.get_mut(&world_id) else {
            self.shared.log.warn(NAME, format!("client {}: no world {world_id}", conn.peer.id));
            return None;
        };
        let Some(slot) = world.by_access_key(&conn.state.access_key) else {
            self.shared.log.warn(
                NAME,
                format!(
                    "client {}: world {world_id} has no slot for access key {:?}",
                    conn.peer.id, conn.state.access_key
                ),
            );
            return None;
        };
        slot.connected = true;
        slot.medius_version = conn.state.medius_version;
        slot.peer = Some(Arc::clone(&conn.peer));
        slot.ip = conn.peer.ip().to_string();
        if !conn.state.client_key.is_empty() {
            slot.public_key.clone_from(&conn.state.client_key);
        }
        let (index, account) = (slot.index, slot.account_id);
        conn.state.dme_world = Some(world_id);
        conn.state.dme_index = Some(index);
        conn.state.account_id = Some(account);
        // The count includes this player: a count of 1 would tell a joiner
        // it is alone, and it would make itself the host.
        let count = world.connected().max(1) as u16;
        self.shared.log.info(
            NAME,
            format!("account {account} joined world {world_id} (game {:#X}) as player {index}, {count} connected", world.medius_world_id),
        );
        Some((index, count))
    }

    fn on_connect_complete(&self, conn: &mut Conn) {
        let (Some(world), Some(index)) = (conn.state.dme_world, conn.state.dme_index) else {
            return;
        };
        // DMEServerVersion: [class 0][ServerVersion 0][version:16].
        let mut message = vec![class::MESSAGE_CLASS_DME, dme_app::SERVER_VERSION];
        let mut version = RETAIL_VERSION.as_bytes().to_vec();
        version.resize(VERSION_LENGTH, 0);
        message.extend(version);
        conn.peer.send(Packet::new(rt::SERVER_APP, message), context::SERVER_SESSION);
        let mut worlds = self.shared.worlds.lock();
        if let Some(slot) = worlds.worlds.get_mut(&world).and_then(|w| w.slots.get_mut(&index)) {
            slot.joined = true;
        }
        self.notify(&worlds, world, index, true);
        self.introduce(&worlds, world, index);
    }

    fn on_disconnect(&self, conn: &mut Conn) {
        let (Some(world), Some(index)) = (conn.state.dme_world, conn.state.dme_index) else {
            return;
        };
        let mut worlds = self.shared.worlds.lock();
        self.notify(&worlds, world, index, false);
        let destroyed = worlds.release(world, index);
        drop(worlds);
        if destroyed {
            // The lobby stops listing the game with its world.
            self.shared.store.lock().games.retain(|_, game| game.dme_world_id != Some(world));
        }
        if let Some(account) = conn.state.account_id.filter(|&a| a != 0) {
            self.shared.store.lock().left_game(account);
        }
        self.shared.log.info(
            NAME,
            format!(
                "player {index} left world {world}{}",
                if destroyed { "; the world is empty and destroyed" } else { "" }
            ),
        );
    }

    fn on_medius(&self, conn: &mut Conn, message_class: u8, kind: u8, body: &[u8]) {
        // A DME ping (TimeOfSend:4, instance:1, RequestEcho:1, pad:2) is
        // echoed with RequestEcho cleared.
        if message_class == class::MESSAGE_CLASS_DME && kind == dme_app::PING && body.len() >= 6 {
            if body[5] != 0 {
                let mut reply = vec![class::MESSAGE_CLASS_DME, dme_app::PING];
                reply.extend_from_slice(body);
                reply[2 + 5] = 0;
                conn.peer.send(Packet::new(rt::SERVER_APP, reply), context::SERVER_SESSION);
            }
            return;
        }
        self.shared.log.info(
            NAME,
            format!("message class {message_class} type {kind:#04X} ({} bytes)", body.len()),
        );
    }

    fn on_rt(&self, conn: &mut Conn, kind: u8, payload: &[u8]) {
        let (Some(world_id), Some(source)) = (conn.state.dme_world, conn.state.dme_index) else {
            self.shared.log.debug(NAME, || {
                format!("client {}: {kind:02X} before joining a world", conn.peer.id)
            });
            return;
        };
        let mut worlds = self.shared.worlds.lock();
        let Some(world) = worlds.worlds.get_mut(&world_id) else { return };
        match kind {
            rt::CLIENT_APP_BROADCAST => {
                if !world.fakes.is_empty() {
                    world.record_for_fakes(source, None, payload);
                }
                for slot in world
                    .slots
                    .values()
                    .filter(|s| s.index != source && s.joined && s.receives(recv::BROADCAST))
                {
                    slot.forward(source, payload);
                }
            }
            rt::CLIENT_APP_SINGLE if payload.len() >= 2 => {
                let target = u16::from_le_bytes([payload[0], payload[1]]);
                if world.fakes.contains(&target) {
                    world.record_for_fakes(source, Some(target), &payload[2..]);
                } else if let Some(slot) =
                    world.slots.get(&target).filter(|s| s.joined && s.receives(recv::SINGLE))
                {
                    slot.forward(source, &payload[2..]);
                }
            }
            rt::CLIENT_APP_LIST if conn.state.medius_version > 108 => {
                // [mask length:1][mask: bit i = player i], then the data.
                let Some(mask) = scert::app_list_mask(payload) else { return };
                let data = &payload[1 + mask.len()..];
                let targets = (0..mask.len() * 8)
                    .filter(|i| mask[i / 8] & (1 << (i % 8)) != 0)
                    .map(|i| i as u16);
                for target in targets {
                    if world.fakes.contains(&target) {
                        world.record_for_fakes(source, Some(target), data);
                    } else if let Some(slot) =
                        world.slots.get(&target).filter(|s| s.joined && s.receives(recv::LIST))
                    {
                        slot.forward(source, data);
                    }
                }
            }
            rt::CLIENT_APP_LIST if !payload.is_empty() => {
                // [count:1][target:2] * count, then the data.
                let count = usize::from(payload[0]);
                let start = 1 + count * 2;
                if payload.len() < start {
                    return;
                }
                for target in
                    payload[1..start].chunks_exact(2).map(|t| u16::from_le_bytes([t[0], t[1]]))
                {
                    if world.fakes.contains(&target) {
                        world.record_for_fakes(source, Some(target), &payload[start..]);
                    } else if let Some(slot) =
                        world.slots.get(&target).filter(|s| s.joined && s.receives(recv::LIST))
                    {
                        slot.forward(source, &payload[start..]);
                    }
                }
            }
            rt::CLIENT_SET_RECV_FLAG if !payload.is_empty() => {
                if let Some(slot) = world.slots.get_mut(&source) {
                    slot.recv_flag = payload[0];
                }
            }
            rt::CLIENT_FLUSH_ALL | rt::CLIENT_FLUSH_SINGLE | rt::CLIENT_SET_AGG_TIME => {}
            _ => self.shared.log.info(NAME, format!("unhandled RT {kind:02X}: {}", hex(payload))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_clients_get_an_id_after_the_index() {
        let connect = newer_notify(&connect_notify(1, "192.168.0.2", &[7; 64]), 1);
        assert_eq!(connect.len(), 86);
        assert_eq!(&connect[..6], &[1, 0, 1, 0, 0, 0]);
        assert_eq!(&connect[6..17], b"192.168.0.2");
        assert_eq!(newer_notify(&disconnect_notify(1, "192.168.0.2"), 1).len(), 22);
    }
}
