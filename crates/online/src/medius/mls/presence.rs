//! SOCOM: Combined Assault's friends list. The game never asks for a buddy
//! list: its Medius library subscribes to buddy updates with lobby-ext
//! 0x20 and keeps whatever the server pushes back on lobby-ext 0x22 (EE
//! 0x8682C8, registered at 0x8672F0) in the list the FRIENDS screen shows
//! (EE 0x792F80, 184-byte entries, game callback 0x616CE0).
//!
//! Both directions frame a message the same way (EE 0x869738):
//! `[length:4, counting itself][version:1][type:1]`, then for a type of 1
//! or more `[request ID:4][slot mask:4]` and for 2 or more `[status:4]`.
//! A subscription (type 1) carries `[field mask:4][0:4][0:4][0:4][0:2]
//! [kind:1]`; the field mask is 0x27F. A push (type 0, EE 0x868310) carries
//! `[status:4][field mask:4][0:4][flags:4, low bits set][slot mask:4]
//! [event:1][count:1]` and `count` entries, each the fields of the mask in
//! order (EE descriptor table 0x8742F0): account ID, name, connect status,
//! lobby world, lobby name, game world, game name, online (strings as
//! [`counted_string`]). Events the game takes: 4 adds or updates an entry,
//! 5 removes one, 3 is a friend coming online or going offline.
//!
//! NOT ENABLED ([`PUSH_FRIENDS`]): with these pushes the entry lands in the
//! game's list (seen at 0x792F80: account, name, 184 bytes), but a moment
//! later the game crashes (address error at EE 0x5AD300 in its community
//! browser, fn 0x5AD150: the page object at +0xFCCC is NULL), at login and
//! after a room join alike. fn 0x5D2060 walks the friends list and drives
//! the community state (0x7932A0 went to 21). Until that is understood the
//! server records subscriptions and sends nothing.

use super::Mls;
use crate::medius::{
    base::Conn,
    muis::counted_string,
    store::Data,
    types::{class, player_status},
};

/// The lobby-ext ID of a subscription and of the pushes that answer it.
pub(super) const SUBSCRIBE: u8 = 0x20;
pub(super) const PUSH: u8 = 0x22;
/// Every field of an entry: IDs 0 to 6 and 9.
const FIELDS: u32 = 0x27F;
/// Whether friend entries are pushed (see the module notes: off, they
/// crash the game for now).
const PUSH_FRIENDS: bool = false;

/// What a pushed entry tells the game.
#[derive(Clone, Copy)]
pub(super) enum Event {
    Online = 3,
    Added = 4,
    Removed = 5,
}

/// The slot mask a subscription asks updates for (0 if `body` is not one).
pub(super) fn subscription_slots(body: &[u8]) -> u32 {
    let word = |at: usize| {
        body.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    };
    // [length:4][version:1][type:1][request:4][slots:4]
    if body.get(5).copied().unwrap_or(0) == 0 { 0 } else { word(10) }
}

/// One entry: `account` as its friends see it.
fn entry(data: &Data, account: i32) -> Vec<u8> {
    let name = data.accounts.get(&account).map(|a| a.account_name.clone()).unwrap_or_default();
    let presence = data.presence.get(&account);
    let mut out = account.to_le_bytes().to_vec();
    out.extend(counted_string(&name));
    let status = presence.map_or(player_status::MEDIUS_PLAYER_DISCONNECTED, |p| p.status);
    out.extend(status.to_le_bytes());
    out.extend(presence.map_or(0, |p| p.lobby_world_id).to_le_bytes());
    out.extend(counted_string(presence.map_or("", |p| p.lobby_name.as_str())));
    out.extend(presence.map_or(0, |p| p.game_world_id).to_le_bytes());
    out.extend(counted_string(presence.map_or("", |p| p.game_name.as_str())));
    out.push(u8::from(presence.is_some()));
    out
}

/// A push of `event` about `accounts` to the subscription in `slots`.
pub(super) fn push(data: &Data, slots: u32, event: Event, accounts: &[i32]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(0i32.to_le_bytes());
    body.extend(FIELDS.to_le_bytes());
    body.extend(0u32.to_le_bytes());
    body.extend(1u32.to_le_bytes());
    body.extend(slots.to_le_bytes());
    body.push(event as u8);
    body.push(accounts.len().min(255) as u8);
    for &account in accounts.iter().take(255) {
        body.extend(entry(data, account));
    }
    let mut out = ((body.len() + 6) as u32).to_le_bytes().to_vec();
    out.extend([1, 0]);
    out.extend(body);
    out
}

