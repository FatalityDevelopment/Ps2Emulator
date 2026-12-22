//! DME game worlds: MLS creates one per game and reserves a slot for each
//! player who joins; the DME server binds a connection to its slot and
//! relays game traffic between the world's players.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use super::{
    base::Peer,
    scert::{Packet, context},
    types::rt,
};

/// Players a world holds at most.
pub(crate) const MAX_CLIENTS: usize = 32;
/// World IDs run 1 to 255.
const MAX_WORLD_ID: i32 = 255;
/// Messages a world keeps for its fake clients (the oldest go first).
const FAKE_INBOX: usize = 500;

/// `RT_RECV_FLAG` bits.
pub(crate) mod recv {
    pub(crate) const BROADCAST: u8 = 0x01;
    pub(crate) const LIST: u8 = 0x02;
    pub(crate) const SINGLE: u8 = 0x04;
    pub(crate) const NOTIFICATION: u8 = 0x08;
}

/// A player's place in a world.
#[derive(Debug)]
pub(crate) struct Slot {
    pub(crate) session_key: String,
    /// What the player presents to the DME to claim this slot.
    pub(crate) access_key: String,
    pub(crate) account_id: i32,
    pub(crate) index: u16,
    pub(crate) spectator: bool,
    pub(crate) connected: bool,
    pub(crate) joined: bool,
    pub(crate) recv_flag: u8,
    pub(crate) medius_version: u16,
    /// The DME connection, once bound.
    pub(crate) peer: Option<Arc<Peer>>,
    pub(crate) public_key: Vec<u8>,
    pub(crate) ip: String,
}

impl Slot {
    /// Whether it takes messages of `flag` (v108 clients take all).
    pub(crate) fn receives(&self, flag: u8) -> bool {
        self.medius_version <= 108 || self.recv_flag & flag != 0
    }

    pub(crate) fn live(&self) -> bool {
        self.connected
    }

    /// Relays `data` from slot `source` as CLIENT_APP_SINGLE
    /// (`[source:2][data]`, the index in the clear).
    pub(crate) fn forward(&self, source: u16, data: &[u8]) {
        let Some(peer) = &self.peer else { return };
        let mut payload = source.to_le_bytes().to_vec();
        payload.extend_from_slice(data);
        peer.send(Packet::new(rt::CLIENT_APP_SINGLE, payload), context::SERVER_SESSION);
    }
}

/// A game world.
#[derive(Debug)]
pub(crate) struct World {
    /// The Medius game ID it serves.
    pub(crate) medius_world_id: i32,
    pub(crate) app_id: i32,
    pub(crate) max_players: usize,
    /// Destroy it when its last player leaves.
    pub(crate) self_destruct: bool,
    pub(crate) slots: HashMap<u16, Slot>,
    /// Slots held by the debug API's fake clients: no connection behind
    /// them, but players see them join and what is sent to them is kept.
    pub(crate) fakes: BTreeSet<u16>,
    /// What real players sent the fake clients, oldest first.
    pub(crate) fake_inbox: VecDeque<FakeMessage>,
}

/// A message a real player sent a fake client (or broadcast while fake
/// clients were in the world).
#[derive(Debug, Clone)]
pub(crate) struct FakeMessage {
    pub(crate) at: SystemTime,
    pub(crate) from: u16,
    /// The fake client's index, or `None` for a broadcast.
    pub(crate) to: Option<u16>,
    pub(crate) payload: Vec<u8>,
}

impl World {
    /// Players connected now.
    pub(crate) fn connected(&self) -> usize {
        self.slots.values().filter(|s| s.live()).count()
    }

    /// Connected players who joined as spectators.
    pub(crate) fn spectators(&self) -> usize {
        self.slots.values().filter(|s| s.live() && s.spectator).count()
    }

    fn free(&self, index: u16) -> bool {
        !self.slots.contains_key(&index) && !self.fakes.contains(&index)
    }

