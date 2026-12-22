//! MLS's social side: chat, player lists, friends and ignore lists,
//! ladders, and clans (with invitations and a message board).

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use super::{Mls, PAD3_BODY, SESSION_BODY, fixed, int, presence::Event, text};
use crate::{
    log::now_ms,
    medius::{
        base::Conn,
        io::{Writer, width},
        mas,
        store::{Account, Clan, ClanMessage, Data},
        types::{
            chat, clan_message, clan_status, connection, invitation, ladder, lobby, player_status,
            search, status,
        },
    },
};

/// `[status:4][lobby world:4][game world:4][lobby name:64][game name:64]`.
const ONLINE_STATE: usize = 4 + 4 + 4 + 64 + 64;
const NAME: usize = width::ACCOUNT_NAME;
const STATS: usize = width::ACCOUNT_STATS;
const CLAN_NAME: usize = width::CLAN_NAME;
const CLAN_MESSAGE: usize = width::CLAN_MESSAGE;
/// MediusSortOrder::MEDIUS_ASCENDING.
pub(super) const ASCENDING: i32 = 0;
const DEFAULT_BAN_MINUTES: i32 = 120;

fn online_state(w: &mut Writer, data: &Data, account: i32) {
    match data.presence.get(&account) {
        Some(p) => w
            .i32(p.status)
            .i32(p.lobby_world_id)
            .i32(p.game_world_id)
            .string(&p.lobby_name, 64)
            .string(&p.game_name, 64),
        None => w.i32(player_status::MEDIUS_PLAYER_DISCONNECTED).i32(0).i32(0).pad(128),
    };
}

fn stat(stats: Option<&Vec<i32>>, index: i32) -> i32 {
    stats.and_then(|s| usize::try_from(index).ok().and_then(|i| s.get(i))).copied().unwrap_or(0)
}

/// Rows `start` (1-based) onward, `size` of them (0: all).
pub(super) fn page<T: Clone>(rows: &[T], start: i32, size: i32) -> Vec<T> {
    let skip = usize::try_from(start - 1).unwrap_or(0);
    let take = usize::try_from(size).ok().filter(|&n| n > 0).unwrap_or(usize::MAX);
    rows.iter().skip(skip).take(take).cloned().collect()
}

fn ranked_players(data: &Data, index: i32, order: i32) -> Vec<Account> {
    let mut ranked: Vec<Account> = data
        .accounts
        .values()
        .filter(|a| a.ladder_stats.is_some() && !a.is_banned)
        .cloned()
        .collect();
    ranked.sort_by(|a, b| {
        let (x, y) = (stat(a.ladder_stats.as_ref(), index), stat(b.ladder_stats.as_ref(), index));
        let by = if order == ASCENDING { x.cmp(&y) } else { y.cmp(&x) };
        by.then(a.account_id.cmp(&b.account_id))
    });
    ranked
}

fn ranked_clans(data: &Data, index: i32, order: i32) -> Vec<Clan> {
    let mut ranked: Vec<Clan> = data.clans().cloned().collect();
    ranked.sort_by(|a, b| {
        let (x, y) = (stat(a.ladder_stats.as_ref(), index), stat(b.ladder_stats.as_ref(), index));
        let by = if order == ASCENDING { x.cmp(&y) } else { y.cmp(&x) };
        by.then(a.clan_id.cmp(&b.clan_id))
    });
    ranked
}

fn name_of(data: &Data, account: i32) -> String {
    data.accounts.get(&account).map(|a| a.account_name.clone()).unwrap_or_default()
}

impl Mls {
    /// Handles the social messages; `false` when `kind` is not one.
    pub(super) fn social(&self, conn: &mut Conn, kind: u8, body: &[u8]) -> bool {
        match kind {
            lobby::GET_BUDDY_LIST_EXTRA_INFO => self.buddy_list(conn, body),
            lobby::GET_BUDDY_LIST => self.early_buddy_list(conn, body),
            lobby::ADD_TO_BUDDY_LIST => self.list_change(conn, body, true, true),
            lobby::REMOVE_FROM_BUDDY_LIST => self.list_change(conn, body, true, false),
            lobby::GET_IGNORE_LIST => self.ignore_list(conn, body),
            lobby::ADD_TO_IGNORE_LIST => self.list_change(conn, body, false, true),
            lobby::REMOVE_FROM_IGNORE_LIST => self.list_change(conn, body, false, false),
            lobby::ACCOUNT_GET_ID => self.account_get_id(conn, body),
            lobby::FIND_PLAYER => self.find_player(conn, body),
            lobby::LADDER_LIST => self.early_ladder_list(conn, body),
            lobby::LADDER_POSITION => self.early_ladder_position(conn, body),
            lobby::LADDER_LIST_EXTRA_INFO0 => self.ladder_list(conn, body),
            lobby::LADDER_POSITION_EXTRA_INFO => self.ladder_position(conn, body),
            lobby::CLAN_LADDER_LIST => self.clan_ladder_list(conn, body),
            lobby::CLAN_LADDER_POSITION => self.clan_ladder_position(conn, body),
            lobby::GET_TOTAL_RANKINGS => self.total_rankings(conn, body),
            lobby::GET_MY_CLANS => self.my_clans(conn, body),
            lobby::CREATE_CLAN => self.create_clan(conn, body),
            lobby::DISBAND_CLAN => self.disband_clan(conn, body),
            lobby::GET_CLAN_BY_ID => self.clan_by_id(conn, body),
            lobby::GET_CLAN_BY_NAME => self.clan_by_name(conn, body),
            lobby::TRANSFER_CLAN_LEADERSHIP => self.transfer_leadership(conn, body),
            lobby::REMOVE_PLAYER_FROM_CLAN => self.remove_from_clan(conn, body),
            lobby::ADD_PLAYER_TO_CLAN => self.add_to_clan(conn, body),
            lobby::INVITE_PLAYER_TO_CLAN => self.invite(conn, body, false),
            lobby::INVITE_PLAYER_TO_CLAN_BY_NAME => self.invite(conn, body, true),
            lobby::CHECK_MY_CLAN_INVITATIONS => self.my_invitations(conn, body),
            lobby::RESPOND_TO_CLAN_INVITATION => self.respond_to_invitation(conn, body),
            lobby::REVOKE_CLAN_INVITATION => self.revoke_invitation(conn, body),
            lobby::GET_CLAN_INVITATIONS_SENT => self.invitations_sent(conn, body),
            lobby::GET_CLAN_MEMBER_LIST_EXTRA_INFO => self.clan_members(conn, body),
            lobby::GET_MY_CLAN_MESSAGES => self.clan_messages(conn, body, false),
            lobby::GET_ALL_CLAN_MESSAGES => self.clan_messages(conn, body, true),
            lobby::SEND_CLAN_MESSAGE => self.send_clan_message(conn, body),
            lobby::MODIFY_CLAN_MESSAGE => self.modify_clan_message(conn, body, false),
            lobby::DELETE_CLAN_MESSAGE => self.modify_clan_message(conn, body, true),
            lobby::UPDATE_CLAN_STATS => self.update_clan_stats(conn, body),
            lobby::CHAT_MESSAGE => self.chat(conn, body),
            lobby::CHAT_TOGGLE => {
                Self::send_status(conn, body, lobby::CHAT_TOGGLE_RESPONSE, status::MEDIUS_SUCCESS);
            }
            lobby::LOBBY_WORLD_PLAYER_LIST => self.lobby_players(conn, body),
            lobby::GET_LOBBY_PLAYER_NAMES => self.lobby_names(conn, body, false),
            lobby::GET_LOBBY_PLAYER_NAMES_EXTRA_INFO => self.lobby_names(conn, body, true),
            lobby::GAME_WORLD_PLAYER_LIST => self.game_players(conn, body),
            lobby::CHANNEL_INFO => self.channel_info(conn, body),
            lobby::BAN_PLAYER => self.ban_player(conn, body),
            _ => return false,
        }
        true
    }