impl Mls {
    /// A subscription: remembers its slots and pushes the friends list. It
    /// comes before any request that names the account; then the list
    /// goes out once the account is known ([`Mls::send_buddy_list`]).
    pub(super) fn subscribe(&self, conn: &Conn, body: &[u8]) {
        let slots = subscription_slots(body);
        if slots == 0 {
            return;
        }
        self.with_client(conn, |c| c.buddy_slots = slots);
        self.send_buddy_list(conn);
    }

    /// The friends list, to a subscribed connection whose account is known.
    pub(super) fn send_buddy_list(&self, conn: &Conn) {
        let Some(me) = conn.state.account_id else { return };
        if !PUSH_FRIENDS {
            return;
        }
        let slots = self
            .clients
            .lock()
            .expect("client lock")
            .get(&conn.peer.id)
            .map_or(0, |c| c.buddy_slots);
        if slots == 0 {
            return;
        }
        let data = self.shared.store.lock();
        let buddies = data.accounts.get(&me).map(|a| a.buddies.clone()).unwrap_or_default();
        let buddies: Vec<i32> =
            buddies.into_iter().filter(|b| data.accounts.contains_key(b)).collect();
        if buddies.is_empty() {
            return;
        }
        let message = push(&data, slots, Event::Added, &buddies);
        drop(data);
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY_EXT, PUSH, &message);
    }

    /// Pushes `event` about `about` to every subscribed connection of `to`.
    pub(super) fn push_buddy(&self, to: i32, event: Event, about: i32) {
        if !PUSH_FRIENDS {
            return;
        }
        let targets: Vec<_> = self
            .clients
            .lock()
            .expect("client lock")
            .values()
            .filter(|c| c.account_id == Some(to) && c.buddy_slots != 0)
            .map(|c| (std::sync::Arc::clone(&c.peer), c.buddy_slots))
            .collect();
        if targets.is_empty() {
            return;
        }
        let data = self.shared.store.lock();
        let messages: Vec<_> = targets
            .into_iter()
            .map(|(peer, slots)| (peer, push(&data, slots, event, &[about])))
            .collect();
        drop(data);
        for (peer, message) in messages {
            peer.send_app(class::MESSAGE_CLASS_LOBBY_EXT, PUSH, &message);
        }
    }

    /// Tells everyone who has `account` as a friend that it came online or
    /// went offline.
    pub(super) fn push_presence(&self, account: i32) {
        let friends: Vec<i32> = {
            let data = self.shared.store.lock();
            data.accounts
                .values()
                .filter(|a| a.buddies.contains(&account))
                .map(|a| a.account_id)
                .collect()
        };
        for friend in friends {
            self.push_buddy(friend, Event::Online, account);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_names_its_slots() {
        // As SOCOM CA sends it after joining a room (lobby ext 0x20).
        let body = [
            0x21, 0, 0, 0, 1, 1, 4, 0, 0, 0, 1, 0, 0, 0, 0x7F, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 3,
        ];
        assert_eq!(subscription_slots(&body), 1);
        assert_eq!(subscription_slots(&[0x06, 0, 0, 0, 1, 0]), 0, "a push is not one");
    }

    #[test]
    fn a_push_frames_its_entries() {
        let mut data = Data::default();
        let id = data.create_account("BOT1", String::new()).account_id;
        let message = push(&data, 1, Event::Added, &[id]);
        assert_eq!(u32::from_le_bytes(message[..4].try_into().unwrap()) as usize, message.len());
        assert_eq!(&message[4..6], &[1, 0], "version 1, type 0 (a push)");
        let body = &message[6..];
        assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), FIELDS);
        assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 1, "slot mask");
        assert_eq!((body[20], body[21]), (4, 1), "event and count");
        let entry = &body[22..];
        assert_eq!(i32::from_le_bytes(entry[..4].try_into().unwrap()), id);
        assert_eq!(&entry[4..10], b"\x05BOT1\0");
        assert_eq!(*entry.last().unwrap(), 0, "offline");
    }
}