    /// Holds slot `index` (or the first free one) for a fake client.
    pub(crate) fn reserve_fake(&mut self, index: Option<u16>) -> Option<u16> {
        let index = match index {
            Some(index) => Some(index).filter(|&i| usize::from(i) < MAX_CLIENTS && self.free(i)),
            None => (0..self.max_players as u16).find(|&i| self.free(i)),
        }?;
        self.fakes.insert(index);
        Some(index)
    }

    /// Frees fake client `index`; `false` when it is not one.
    pub(crate) fn release_fake(&mut self, index: u16) -> bool {
        self.fakes.remove(&index)
    }

    /// Sends one RT message to every joined player, whatever their
    /// receive flags; returns how many got it.
    pub(crate) fn send_to_joined(&self, kind: u8, payload: &[u8]) -> usize {
        let mut sent = 0;
        for peer in self.slots.values().filter(|s| s.joined).filter_map(|s| s.peer.as_ref()) {
            peer.send(Packet::new(kind, payload.to_vec()), context::SERVER_SESSION);
            sent += 1;
        }
        sent
    }

    /// Relays app data to every joined player but `source`, as if player
    /// `source` sent it; returns how many got it.
    pub(crate) fn forward_from(&self, source: u16, data: &[u8]) -> usize {
        let mut sent = 0;
        for slot in self.slots.values().filter(|s| s.joined && s.index != source) {
            slot.forward(source, data);
            sent += 1;
        }
        sent
    }

    /// Keeps a message real player `from` sent fake client `to` (`None`:
    /// a broadcast).
    pub(crate) fn record_for_fakes(&mut self, from: u16, to: Option<u16>, payload: &[u8]) {
        self.fake_inbox.push_back(FakeMessage {
            at: SystemTime::now(),
            from,
            to,
            payload: payload.to_vec(),
        });
        while self.fake_inbox.len() > FAKE_INBOX {
            self.fake_inbox.pop_front();
        }
    }

    /// The slot holding `access_key`.
    pub(crate) fn by_access_key(&mut self, access_key: &str) -> Option<&mut Slot> {
        self.slots.values_mut().find(|s| s.access_key == access_key)
    }
}

/// Every world.
#[derive(Debug, Default)]
pub(crate) struct Worlds {
    data: Mutex<Data>,
}

#[derive(Debug, Default)]
pub(crate) struct Data {
    pub(crate) worlds: HashMap<i32, World>,
    next: i32,
}

impl Data {
    /// A new world for Medius game `medius_world_id`; `None` when all 255
    /// IDs are taken.
    pub(crate) fn create(
        &mut self,
        medius_world_id: i32,
        app_id: i32,
        max_players: i32,
    ) -> Option<i32> {
        for _ in 0..MAX_WORLD_ID {
            self.next = if self.next >= MAX_WORLD_ID { 1 } else { self.next + 1 };
            let id = self.next;
            if let std::collections::hash_map::Entry::Vacant(e) = self.worlds.entry(id) {
                e.insert(World {
                    medius_world_id,
                    app_id,
                    max_players: (max_players.max(1) as usize).min(MAX_CLIENTS),
                    self_destruct: true,
                    slots: HashMap::new(),
                    fakes: BTreeSet::new(),
                    fake_inbox: VecDeque::new(),
                });
                return Some(id);
            }
        }
        None
    }

    /// The world serving Medius game `medius_world_id`.
    pub(crate) fn serving(&self, medius_world_id: i32) -> Option<&World> {
        self.worlds.values().find(|w| w.medius_world_id == medius_world_id)
    }

    /// Whether world `id` still serves `medius_world_id`.
    pub(crate) fn alive(&self, id: i32, medius_world_id: i32) -> bool {
        self.worlds.get(&id).is_some_and(|w| w.medius_world_id == medius_world_id)
    }

