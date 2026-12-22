//! The lobby replies whose layout differs for an early client (SOCOM 1,
//! Medius client library 1.40). It describes every message to its network
//! library field by field (EE 0x003CC248), which is where these come from;
//! the messages not here have v108's layout.

use super::{
    Entry, Mls, SESSION_BODY, int,
    social::{ASCENDING, page},
};
use crate::medius::{
    base::{Conn, message_id},
    io::{Writer, width},
    store::{Account, Channel},
    types::{lobby, player_status, status},
};

/// SOCOM: U.S. Navy SEALs (SCUS-97134).
pub(super) const SOCOM_1: i32 = 10274;

/// How far above the configured rooms' world ids SOCOM 1's own copies are,
/// which keeps its players and chat apart from SOCOM II's.
pub(super) const ROOM_OFFSET: i32 = 0x2000;

/// ChannelListResponse after the status: `[world:4][name:64][players:4]`.
fn channel_row(w: &mut Writer, room: &Channel, players: i32) {
    w.i32(room.channel_id).string(&room.name, 64).i32(players);
}

/// GameListResponse after the status: `[world:4][name:64][world status:4]
/// [host type:4][players:4]`.
fn game_row(w: &mut Writer, game: &Entry) {
    w.i32(game.world_id).string(&game.name, width::GAME_NAME);
    w.i32(game.world_status).i32(game.host_type).i32(game.player_count);
}

/// The digits at `from..=to` of a player's stats. SOCOM 1 keeps them as
/// text, `Q<rating:10 digits>...` (EE 0x003459A0), and has the server rank
/// by a range of its bytes; another game's stats have no digits there.
fn rating(account: &Account, from: i32, to: i32) -> Option<&[u8]> {
    let (from, to) = (usize::try_from(from).ok()?, usize::try_from(to).ok()?);
    let digits = account.account_stats.get(from..=to)?;
    digits.iter().all(u8::is_ascii_digit).then_some(digits)
}

/// The accounts with a rating, best first unless `order` is ascending.
fn ranked<'a>(
    accounts: impl Iterator<Item = &'a Account>,
    from: i32,
    to: i32,
    order: i32,
) -> Vec<&'a Account> {
    let mut rows: Vec<_> = accounts
        .filter(|a| !a.is_banned)
        .filter_map(|a| rating(a, from, to).map(|r| (r, a)))
        .collect();
    rows.sort_by(|(x, a), (y, b)| {
        let by = if order == ASCENDING { x.cmp(y) } else { y.cmp(x) };
        by.then(a.account_id.cmp(&b.account_id))
    });
    rows.into_iter().map(|(_, account)| account).collect()
}

impl Mls {
    /// LadderList (`[from:4][to:4][order:4][start, from 0:4][page size:4]`):
    /// a row per player, `[message ID:21][pad:3][account:4][name:32]
    /// [position, from 0:4][status:4][end of list:1][pad:3]`.
    pub(super) fn early_ladder_list(&self, conn: &Conn, body: &[u8]) {
        let [from, to, order, start, size] =
            [0, 4, 8, 12, 16].map(|at| int(body, SESSION_BODY + at));
        let data = self.shared.store.lock();
        let ranked: Vec<(i32, &Account)> =
            (0..).zip(ranked(data.accounts.values(), from, to, order)).collect();
        let rows = page(&ranked, start.saturating_add(1), size);
        let send = |account: i32, name: &str, position: i32, code: i32, last: bool| {
            let mut w = Writer::new();
            w.bytes(&message_id(body)).pad(3).i32(account).string(name, width::ACCOUNT_NAME);
            w.i32(position).i32(code).u8(u8::from(last)).pad(3);
            Self::send(conn, lobby::LADDER_LIST_RESPONSE, &mut w);
        };
        if rows.is_empty() {
            send(0, "", 0, status::MEDIUS_NO_RESULT, true);
        }
        for (i, (position, a)) in rows.iter().enumerate() {
            let last = i == rows.len() - 1;
            send(a.account_id, &a.account_name, *position, status::MEDIUS_SUCCESS, last);
        }
    }

