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
//! The game also asks its community site for its friends' ranks
//! (`rankInfoURI`) once the list has entries; that only works while its
//! browser's HTTP connection is free (see `crate::svo`, the data replies).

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

/// What a pushed entry tells the game.
#[derive(Clone, Copy)]
pub(super) enum Event {
    Online = 3,
    Added = 4,
    Removed = 5,
}

/// A subscription: the slots its updates go to, and which list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Subscription {
    pub(super) slots: u32,
    pub(super) list: List,
}

/// The list a subscription follows: the body's list type (0 friends, 1 a
/// clan's members) and target (the clan ID).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum List {
    Friends,
    Clan(i32),
}

/// The subscription in `body` (lobby ext 0x20 after its class and ID), if
/// it is one: `[length:4][version:1][type:1][request:4][slots:4]` and the
/// subscription itself (EE 0x8673F8 writes it from its slot): `[field
/// mask:4][slot index:4][target:4][0:4][list type:2][kind:1]`.
pub(super) fn subscription(body: &[u8]) -> Option<Subscription> {
    let word = |at: usize| {
        body.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    };
    if body.get(5).copied().unwrap_or(0) == 0 {
        return None;
    }
    let slots = word(10).filter(|&s| s != 0)?;
    let target = word(22).unwrap_or(0) as i32;
    let list = match body.get(30..32).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0) {
        0 => List::Friends,
        1 => List::Clan(target),
        _ => return None,
    };
    Some(Subscription { slots, list })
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
    push_raw(data, slots, event as u8, accounts)
}

/// [`push`] with any event number (the debug API tries others).
pub(super) fn push_raw(data: &Data, slots: u32, event: u8, accounts: &[i32]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(0i32.to_le_bytes());
    body.extend(FIELDS.to_le_bytes());
    body.extend(0u32.to_le_bytes());
    body.extend(1u32.to_le_bytes());
    body.extend(slots.to_le_bytes());
    body.push(event);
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
    /// A subscription: remembers it and pushes its list. It comes before
    /// any request that names the account; then the lists go out once the
    /// account is known ([`Mls::send_lists`]).
    pub(super) fn subscribe(&self, conn: &Conn, body: &[u8]) {
        let Some(subscription) = subscription(body) else { return };
        self.with_client(conn, |c| {
            c.subscriptions.retain(|s| s.list != subscription.list);
            c.subscriptions.push(subscription);
        });
        self.send_lists(conn, Some(subscription.list));
    }

    /// The lists a connection whose account is known subscribed to (all,
    /// or `only` that one): its friends, its clan's members (but itself).
    pub(super) fn send_lists(&self, conn: &Conn, only: Option<List>) {
        let Some(me) = conn.state.account_id else { return };
        let subscriptions = self
            .clients
            .lock()
            .expect("client lock")
            .get(&conn.peer.id)
            .map(|c| c.subscriptions.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|s| only.is_none_or(|l| l == s.list))
            .collect::<Vec<_>>();
        let data = self.shared.store.lock();
        let messages: Vec<Vec<u8>> = subscriptions
            .iter()
            .filter_map(|s| {
                let accounts: Vec<i32> = match s.list {
                    List::Friends => {
                        data.accounts.get(&me).map(|a| a.buddies.clone()).unwrap_or_default()
                    }
                    List::Clan(clan) => {
                        data.clans.get(&clan).map(|c| c.members.clone()).unwrap_or_default()
                    }
                };
                let accounts: Vec<i32> = accounts
                    .into_iter()
                    .filter(|&a| a != me && data.accounts.contains_key(&a))
                    .collect();
                (!accounts.is_empty()).then(|| push(&data, s.slots, Event::Added, &accounts))
            })
            .collect();
        drop(data);
        for message in messages {
            conn.peer.send_app(class::MESSAGE_CLASS_LOBBY_EXT, PUSH, &message);
        }
    }

    /// Pushes `event` about `about` to every subscription `wants` picks
    /// (given the connection's account and the subscription's list).
    fn push_where(&self, event: Event, about: i32, wants: impl Fn(Option<i32>, List) -> bool) {
        let targets: Vec<_> = self
            .clients
            .lock()
            .expect("client lock")
            .values()
            .flat_map(|c| {
                c.subscriptions
                    .iter()
                    .filter(|s| c.account_id != Some(about) && wants(c.account_id, s.list))
                    .map(|s| (std::sync::Arc::clone(&c.peer), s.slots))
                    .collect::<Vec<_>>()
            })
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

    /// Pushes `event` about `about` to `to`'s friends list.
    pub(super) fn push_buddy(&self, to: i32, event: Event, about: i32) {
        self.push_where(event, about, |account, list| account == Some(to) && list == List::Friends);
    }

    /// Pushes `event` about `about` to everyone following clan `clan`.
    pub(super) fn push_clan(&self, clan: i32, event: Event, about: i32) {
        self.push_where(event, about, |_, list| list == List::Clan(clan));
    }

    /// Tells everyone who has `account` as a friend or a clan mate that it
    /// came online or went offline.
    pub(super) fn push_presence(&self, account: i32) {
        let (friends, clans): (Vec<i32>, Vec<i32>) = {
            let data = self.shared.store.lock();
            (
                data.accounts
                    .values()
                    .filter(|a| a.buddies.contains(&account))
                    .map(|a| a.account_id)
                    .collect(),
                data.clans
                    .values()
                    .filter(|c| c.members.contains(&account))
                    .map(|c| c.clan_id)
                    .collect(),
            )
        };
        for friend in friends {
            self.push_buddy(friend, Event::Online, account);
        }
        for clan in clans {
            self.push_clan(clan, Event::Online, account);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_names_its_slots_and_list() {
        // As SOCOM CA sends it after joining a room (lobby ext 0x20).
        let body = [
            0x21, 0, 0, 0, 1, 1, 4, 0, 0, 0, 1, 0, 0, 0, 0x7F, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 3,
        ];
        assert_eq!(subscription(&body), Some(Subscription { slots: 1, list: List::Friends }));
        assert_eq!(subscription(&[0x06, 0, 0, 0, 1, 0]), None, "a push is not one");
        // After creating clan 1: slot 1 (mask 2), target 1, list type 1.
        let body = [
            0x21, 0, 0, 0, 1, 1, 5, 0, 0, 0, 2, 0, 0, 0, 0x7F, 2, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0,
            0, 0, 0, 1, 0, 3,
        ];
        assert_eq!(subscription(&body), Some(Subscription { slots: 2, list: List::Clan(1) }));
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