    fn me(conn: &Conn) -> i32 {
        conn.state.account_id.unwrap_or(-1)
    }

    fn buddy_list(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let buddies: Vec<i32> =
            data.accounts.get(&Self::me(conn)).map(|a| a.buddies.clone()).unwrap_or_default();
        let rows: Vec<&Account> = buddies.iter().filter_map(|id| data.accounts.get(id)).collect();
        Self::send_list(
            conn,
            body,
            lobby::GET_BUDDY_LIST_EXTRA_INFO_RESPONSE,
            &rows,
            4 + NAME + ONLINE_STATE,
            |w, a| {
                w.i32(a.account_id).string(&a.account_name, NAME);
                online_state(w, &data, a.account_id);
            },
        );
    }

    fn ignore_list(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let ignored: Vec<i32> =
            data.accounts.get(&Self::me(conn)).map(|a| a.ignores.clone()).unwrap_or_default();
        let rows: Vec<&Account> = ignored.iter().filter_map(|id| data.accounts.get(id)).collect();
        Self::send_list(
            conn,
            body,
            lobby::GET_IGNORE_LIST_RESPONSE,
            &rows,
            4 + NAME + 4,
            |w, a| {
                let state = data
                    .presence
                    .get(&a.account_id)
                    .map_or(player_status::MEDIUS_PLAYER_DISCONNECTED, |p| p.status);
                w.i32(a.account_id).string(&a.account_name, NAME).i32(state);
            },
        );
    }

    /// Adds to or removes from the buddy (`buddies`) or ignore list.
    fn list_change(&self, conn: &Conn, body: &[u8], buddies: bool, add: bool) {
        let target = int(body, SESSION_BODY);
        let me = Self::me(conn);
        let code = {
            let mut data = self.shared.store.lock();
            if target == me || !data.accounts.contains_key(&target) {
                status::MEDIUS_ACCOUNT_NOT_FOUND
            } else if let Some(account) = data.accounts.get_mut(&me) {
                let list = if buddies { &mut account.buddies } else { &mut account.ignores };
                list.retain(|&id| id != target);
                if add {
                    list.push(target);
                }
                data.mark_dirty();
                status::MEDIUS_SUCCESS
            } else {
                status::MEDIUS_ACCOUNT_NOT_FOUND
            }
        };
        let reply = match (buddies, add) {
            (true, true) => lobby::ADD_TO_BUDDY_LIST_RESPONSE,
            (true, false) => lobby::REMOVE_FROM_BUDDY_LIST_RESPONSE,
            (false, true) => lobby::ADD_TO_IGNORE_LIST_RESPONSE,
            (false, false) => lobby::REMOVE_FROM_IGNORE_LIST_RESPONSE,
        };
        if buddies && code == status::MEDIUS_SUCCESS {
            let event = if add { Event::Added } else { Event::Removed };
            self.push_buddy(me, event, target);
        }
        let what = if buddies { "buddy" } else { "ignore" };
        self.shared.log.info(
            "MLS",
            format!(
                "{:?}: {} {what} {target}: {code}",
                conn.state.account_name,
                if add { "add" } else { "remove" }
            ),
        );
        Self::send_status(conn, body, reply, code);
    }

    /// AddToBuddyListConfirmation: accepted at once, both ways.
    pub(super) fn buddy_confirmation(&self, conn: &Conn, body: &[u8]) {
        let target = int(body, SESSION_BODY);
        let me = Self::me(conn);
        let (code, name) = {
            let mut data = self.shared.store.lock();
            let name = name_of(&data, target);
            if target == me
                || !data.accounts.contains_key(&target)
                || !data.accounts.contains_key(&me)
            {
                (status::MEDIUS_ACCOUNT_NOT_FOUND, name)
            } else {
                for (owner, other) in [(me, target), (target, me)] {
                    let list = &mut data.accounts.get_mut(&owner).expect("checked").buddies;
                    if !list.contains(&other) {
                        list.push(other);
                    }
                }
                data.mark_dirty();
                (status::MEDIUS_REQUEST_ACCEPTED, name)
            }
        };
        if code == status::MEDIUS_REQUEST_ACCEPTED {
            // Friends both ways at once: both lists show it.
            self.push_buddy(me, Event::Added, target);
            self.push_buddy(target, Event::Added, me);
        }
        let mut w = mas::status_reply(body, code);
        w.i32(if name.is_empty() { 0 } else { target }).string(&name, NAME);
        // SOCOM II's library reads 0x48 bytes; SOCOM: Combined Assault's
        // (Medius 1.11, handler EE 0x86A7C0) ends at the name, 0x40, and a
        // longer reply misaligns everything after it and drops the session.
        // SOCOM 1's is 0x40 too.
        let short = conn.state.medius_version > 108 || conn.state.early;
        let size = if short { 0x40 } else { 0x48 };
        w.pad(size - (width::MESSAGE_ID + 3 + 4 + 4 + NAME));
        Self::send(conn, lobby::ADD_TO_BUDDY_LIST_CONFIRMATION_RESPONSE, &mut w);
    }