    /// LadderPosition (`[account:4][from:4][to:4][order:4]`):
    /// `[message ID:21][pad:3][position, from 1:4][status:4]`.
    pub(super) fn early_ladder_position(&self, conn: &Conn, body: &[u8]) {
        let [account, from, to, order] = [0, 4, 8, 12].map(|at| int(body, SESSION_BODY + at));
        let data = self.shared.store.lock();
        let position = ranked(data.accounts.values(), from, to, order)
            .iter()
            .position(|a| a.account_id == account)
            .map(|p| p as i32 + 1);
        drop(data);
        let mut w = Writer::new();
        w.bytes(&message_id(body)).pad(3).i32(position.unwrap_or(0));
        w.i32(position.map_or(status::MEDIUS_NO_RESULT, |_| status::MEDIUS_SUCCESS));
        Self::send(conn, lobby::LADDER_POSITION_RESPONSE, &mut w);
    }

    pub(super) fn early_channel_list(&self, conn: &Conn, body: &[u8], rooms: &[Channel]) {
        Self::send_list(conn, body, lobby::CHANNEL_LIST_RESPONSE, rooms, 72, |w, room| {
            channel_row(w, room, self.room_players(room.channel_id));
        });
    }

    pub(super) fn early_game_list(conn: &Conn, body: &[u8], games: &[Entry]) {
        Self::send_list(conn, body, lobby::GAME_LIST_RESPONSE, games, 80, game_row);
    }

    /// GetBuddyListResponse: `[...status][account:4][name:32][state:4]`.
    pub(super) fn early_buddy_list(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let me = conn.state.account_id.unwrap_or(-1);
        let rows: Vec<&Account> = data
            .accounts
            .get(&me)
            .map(|a| a.buddies.iter().filter_map(|id| data.accounts.get(id)).collect())
            .unwrap_or_default();
        Self::send_list(conn, body, lobby::GET_BUDDY_LIST_RESPONSE, &rows, 40, |w, a| {
            let state = data
                .presence
                .get(&a.account_id)
                .map_or(player_status::MEDIUS_PLAYER_DISCONNECTED, |p| p.status);
            w.i32(a.account_id).string(&a.account_name, width::ACCOUNT_NAME).i32(state);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::medius::mas;

    /// A whole list row, as [`Mls::send_list`] builds it.
    fn row(fill: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut w = mas::status_reply(&[], status::MEDIUS_SUCCESS);
        fill(&mut w);
        w.u8(1).pad(3).finish()
    }

    #[test]
    fn players_rank_by_the_digits_in_their_text_stats() {
        let player = |id: i32, stats: &[u8]| Account {
            account_id: id,
            account_stats: stats.to_vec(),
            ..Account::default()
        };
        let players = [
            player(1, b"Q0000000100jn"),
            player(2, b"Q0000000900jn"),
            player(3, &[7; 256]), // SOCOM II's binary stats
            player(4, b""),
            player(5, b"Q0000000100jn"),
        ];
        let ids = |order| -> Vec<i32> {
            ranked(players.iter(), 1, 10, order).iter().map(|a| a.account_id).collect()
        };
        assert_eq!(ids(1), [2, 1, 5]);
        assert_eq!(ids(ASCENDING), [1, 5, 2]);
        assert!(ranked(players.iter(), -1, 10, 1).is_empty());
        assert!(ranked(players.iter(), 10, 1, 1).is_empty());
    }

    #[test]
    fn a_room_row_is_socom_1s_104_bytes() {
        let room = Channel { channel_id: 0x2044, name: "US EAST".into(), ..Channel::default() };
        let bytes = row(|w| channel_row(w, &room, 3));
        assert_eq!(bytes.len(), 104);
        assert_eq!(&bytes[28..32], &[0x44, 0x20, 0, 0]);
        assert_eq!(&bytes[32..40], b"US EAST\0");
        assert_eq!((bytes[96], bytes[100]), (3, 1));
    }

    #[test]
    fn a_game_row_is_socom_1s_112_bytes() {
        let game = Entry {
            world_id: 9,
            player_count: 2,
            min_players: 1,
            max_players: 16,
            game_level: 1,
            player_skill_level: 0,
            rules_set: 0,
            generic: [0; 3],
            security_level: 0,
            world_status: 1,
            host_type: 0,
            name: "GAME".into(),
            stats: Vec::new(),
        };
        let bytes = row(|w| game_row(w, &game));
        assert_eq!(bytes.len(), 112);
        assert_eq!((bytes[28], bytes[96], bytes[104], bytes[108]), (9, 1, 2, 1));
        assert_eq!(&bytes[32..37], b"GAME\0");
    }
}