    /// Players connected to world `id`.
    pub(crate) fn connected(&self, id: i32) -> usize {
        self.worlds.get(&id).map_or(0, World::connected)
    }

    /// Reserves a slot in world `id` for a player (or returns theirs, by
    /// session key): its index and access key.
    pub(crate) fn reserve(
        &mut self,
        id: i32,
        session_key: &str,
        account_id: i32,
        spectator: bool,
    ) -> Option<(u16, String)> {
        let world = self.worlds.get_mut(&id)?;
        if let Some(slot) = world.slots.values_mut().find(|s| s.session_key == session_key) {
            slot.spectator = spectator;
            return Some((slot.index, slot.access_key.clone()));
        }
        let index = (0..world.max_players as u16).find(|&i| world.free(i))?;
        let access_key = super::session_key();
        world.slots.insert(
            index,
            Slot {
                session_key: session_key.to_owned(),
                access_key: access_key.clone(),
                account_id,
                index,
                spectator,
                connected: false,
                joined: false,
                // Everything until the client says otherwise (CLIENT_SET_RECV_FLAG):
                // a newer one may need the host's broadcasts before it sets it.
                recv_flag: recv::BROADCAST | recv::SINGLE | recv::LIST,
                medius_version: 108,
                peer: None,
                public_key: vec![0; 64],
                ip: String::new(),
            },
        );
        Some((index, access_key))
    }

    /// Frees slot `index` of world `id`; destroys a self-destructing world
    /// left empty. Returns whether the world was destroyed.
    pub(crate) fn release(&mut self, id: i32, index: u16) -> bool {
        let Some(world) = self.worlds.get_mut(&id) else { return false };
        world.slots.remove(&index);
        if world.self_destruct && world.slots.is_empty() {
            self.worlds.remove(&id);
            return true;
        }
        false
    }
}

impl Worlds {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().expect("world lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_reserved_and_released() {
        let worlds = Worlds::default();
        let mut data = worlds.lock();
        let id = data.create(0x4402, 10683, 2).unwrap();
        let (a, key) = data.reserve(id, "S1", 1, false).unwrap();
        assert_eq!(data.reserve(id, "S1", 1, false).unwrap(), (a, key), "same player, same slot");
        let (b, _) = data.reserve(id, "S2", 2, false).unwrap();
        assert_ne!(a, b);
        assert!(data.reserve(id, "S3", 3, false).is_none(), "full");
        assert!(data.alive(id, 0x4402));
        assert!(!data.release(id, a));
        assert!(data.release(id, b), "the last one out destroys it");
        assert!(!data.alive(id, 0x4402));
    }

    #[test]
    fn fake_clients_hold_slots() {
        let worlds = Worlds::default();
        let mut data = worlds.lock();
        let id = data.create(0x4402, 10683, 3).unwrap();
        let world = data.worlds.get_mut(&id).unwrap();
        assert_eq!(world.reserve_fake(Some(0)), Some(0));
        assert_eq!(world.reserve_fake(Some(0)), None, "taken");
        assert_eq!(world.reserve_fake(Some(MAX_CLIENTS as u16)), None, "out of range");
        assert_eq!(world.reserve_fake(Some(5)), Some(5), "any slot below 32");
        let (real, _) = data.reserve(id, "S1", 1, false).unwrap();
        assert_eq!(real, 1, "players skip fake slots");
        let world = data.worlds.get_mut(&id).unwrap();
        assert_eq!(world.reserve_fake(None), Some(2));
        assert_eq!(world.reserve_fake(None), None, "full");
        assert!(world.release_fake(2));
        assert!(!world.release_fake(1), "a real player");
        for n in 0..FAKE_INBOX + 3 {
            world.record_for_fakes(1, None, &[n as u8]);
        }
        assert_eq!(world.fake_inbox.len(), FAKE_INBOX);
        assert_eq!(world.fake_inbox[0].payload, [3]);
    }
}