    fn account_get_id(&self, conn: &Conn, body: &[u8]) {
        let name = text(body, width::MESSAGE_ID + width::SESSION_KEY, NAME);
        let id = self.shared.store.lock().account_by_name(&name).map(|a| a.account_id);
        let mut w = Writer::new();
        w.bytes(&crate::medius::base::message_id(body)).pad(3).i32(id.unwrap_or(0));
        w.i32(if id.is_some() { status::MEDIUS_SUCCESS } else { status::MEDIUS_ACCOUNT_NOT_FOUND });
        Self::send(conn, lobby::ACCOUNT_GET_ID_RESPONSE, &mut w);
    }

    fn find_player(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let account = if int(body, SESSION_BODY) == search::PLAYER_ACCOUNT_ID {
            data.accounts.get(&int(body, SESSION_BODY + 4))
        } else {
            data.account_by_name(&text(body, SESSION_BODY + 8, width::PLAYER_NAME))
        };
        let code = if account.is_some() {
            status::MEDIUS_SUCCESS
        } else {
            status::MEDIUS_ACCOUNT_NOT_FOUND
        };
        let presence = account.and_then(|a| data.presence.get(&a.account_id));
        let world = presence
            .map_or(0, |p| if p.game_world_id != 0 { p.game_world_id } else { p.lobby_world_id });
        let mut w = mas::status_reply(body, code);
        let app = if account.is_some() { self.shared.config.application_name.as_str() } else { "" };
        w.i32(if account.is_some() { conn.state.app_id } else { 0 })
            .string(app, width::APP_NAME)
            .i32(0)
            .i32(world);
        w.i32(account.map_or(0, |a| a.account_id))
            .string(account.map_or("", |a| &a.account_name), NAME);
        if !conn.state.early {
            w.u8(1).pad(3);
        }
        drop(data);
        Self::send(conn, lobby::FIND_PLAYER_RESPONSE, &mut w);
    }

    fn ladder_list(&self, conn: &Conn, body: &[u8]) {
        let (index, order) = (int(body, PAD3_BODY), int(body, PAD3_BODY + 4));
        let (start, size) = (int(body, PAD3_BODY + 8), int(body, PAD3_BODY + 12));
        let data = self.shared.store.lock();
        let ranked: Vec<(i32, Account)> = ranked_players(&data, index, order)
            .into_iter()
            .enumerate()
            .map(|(i, a)| (i as i32 + 1, a))
            .collect();
        let rows = page(&ranked, start, if size <= 0 { 10 } else { size });
        Self::send_list(
            conn,
            body,
            lobby::LADDER_LIST_EXTRA_INFO_RESPONSE,
            &rows,
            8 + NAME + STATS + ONLINE_STATE,
            |w, (pos, a)| {
                w.i32(*pos).i32(stat(a.ladder_stats.as_ref(), index)).string(&a.account_name, NAME);
                w.bytes(&fixed(Some(&a.account_stats), STATS));
                online_state(w, &data, a.account_id);
            },
        );
    }

    fn ladder_position(&self, conn: &Conn, body: &[u8]) {
        let (account, index, order) =
            (int(body, PAD3_BODY), int(body, PAD3_BODY + 4), int(body, PAD3_BODY + 8));
        let ranked = ranked_players(&self.shared.store.lock(), index, order);
        let position =
            ranked.iter().position(|a| a.account_id == account).map_or(0, |p| p as i32 + 1);
        let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
        w.i32(position).i32(ranked.len() as i32);
        Self::send(conn, lobby::LADDER_POSITION_EXTRA_INFO_RESPONSE, &mut w);
    }

    fn clan_ladder_list(&self, conn: &Conn, body: &[u8]) {
        let (index, order) = (int(body, PAD3_BODY), int(body, PAD3_BODY + 4));
        let (start, size) = (int(body, PAD3_BODY + 8), int(body, PAD3_BODY + 12));
        let ranked: Vec<(i32, Clan)> = ranked_clans(&self.shared.store.lock(), index, order)
            .into_iter()
            .enumerate()
            .map(|(i, c)| (i as i32 + 1, c))
            .collect();
        let rows = page(&ranked, start, if size <= 0 { 10 } else { size });
        let id = crate::medius::base::message_id(body);
        if rows.is_empty() {
            let mut w = Writer::new();
            w.bytes(&id)
                .pad(3)
                .i32(0)
                .string("", CLAN_NAME)
                .i32(0)
                .i32(status::MEDIUS_NO_RESULT)
                .u8(1)
                .pad(3);
            Self::send(conn, lobby::CLAN_LADDER_LIST_RESPONSE, &mut w);
        }
        for (i, (position, clan)) in rows.iter().enumerate() {
            let mut w = Writer::new();
            w.bytes(&id).pad(3).i32(clan.clan_id).string(&clan.clan_name, CLAN_NAME).i32(*position);
            w.i32(status::MEDIUS_SUCCESS).u8(u8::from(i == rows.len() - 1)).pad(3);
            Self::send(conn, lobby::CLAN_LADDER_LIST_RESPONSE, &mut w);
        }
    }

