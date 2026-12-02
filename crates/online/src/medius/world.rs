//! DME game worlds: MLS creates one per game and reserves a slot for each
//! player who joins; the DME server binds a connection to its slot and
//! relays game traffic between the world's players.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use super::base::Peer;

/// Players a world holds at most.
pub(crate) const MAX_CLIENTS: usize = 32;
/// World IDs run 1 to 255.
const MAX_WORLD_ID: i32 = 255;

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
}

impl World {
    /// Players connected now.
    pub(crate) fn connected(&self) -> usize {
        self.slots.values().filter(|s| s.live()).count()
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
        let index = (0..world.max_players as u16).find(|i| !world.slots.contains_key(i))?;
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
                recv_flag: recv::SINGLE | recv::LIST,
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
}