    fn clan_ladder_position(&self, conn: &Conn, body: &[u8]) {
        let (clan, index, order) =
            (int(body, PAD3_BODY), int(body, PAD3_BODY + 4), int(body, PAD3_BODY + 8));
        let data = self.shared.store.lock();
        let ranked = ranked_clans(&data, index, order);
        let position = ranked.iter().position(|c| c.clan_id == clan).map_or(0, |p| p as i32 + 1);
        let code = if data.clan(clan).is_some() {
            status::MEDIUS_SUCCESS
        } else {
            status::MEDIUS_CLAN_NOT_FOUND
        };
        drop(data);
        let mut w = Writer::new();
        w.bytes(&crate::medius::base::message_id(body))
            .pad(3)
            .i32(position)
            .i32(ranked.len() as i32)
            .i32(code);
        Self::send(conn, lobby::CLAN_LADDER_POSITION_RESPONSE, &mut w);
    }

    fn total_rankings(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let total = if int(body, PAD3_BODY) == ladder::MEDIUS_LADDER_TYPE_CLAN {
            ranked_clans(&data, 0, 1).len()
        } else {
            ranked_players(&data, 0, 1).len()
        };
        drop(data);
        let mut w = mas::status_reply(body, status::MEDIUS_SUCCESS);
        w.i32(total as i32);
        Self::send(conn, lobby::GET_TOTAL_RANKINGS_RESPONSE, &mut w);
    }

    /// The clan of the player on `conn`, if any.
    fn my_clan(data: &Data, conn: &Conn) -> Option<i32> {
        let clan = data.accounts.get(&Self::me(conn))?.clan_id;
        data.clan(clan).map(|c| c.clan_id)
    }

    fn my_clans(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let rows: Vec<&Clan> =
            Self::my_clan(&data, conn).and_then(|id| data.clan(id)).into_iter().collect();
        Self::send_list(
            conn,
            body,
            lobby::GET_MY_CLANS_RESPONSE,
            &rows,
            8 + CLAN_NAME + 4 + NAME + STATS + 4,
            |w, c| {
                w.i32(c.clan_id)
                    .i32(c.app_id)
                    .string(&c.clan_name, CLAN_NAME)
                    .i32(c.leader_account_id);
                w.string(&name_of(&data, c.leader_account_id), NAME)
                    .bytes(&fixed(Some(&c.stats), STATS))
                    .i32(c.status);
            },
        );
    }

    fn create_clan(&self, conn: &Conn, body: &[u8]) {
        let app_id = int(body, SESSION_BODY);
        let name = text(body, SESSION_BODY + 4, CLAN_NAME).trim().to_owned();
        let me = Self::me(conn);
        let (code, id) = {
            let mut data = self.shared.store.lock();
            if !data.accounts.contains_key(&me) {
                (status::MEDIUS_ACCOUNT_NOT_FOUND, 0)
            } else if Self::my_clan(&data, conn).is_some() {
                (status::MEDIUS_ALREADY_LEADER_OF_CLAN, 0)
            } else if name.is_empty() {
                (status::MEDIUS_INVALID_REQUEST_MSG, 0)
            } else if data.clan_by_name(&name).is_some() {
                (status::MEDIUS_CLAN_NAME_IN_USE, 0)
            } else {
                (status::MEDIUS_SUCCESS, data.create_clan(app_id, &name, me))
            }
        };
        self.shared
            .log
            .info("MLS", format!("CreateClan {name:?} by {:?}: {code}", conn.state.account_name));
        let mut w = mas::status_reply(body, code);
        w.i32(id);
        Self::send(conn, lobby::CREATE_CLAN_RESPONSE, &mut w);
    }

    /// Runs `change` on the player's clan if they lead it.
    fn as_leader(&self, conn: &Conn, change: impl FnOnce(&mut Data, i32, i32) -> i32) -> i32 {
        let mut data = self.shared.store.lock();
        let Some(clan) = Self::my_clan(&data, conn) else { return status::MEDIUS_CLAN_NOT_FOUND };
        if data.clan(clan).is_none_or(|c| c.leader_account_id != Self::me(conn)) {
            return status::MEDIUS_NOT_CLAN_LEADER;
        }
        let code = change(&mut data, clan, Self::me(conn));
        if code == status::MEDIUS_SUCCESS {
            data.mark_dirty();
        }
        code
    }

    fn disband_clan(&self, conn: &Conn, body: &[u8]) {
        let code =
            self.as_leader(conn, |data, clan, _| {
                let members =
                    data.clan_mut(clan).map(|c| std::mem::take(&mut c.members)).unwrap_or_default();
                if let Some(c) = data.clans.get_mut(&clan) {
                    c.status = clan_status::CLAN_DISBANDED;
                }
                for member in members {
                    if let Some(a) = data.accounts.get_mut(&member).filter(|a| a.clan_id == clan) {
                        a.clan_id = 0;
                    }
                }
                for i in data.invitations.values_mut().filter(|i| {
                    i.clan_id == clan && i.status == invitation::CLAN_INVITATION_UNDECIDED
                }) {
                    i.status = invitation::CLAN_INVITATION_REVOKED;
                }
                status::MEDIUS_SUCCESS
            });
        self.shared
            .log
            .info("MLS", format!("DisbandClan by {:?}: {code}", conn.state.account_name));
        Self::send_status(conn, body, lobby::DISBAND_CLAN_RESPONSE, code);
    }

    fn write_clan(w: &mut Writer, data: &Data, clan: Option<&Clan>) {
        w.i32(clan.map_or(0, |c| c.leader_account_id));
        w.string(&clan.map(|c| name_of(data, c.leader_account_id)).unwrap_or_default(), NAME);
        w.bytes(&fixed(clan.map(|c| c.stats.as_slice()), STATS))
            .i32(clan.map_or(clan_status::CLAN_DISBANDED, |c| c.status));
    }

    fn clan_by_id(&self, conn: &Conn, body: &[u8]) {
        let (account, id) = (int(body, SESSION_BODY), int(body, SESSION_BODY + 4));
        let data = self.shared.store.lock();
        let clan = data
            .clan(id)
            .or_else(|| data.accounts.get(&account).and_then(|a| data.clan(a.clan_id)));
        let mut w = mas::status_reply(
            body,
            if clan.is_some() { status::MEDIUS_SUCCESS } else { status::MEDIUS_CLAN_NOT_FOUND },
        );
        w.i32(clan.map_or(0, |c| c.app_id)).string(clan.map_or("", |c| &c.clan_name), CLAN_NAME);
        Self::write_clan(&mut w, &data, clan);
        drop(data);
        Self::send(conn, lobby::GET_CLAN_BY_ID_RESPONSE, &mut w);
    }

    fn clan_by_name(&self, conn: &Conn, body: &[u8]) {
        let name = text(body, SESSION_BODY + 4, CLAN_NAME);
        let data = self.shared.store.lock();
        let clan = data.clan_by_name(&name);
        let mut w = mas::status_reply(
            body,
            if clan.is_some() { status::MEDIUS_SUCCESS } else { status::MEDIUS_CLAN_NOT_FOUND },
        );
        w.i32(clan.map_or(0, |c| c.clan_id));
        Self::write_clan(&mut w, &data, clan);
        drop(data);
        Self::send(conn, lobby::GET_CLAN_BY_NAME_RESPONSE, &mut w);
    }

    fn transfer_leadership(&self, conn: &Conn, body: &[u8]) {
        let new_leader = int(body, SESSION_BODY);
        let code = self.as_leader(conn, |data, clan, _| {
            let clan = data.clan_mut(clan).expect("checked");
            if !clan.members.contains(&new_leader) {
                return status::MEDIUS_NOT_CLAN_MEMBER;
            }
            clan.leader_account_id = new_leader;
            status::MEDIUS_SUCCESS
        });
        Self::send_status(conn, body, lobby::TRANSFER_CLAN_LEADERSHIP_RESPONSE, code);
    }

    fn remove_from_clan(&self, conn: &Conn, body: &[u8]) {
        let (player, clan_id) = (int(body, SESSION_BODY), int(body, SESSION_BODY + 4));
        let me = Self::me(conn);
        let code = {
            let mut data = self.shared.store.lock();
            let id = if clan_id != 0 {
                clan_id
            } else {
                data.accounts.get(&me).map_or(0, |a| a.clan_id)
            };
            let code = match data.clan(id) {
                None => status::MEDIUS_CLAN_NOT_FOUND,
                Some(c) if !data.accounts.contains_key(&me) || !c.members.contains(&player) => {
                    status::MEDIUS_NOT_CLAN_MEMBER
                }
                Some(c) if player == c.leader_account_id => status::MEDIUS_LEADER_CANNOT_LEAVE_CLAN,
                Some(c) if player != me && c.leader_account_id != me => {
                    status::MEDIUS_NOT_CLAN_LEADER
                }
                Some(_) => status::MEDIUS_SUCCESS,
            };
            if code == status::MEDIUS_SUCCESS {
                data.clan_mut(id).expect("checked").members.retain(|&m| m != player);
                if let Some(a) = data.accounts.get_mut(&player) {
                    a.clan_id = 0;
                }
                data.mark_dirty();
            }
            (code, id)
        };
        let (code, id) = code;
        if code == status::MEDIUS_SUCCESS {
            self.push_clan(id, Event::Removed, player);
        }
        Self::send_status(conn, body, lobby::REMOVE_PLAYER_FROM_CLAN_RESPONSE, code);
    }

    fn add_to_clan(&self, conn: &Conn, body: &[u8]) {
        let target = int(body, SESSION_BODY);
        let message = text(body, SESSION_BODY + 4, CLAN_MESSAGE);
        let code = self.as_leader(conn, |data, clan, _| {
            let Some(account) = data.accounts.get(&target) else {
                return status::MEDIUS_ACCOUNT_NOT_FOUND;
            };
            if data.clan(account.clan_id).is_some() {
                return status::MEDIUS_INVALID_REQUEST_MSG; // already in a clan
            }
            data.accounts.get_mut(&target).expect("checked").clan_id = clan;
            for i in data.invitations.values_mut().filter(|i| {
                i.clan_id == clan
                    && i.account_id == target
                    && i.status == invitation::CLAN_INVITATION_UNDECIDED
            }) {
                i.status = invitation::CLAN_INVITATION_ACCEPT;
            }
            let id = data.next_clan_message_id();
            let clan = data.clan_mut(clan).expect("checked");
            if !clan.members.contains(&target) {
                clan.members.push(target);
            }
            if !message.trim().is_empty() {
                clan.messages.push(ClanMessage {
                    message_id: id,
                    text: message.clone(),
                    status: 0,
                    created_ms: now_ms(),
                });
            }
            status::MEDIUS_SUCCESS
        });
        if code == status::MEDIUS_SUCCESS {
            let clan = self.shared.store.lock().accounts.get(&target).map_or(0, |a| a.clan_id);
            self.push_clan(clan, Event::Added, target);
        }
        Self::send_status(conn, body, lobby::ADD_PLAYER_TO_CLAN_RESPONSE, code);
    }

    fn invite(&self, conn: &Conn, body: &[u8], by_name: bool) {
        let (target, message) = {
            let data = self.shared.store.lock();
            if by_name {
                let name = text(body, width::MESSAGE_ID, NAME);
                (
                    data.account_by_name(&name).map(|a| a.account_id),
                    text(body, width::MESSAGE_ID + NAME, CLAN_MESSAGE),
                )
            } else {
                let id = int(body, SESSION_BODY);
                (
                    data.accounts.contains_key(&id).then_some(id),
                    text(body, SESSION_BODY + 4, CLAN_MESSAGE),
                )
            }
        };
        let code = self.as_leader(conn, |data, clan, _| {
            let Some(target) = target else { return status::MEDIUS_ACCOUNT_NOT_FOUND };
            if data.accounts.get(&target).is_some_and(|a| data.clan(a.clan_id).is_some()) {
                return status::MEDIUS_INVALID_REQUEST_MSG;
            }
            let pending = data.invitations.values().any(|i| {
                i.clan_id == clan
                    && i.account_id == target
                    && i.status == invitation::CLAN_INVITATION_UNDECIDED
            });
            if !pending {
                data.create_invitation(clan, target, &message);
            }
            status::MEDIUS_SUCCESS
        });
        self.shared.log.info(
            "MLS",
            format!("InvitePlayerToClan {target:?} by {:?}: {code}", conn.state.account_name),
        );
        Self::send_status(conn, body, lobby::INVITE_PLAYER_TO_CLAN_RESPONSE, code);
    }

    fn my_invitations(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let me = Self::me(conn);
        let mut mine: Vec<_> = data
            .invitations
            .values()
            .filter(|i| {
                i.account_id == me
                    && i.status == invitation::CLAN_INVITATION_UNDECIDED
                    && data.clan(i.clan_id).is_some()
            })
            .cloned()
            .collect();
        mine.sort_by_key(|i| i.invitation_id);
        let rows = page(&mine, int(body, SESSION_BODY), int(body, SESSION_BODY + 4));
        Self::send_list(
            conn,
            body,
            lobby::CHECK_MY_CLAN_INVITATIONS_RESPONSE,
            &rows,
            12 + CLAN_MESSAGE + 4 + NAME,
            |w, i| {
                let leader = data.clan(i.clan_id).map_or(0, |c| c.leader_account_id);
                w.i32(i.invitation_id)
                    .i32(i.clan_id)
                    .i32(i.status)
                    .string(&i.message, CLAN_MESSAGE);
                w.i32(leader).string(&name_of(&data, leader), NAME);
            },
        );
    }

    fn respond_to_invitation(&self, conn: &Conn, body: &[u8]) {
        let (id, response) = (int(body, SESSION_BODY), int(body, SESSION_BODY + 4));
        let message = text(body, SESSION_BODY + 8, CLAN_MESSAGE);
        let me = Self::me(conn);
        let code = {
            let mut data = self.shared.store.lock();
            let found = data.invitations.get(&id).cloned();
            let in_clan = data.accounts.get(&me).is_some_and(|a| data.clan(a.clan_id).is_some());
            let code = match found {
                Some(i)
                    if i.account_id == me && i.status == invitation::CLAN_INVITATION_UNDECIDED =>
                {
                    if data.clan(i.clan_id).is_none() {
                        status::MEDIUS_CLAN_NOT_FOUND
                    } else if response == invitation::CLAN_INVITATION_ACCEPT && in_clan {
                        status::MEDIUS_INVALID_REQUEST_MSG
                    } else {
                        status::MEDIUS_SUCCESS
                    }
                }
                _ => status::MEDIUS_INVALID_REQUEST_MSG,
            };
            if code == status::MEDIUS_SUCCESS {
                let invitation = data.invitations.get_mut(&id).expect("checked");
                invitation.status = response;
                invitation.response_message = message;
                invitation.response_ms = now_ms();
                let clan = invitation.clan_id;
                if response == invitation::CLAN_INVITATION_ACCEPT {
                    let members = &mut data.clan_mut(clan).expect("checked").members;
                    if !members.contains(&me) {
                        members.push(me);
                    }
                    if let Some(a) = data.accounts.get_mut(&me) {
                        a.clan_id = clan;
                    }
                }
                data.mark_dirty();
            }
            code
        };
        if code == status::MEDIUS_SUCCESS && response == invitation::CLAN_INVITATION_ACCEPT {
            let clan = self.shared.store.lock().accounts.get(&me).map_or(0, |a| a.clan_id);
            self.push_clan(clan, Event::Added, me);
        }
        Self::send_status(conn, body, lobby::RESPOND_TO_CLAN_INVITATION_RESPONSE, code);
    }

    fn revoke_invitation(&self, conn: &Conn, body: &[u8]) {
        let player = int(body, SESSION_BODY);
        let code = self.as_leader(conn, |data, clan, _| {
            for i in data.invitations.values_mut().filter(|i| {
                i.clan_id == clan
                    && i.account_id == player
                    && i.status == invitation::CLAN_INVITATION_UNDECIDED
            }) {
                i.status = invitation::CLAN_INVITATION_REVOKED;
            }
            status::MEDIUS_SUCCESS
        });
        Self::send_status(conn, body, lobby::REVOKE_CLAN_INVITATION_RESPONSE, code);
    }

    fn invitations_sent(&self, conn: &Conn, body: &[u8]) {
        let data = self.shared.store.lock();
        let clan = Self::my_clan(&data, conn);
        // Only the open ones: SOCOM: Combined Assault lists every row as
        // "Invite to NAME" on its roster, even players who joined.
        let mut sent: Vec<_> = data
            .invitations
            .values()
            .filter(|i| {
                Some(i.clan_id) == clan && i.status == invitation::CLAN_INVITATION_UNDECIDED
            })
            .cloned()
            .collect();
        sent.sort_by_key(|i| i.invitation_id);
        let rows = page(&sent, int(body, SESSION_BODY), int(body, SESSION_BODY + 4));
        Self::send_list(
            conn,
            body,
            lobby::GET_CLAN_INVITATIONS_SENT_RESPONSE,
            &rows,
            4 + NAME + CLAN_MESSAGE + 8,
            |w, i| {
                w.i32(i.account_id)
                    .string(&name_of(&data, i.account_id), NAME)
                    .string(&i.response_message, CLAN_MESSAGE);
                w.i32(i.status).i32((i.response_ms / 1000) as i32);
            },
        );
    }

    fn clan_members(&self, conn: &Conn, body: &[u8]) {
        let (id, index, order) =
            (int(body, PAD3_BODY), int(body, PAD3_BODY + 4), int(body, PAD3_BODY + 8));
        let data = self.shared.store.lock();
        let clan = data
            .clan(id)
            .map(|c| c.clan_id)
            .or_else(|| Self::my_clan(&data, conn))
            .and_then(|c| data.clan(c));
        let ranked = ranked_players(&data, index, order);
        let mut members: Vec<&Account> = clan.map_or_else(Vec::new, |c| {
            c.members.iter().filter_map(|m| data.accounts.get(m)).collect()
        });
        let leader = clan.map_or(0, |c| c.leader_account_id);
        members.sort_by_key(|a| (a.account_id != leader, a.account_name.to_ascii_lowercase()));
        Self::send_list(
            conn,
            body,
            lobby::GET_CLAN_MEMBER_LIST_EXTRA_INFO_RESPONSE,
            &members,
            4 + NAME + STATS + ONLINE_STATE + 12,
            |w, a| {
                w.i32(a.account_id)
                    .string(&a.account_name, NAME)
                    .bytes(&fixed(Some(&a.account_stats), STATS));
                online_state(w, &data, a.account_id);
                let position = ranked
                    .iter()
                    .position(|r| r.account_id == a.account_id)
                    .map_or(0, |p| p as i32 + 1);
                w.i32(stat(a.ladder_stats.as_ref(), index)).i32(position).i32(ranked.len() as i32);
            },
        );
    }

    /// The board: the newest first; `all` includes deleted ones and status.
    fn clan_messages(&self, conn: &Conn, body: &[u8], all: bool) {
        let data = self.shared.store.lock();
        let (clan, start, size) = if all {
            (Self::my_clan(&data, conn), int(body, SESSION_BODY), int(body, SESSION_BODY + 4))
        } else {
            let requested = data.clan(int(body, SESSION_BODY)).map(|c| c.clan_id);
            (
                requested.or_else(|| Self::my_clan(&data, conn)),
                int(body, SESSION_BODY + 4),
                int(body, SESSION_BODY + 8),
            )
        };
        let mut messages: Vec<ClanMessage> = clan
            .and_then(|c| data.clan(c))
            .map(|c| {
                c.messages
                    .iter()
                    .filter(|m| all || m.status != clan_message::CLAN_MESSAGE_DELETED)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        messages.sort_by_key(|m| std::cmp::Reverse(m.message_id));
        let rows = page(&messages, start, size);
        drop(data);
        let clan = clan.unwrap_or(0);
        if all {
            Self::send_list(
                conn,
                body,
                lobby::GET_ALL_CLAN_MESSAGES_RESPONSE,
                &rows,
                4 + CLAN_MESSAGE + 4,
                |w, m| {
                    w.i32(m.message_id).string(&m.text, CLAN_MESSAGE).i32(m.status);
                },
            );
        } else {
            Self::send_list(
                conn,
                body,
                lobby::GET_MY_CLAN_MESSAGES_RESPONSE,
                &rows,
                4 + CLAN_MESSAGE,
                |w, m| {
                    w.i32(clan).string(&m.text, CLAN_MESSAGE);
                },
            );
        }
    }

    fn send_clan_message(&self, conn: &Conn, body: &[u8]) {
        let message = text(body, width::MESSAGE_ID + width::SESSION_KEY, CLAN_MESSAGE);
        let code = self.as_leader(conn, |data, clan, _| {
            let id = data.next_clan_message_id();
            let board = &mut data.clan_mut(clan).expect("checked").messages;
            board.push(ClanMessage {
                message_id: id,
                text: message.clone(),
                status: 0,
                created_ms: now_ms(),
            });
            status::MEDIUS_SUCCESS
        });
        Self::send_status(conn, body, lobby::SEND_CLAN_MESSAGE_RESPONSE, code);
    }

    fn modify_clan_message(&self, conn: &Conn, body: &[u8], delete: bool) {
        let id = int(body, SESSION_BODY);
        let replacement = text(body, SESSION_BODY + 4, CLAN_MESSAGE);
        let code = self.as_leader(conn, |data, clan, _| {
            let board = &mut data.clan_mut(clan).expect("checked").messages;
            let Some(message) = board.iter_mut().find(|m| m.message_id == id) else {
                return status::MEDIUS_NO_RESULT;
            };
            if delete {
                message.status = clan_message::CLAN_MESSAGE_DELETED;
            } else {
                message.text = replacement;
                message.status = clan_message::CLAN_MESSAGE_MODIFIED;
            }
            status::MEDIUS_SUCCESS
        });
        let reply = if delete {
            lobby::DELETE_CLAN_MESSAGE_RESPONSE
        } else {
            lobby::MODIFY_CLAN_MESSAGE_RESPONSE
        };
        Self::send_status(conn, body, reply, code);
    }

    fn update_clan_stats(&self, conn: &Conn, body: &[u8]) {
        let id = int(body, SESSION_BODY);
        let me = Self::me(conn);
        let code = {
            let mut data = self.shared.store.lock();
            match data.clan_mut(id) {
                None => status::MEDIUS_CLAN_NOT_FOUND,
                Some(c) if !c.members.contains(&me) => status::MEDIUS_NOT_CLAN_MEMBER,
                Some(c) => {
                    c.stats = fixed(body.get(SESSION_BODY + 4..SESSION_BODY + 4 + STATS), STATS);
                    data.mark_dirty();
                    status::MEDIUS_SUCCESS
                }
            }
        };
        Self::send_status(conn, body, lobby::UPDATE_CLAN_STATS_RESPONSE, code);
    }

    /// ChatMessage: forwarded to the room (or the whole universe, a
    /// whisper's target, the clan or buddies), minus whoever ignores the
    /// sender.
    fn chat(&self, conn: &Conn, body: &[u8]) {
        let kind = int(body, SESSION_BODY);
        let target = int(body, SESSION_BODY + 4);
        let message = text(body, SESSION_BODY + 8, width::CHAT_MESSAGE);
        let me = Self::me(conn);
        let data = self.shared.store.lock();
        let Some(sender) = data.accounts.get(&me) else { return };
        let group: Option<HashSet<i32>> = match kind {
            chat::WHISPER => Some(HashSet::from([target])),
            chat::MEDIUS_CLAN_CHAT_TYPE => Some(
                data.clan(sender.clan_id)
                    .map(|c| c.members.iter().copied().collect())
                    .unwrap_or_default(),
            ),
            chat::MEDIUS_BUDDY_CHAT_TYPE => Some(sender.buddies.iter().copied().collect()),
            _ => None,
        };
        let mut w = Writer::new();
        w.pad(width::MESSAGE_ID + 3)
            .i32(me)
            .string(&sender.account_name, NAME)
            .i32(kind)
            .string(&message, width::CHAT_MESSAGE);
        let forward = w.finish();
        let clients = self.clients.lock().expect("client lock");
        let mut count = 0;
        for other in clients.values() {
            let Some(id) = other.account_id.filter(|&id| id != me) else { continue };
            if other.peer.id == conn.peer.id
                || data.accounts.get(&id).is_some_and(|a| a.ignores.contains(&me))
            {
                continue;
            }
            let reaches = match (&group, kind) {
                (_, chat::BROADCAST_ACROSS_ENTIRE_UNIVERSE) => true,
                (Some(group), _) => group.contains(&id),
                (None, _) => other.world_id == conn.state.world_id,
            };
            if reaches {
                other.peer.send_app(
                    crate::medius::types::class::MESSAGE_CLASS_LOBBY,
                    lobby::CHAT_FWD_MESSAGE,
                    &forward,
                );
                count += 1;
            }
        }
        self.shared.log.info(
            "MLS",
            format!("chat ({kind}) from {:?} to {count}: {message}", sender.account_name),
        );
    }

    fn lobby_world(conn: &Conn, requested: i32) -> i32 {
        if requested != 0 { requested } else { conn.state.world_id.unwrap_or(0) }
    }

    fn in_lobby(data: &Data, world: i32) -> Vec<&Account> {
        let mut players: Vec<&Account> = data
            .presence
            .iter()
            .filter(|(_, p)| p.lobby_world_id == world)
            .filter_map(|(id, _)| data.accounts.get(id))
            .collect();
        players.sort_by_key(|a| a.account_name.to_ascii_lowercase());
        players
    }

    fn lobby_players(&self, conn: &Conn, body: &[u8]) {
        let world = Self::lobby_world(conn, int(body, SESSION_BODY));
        let data = self.shared.store.lock();
        let rows = Self::in_lobby(&data, world);
        Self::send_list(
            conn,
            body,
            lobby::LOBBY_WORLD_PLAYER_LIST_RESPONSE,
            &rows,
            8 + NAME + STATS + 4,
            |w, a| {
                let state = data
                    .presence
                    .get(&a.account_id)
                    .map_or(player_status::MEDIUS_PLAYER_DISCONNECTED, |p| p.status);
                w.i32(state).i32(a.account_id).string(&a.account_name, NAME);
                w.bytes(&fixed(Some(&a.account_stats), STATS)).i32(connection::ETHERNET);
            },
        );
    }

    fn lobby_names(&self, conn: &Conn, body: &[u8], extra: bool) {
        let world =
            Self::lobby_world(conn, int(body, if extra { PAD3_BODY } else { SESSION_BODY }));
        let data = self.shared.store.lock();
        let rows = Self::in_lobby(&data, world);
        if extra {
            Self::send_list(
                conn,
                body,
                lobby::GET_LOBBY_PLAYER_NAMES_EXTRA_INFO_RESPONSE,
                &rows,
                4 + NAME + ONLINE_STATE,
                |w, a| {
                    w.i32(a.account_id).string(&a.account_name, NAME);
                    online_state(w, &data, a.account_id);
                },
            );
        } else {
            Self::send_list(
                conn,
                body,
                lobby::GET_LOBBY_PLAYER_NAMES_RESPONSE,
                &rows,
                4 + NAME,
                |w, a| {
                    w.i32(a.account_id).string(&a.account_name, NAME);
                },
            );
        }
    }

    fn game_players(&self, conn: &Conn, body: &[u8]) {
        let game = int(body, SESSION_BODY);
        let accounts: Vec<i32> = self
            .shared
            .worlds
            .lock()
            .serving(game)
            .map(|w| w.slots.values().filter(|s| s.live()).map(|s| s.account_id).collect())
            .unwrap_or_default();
        let data = self.shared.store.lock();
        let rows: Vec<&Account> = accounts.iter().filter_map(|id| data.accounts.get(id)).collect();
        Self::send_list(
            conn,
            body,
            lobby::GAME_WORLD_PLAYER_LIST_RESPONSE,
            &rows,
            4 + NAME + STATS + 4,
            |w, a| {
                w.i32(a.account_id)
                    .string(&a.account_name, NAME)
                    .bytes(&fixed(Some(&a.account_stats), STATS))
                    .i32(connection::ETHERNET);
            },
        );
    }

    fn channel_info(&self, conn: &Conn, body: &[u8]) {
        let world = Self::lobby_world(conn, int(body, SESSION_BODY));
        let channel = self.shared.store.lock().channels.get(&world).cloned();
        let code = if channel.is_some() {
            status::MEDIUS_SUCCESS
        } else {
            status::MEDIUS_CHANNEL_NOT_FOUND
        };
        let mut w = mas::status_reply(body, code);
        w.string(channel.as_ref().map_or("", |c| &c.name), 64);
        w.i32(channel.as_ref().map_or(0, |c| self.room_players(c.channel_id)))
            .i32(channel.map_or(0, |c| c.max_players));
        Self::send(conn, lobby::CHANNEL_INFO_RESPONSE, &mut w);
    }

    /// BanPlayer: the host votes a player out of its game for a while.
    fn ban_player(&self, conn: &Conn, body: &[u8]) {
        let account = int(body, SESSION_BODY);
        let mut minutes = int(body, SESSION_BODY + 4);
        let mut world = int(body, SESSION_BODY + 8);
        if world <= 0 {
            world = conn.state.game_id.unwrap_or(0);
        }
        if minutes <= 0 {
            minutes = DEFAULT_BAN_MINUTES;
        }
        let code = if account > 0 && world > 0 {
            let until = Instant::now() + Duration::from_secs(60 * minutes as u64);
            self.game_bans
                .lock()
                .expect("ban lock")
                .entry(world)
                .or_default()
                .insert(account, until);
            status::MEDIUS_SUCCESS
        } else {
            status::MEDIUS_INVALID_REQUEST_MSG
        };
        self.shared.log.info(
            "MLS",
            format!(
                "BanPlayer {account} from game {world:#X} for {minutes} min by {:?}: {code}",
                conn.state.account_name
            ),
        );
        Self::send_status(conn, body, lobby::BAN_PLAYER_RESPONSE, code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_one_based() {
        let rows = [1, 2, 3, 4, 5];
        assert_eq!(page(&rows, 2, 2), [2, 3]);
        assert_eq!(page(&rows, 0, 0), rows);
        assert_eq!(page(&rows, 5, 10), [5]);
    }
}
