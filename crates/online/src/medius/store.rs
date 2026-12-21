//! What the Medius servers know: accounts, clans and their invitations
//! (kept in `server-data.json`), and in memory the lobby channels, games,
//! login sessions and who is online. Bans come from `bans.json`, re-read
//! when it changes.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use crate::{crypto, log::now_ms};

const SNAPSHOT: &str = "server-data.json";

/// Reading Code Designer's multiplayer server's snapshot too (its
/// `server-data.json`: PascalCase names, base64 stats, ISO 8601 times), so
/// its accounts and clans carry over when the file is copied in.
mod compat {
    use serde::{Deserialize, Deserializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Time {
        Millis(u64),
        Text(String),
        Null(()),
    }

    /// Milliseconds since the Unix epoch, from a number or an ISO 8601 UTC
    /// time (`2026-10-08T08:24:03.927Z`); before 1970 or unreadable is 0.
    pub(super) fn millis<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        Ok(match Time::deserialize(d)? {
            Time::Millis(ms) => ms,
            Time::Text(text) => iso_millis(&text).unwrap_or(0),
            Time::Null(()) => 0,
        })
    }

    pub(super) fn iso_millis(text: &str) -> Option<u64> {
        let (date, time) = text.trim_end_matches('Z').split_once('T')?;
        let mut d = date.splitn(3, '-').map(str::parse::<i64>);
        let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
        let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
        let mut t = clock.splitn(3, ':').map(str::parse::<i64>);
        let (h, min, s) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
        let millis: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
        // Days from 1970-01-01 to the civil date (Howard Hinnant's algorithm).
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        u64::try_from(((days * 24 + h) * 60 + min) * 60_000 + s * 1000 + millis).ok()
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Bytes {
        List(Vec<u8>),
        Text(String),
        Null(()),
    }

    /// Bytes from a list of numbers or base64 text.
    pub(super) fn bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Ok(match Bytes::deserialize(d)? {
            Bytes::List(list) => list,
            Bytes::Text(text) => crate::crypto::base64(&text).unwrap_or_default(),
            Bytes::Null(()) => Vec::new(),
        })
    }
}
const BANS: &str = "bans.json";

/// A player account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Account {
    #[serde(alias = "AccountId")]
    pub(crate) account_id: i32,
    #[serde(alias = "AccountName")]
    pub(crate) account_name: String,
    /// SHA-1 of the password, lowercase hex (empty: none).
    #[serde(alias = "PasswordHash")]
    pub(crate) password_hash: String,
    #[serde(alias = "IsBanned")]
    pub(crate) is_banned: bool,
    #[serde(alias = "CreatedAt", deserialize_with = "compat::millis")]
    pub(crate) created_ms: u64,
    #[serde(alias = "LastLoginAt", deserialize_with = "compat::millis")]
    pub(crate) last_login_ms: u64,
    /// The game's own 256-byte stats block.
    #[serde(alias = "AccountStats", deserialize_with = "compat::bytes")]
    pub(crate) account_stats: Vec<u8>,
    #[serde(alias = "LadderStats")]
    pub(crate) ladder_stats: Option<Vec<i32>>,
    #[serde(alias = "Buddies")]
    pub(crate) buddies: Vec<i32>,
    #[serde(alias = "Ignores")]
    pub(crate) ignores: Vec<i32>,
    #[serde(alias = "ClanId")]
    pub(crate) clan_id: i32,
    /// Totals of the results SOCOM CA posts after each game
    /// (`Game_Finish_Submit.jsp`: kills, deaths, missionTime, ...), with
    /// `games` and `wins`.
    pub(crate) career: BTreeMap<String, i64>,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            account_id: 0,
            account_name: String::new(),
            password_hash: String::new(),
            is_banned: false,
            created_ms: now_ms(),
            last_login_ms: now_ms(),
            account_stats: vec![0; 256],
            ladder_stats: None,
            buddies: Vec::new(),
            ignores: Vec::new(),
            clan_id: 0,
            career: BTreeMap::new(),
        }
    }
}

/// A clan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Clan {
    #[serde(alias = "ClanId")]
    pub(crate) clan_id: i32,
    #[serde(alias = "AppId")]
    pub(crate) app_id: i32,
    #[serde(alias = "ClanName")]
    pub(crate) clan_name: String,
    #[serde(alias = "LeaderAccountId")]
    pub(crate) leader_account_id: i32,
    #[serde(alias = "Members")]
    pub(crate) members: Vec<i32>,
    #[serde(alias = "Stats", deserialize_with = "compat::bytes")]
    pub(crate) stats: Vec<u8>,
    #[serde(alias = "LadderStats")]
    pub(crate) ladder_stats: Option<Vec<i32>>,
    /// Medius clan status: 0 active, 1 disbanded.
    #[serde(alias = "Status")]
    pub(crate) status: i32,
    #[serde(alias = "CreatedAt", deserialize_with = "compat::millis")]
    pub(crate) created_ms: u64,
    #[serde(alias = "Messages")]
    pub(crate) messages: Vec<ClanMessage>,
}

impl Default for Clan {
    fn default() -> Self {
        Self {
            clan_id: 0,
            app_id: 0,
            clan_name: String::new(),
            leader_account_id: 0,
            members: Vec::new(),
            stats: vec![0; 256],
            ladder_stats: None,
            status: 0,
            created_ms: now_ms(),
            messages: Vec::new(),
        }
    }
}

/// A message on a clan's board.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ClanMessage {
    #[serde(alias = "MessageId")]
    pub(crate) message_id: i32,
    #[serde(alias = "Text")]
    pub(crate) text: String,
    /// 0 unread, 1 modified, 2 deleted, 3 read.
    #[serde(alias = "Status")]
    pub(crate) status: i32,
    #[serde(alias = "CreatedAt", deserialize_with = "compat::millis")]
    pub(crate) created_ms: u64,
}

/// An invitation to join a clan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Invitation {
    #[serde(alias = "InvitationId")]
    pub(crate) invitation_id: i32,
    #[serde(alias = "ClanId")]
    pub(crate) clan_id: i32,
    #[serde(alias = "AccountId")]
    pub(crate) account_id: i32,
    #[serde(alias = "Message")]
    pub(crate) message: String,
    /// 0 undecided, 1 accepted, 2 declined, 3 revoked.
    #[serde(alias = "Status")]
    pub(crate) status: i32,
    #[serde(alias = "ResponseMessage")]
    pub(crate) response_message: String,
    #[serde(alias = "ResponseTime", deserialize_with = "compat::millis")]
    pub(crate) response_ms: u64,
}

/// A lobby channel (a briefing room).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Channel {
    pub(crate) channel_id: i32,
    pub(crate) name: String,
    pub(crate) max_players: i32,
    pub(crate) app_id: i32,
    pub(crate) password: String,
    pub(crate) security_level: i32,
    pub(crate) generic_fields: [i32; 3],
    /// `MediusGenericFieldLevel`: SOCOM: Combined Assault shows a room
    /// with a non-zero level on its co-op briefing screen.
    pub(crate) generic_field_level: i32,
    pub(crate) players: Vec<i32>,
}

/// A game world's status (Medius `MediusWorldStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum GameStatus {
    Inactive = 0,
    #[default]
    Staging = 1,
    Active = 2,
    Closed = 3,
    PendingCreation = 4,
}

/// A game.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Game {
    pub(crate) game_id: i32,
    pub(crate) name: String,
    pub(crate) app_id: i32,
    pub(crate) lobby_channel_id: i32,
    pub(crate) host_account_id: i32,
    pub(crate) host_name: String,
    pub(crate) min_players: i32,
    pub(crate) max_players: i32,
    pub(crate) password: String,
    pub(crate) spectator_password: String,
    pub(crate) status: GameStatus,
    pub(crate) game_level: i32,
    pub(crate) player_skill_level: i32,
    pub(crate) rules_set: i32,
    pub(crate) generic_fields: [i32; 4],
    pub(crate) host_type: i32,
    pub(crate) stats: Vec<u8>,
    pub(crate) created_ms: u64,
    pub(crate) dme_world_id: Option<i32>,
    pub(crate) players: Vec<i32>,
}

/// Where an online player is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Presence {
    /// Medius player status: 2 in a chat world, 3 in a game world.
    pub(crate) status: i32,
    pub(crate) lobby_world_id: i32,
    pub(crate) lobby_name: String,
    pub(crate) game_world_id: i32,
    pub(crate) game_name: String,
    connections: u32,
    /// Put there by the debug API: no console behind it.
    pub(crate) virtual_player: bool,
}

/// Player status values.
pub(crate) const IN_CHAT_WORLD: i32 = 2;
pub(crate) const IN_GAME_WORLD: i32 = 3;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Snapshot {
    #[serde(alias = "NextAccountId")]
    next_account_id: i32,
    #[serde(alias = "NextClanId")]
    next_clan_id: i32,
    #[serde(alias = "NextInvitationId")]
    next_invitation_id: i32,
    #[serde(alias = "NextClanMessageId")]
    next_clan_message_id: i32,
    #[serde(alias = "Accounts")]
    accounts: Vec<Account>,
    #[serde(alias = "Clans")]
    clans: Vec<Clan>,
    #[serde(alias = "Invitations")]
    invitations: Vec<Invitation>,
}

/// Everything under one lock.
#[derive(Debug, Default)]
pub(crate) struct Data {
    pub(crate) accounts: HashMap<i32, Account>,
    pub(crate) clans: HashMap<i32, Clan>,
    pub(crate) invitations: HashMap<i32, Invitation>,
    pub(crate) channels: HashMap<i32, Channel>,
    pub(crate) games: HashMap<i32, Game>,
    /// Session keys MAS issued, to the account they belong to.
    pub(crate) sessions: HashMap<String, i32>,
    /// The cookies SVO logins handed out, to their account.
    pub(crate) svo_sessions: HashMap<String, i32>,
    pub(crate) presence: HashMap<i32, Presence>,
    next_account_id: i32,
    next_clan_id: i32,
    next_invitation_id: i32,
    next_clan_message_id: i32,
    next_channel_id: i32,
    next_game_id: i32,
    dirty: bool,
}

impl Data {
    pub(crate) fn account_by_name(&self, name: &str) -> Option<&Account> {
        self.accounts.values().find(|a| a.account_name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn create_account(&mut self, name: &str, password_hash: String) -> &mut Account {
        self.next_account_id += 1;
        let id = self.next_account_id;
        self.dirty = true;
        self.accounts.entry(id).or_insert(Account {
            account_id: id,
            account_name: name.to_owned(),
            password_hash,
            ..Account::default()
        })
    }

    pub(crate) fn account_by_session(&self, key: &str) -> Option<&Account> {
        let id = self.sessions.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))?.1;
        self.accounts.get(id)
    }

    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Active clans.
    pub(crate) fn clans(&self) -> impl Iterator<Item = &Clan> {
        self.clans.values().filter(|c| c.status == 0)
    }

    pub(crate) fn clan(&self, id: i32) -> Option<&Clan> {
        self.clans.get(&id).filter(|c| c.status == 0)
    }

    pub(crate) fn clan_mut(&mut self, id: i32) -> Option<&mut Clan> {
        self.clans.get_mut(&id).filter(|c| c.status == 0)
    }

    pub(crate) fn clan_by_name(&self, name: &str) -> Option<&Clan> {
        self.clans().find(|c| c.clan_name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn create_clan(&mut self, app_id: i32, name: &str, leader: i32) -> i32 {
        self.next_clan_id += 1;
        let id = self.next_clan_id;
        self.clans.insert(
            id,
            Clan {
                clan_id: id,
                app_id,
                clan_name: name.to_owned(),
                leader_account_id: leader,
                members: vec![leader],
                ..Clan::default()
            },
        );
        if let Some(account) = self.accounts.get_mut(&leader) {
            account.clan_id = id;
        }
        self.dirty = true;
        id
    }

    pub(crate) fn create_invitation(
        &mut self,
        clan_id: i32,
        account_id: i32,
        message: &str,
    ) -> i32 {
        self.next_invitation_id += 1;
        let id = self.next_invitation_id;
        self.invitations.insert(
            id,
            Invitation {
                invitation_id: id,
                clan_id,
                account_id,
                message: message.to_owned(),
                ..Invitation::default()
            },
        );
        self.dirty = true;
        id
    }

    pub(crate) fn next_clan_message_id(&mut self) -> i32 {
        self.next_clan_message_id += 1;
        self.next_clan_message_id
    }

    /// The channel `id`, created with `name` if it is new.
    pub(crate) fn channel_or_create(
        &mut self,
        id: i32,
        name: &str,
        app_id: i32,
        max: i32,
    ) -> &mut Channel {
        self.next_channel_id = self.next_channel_id.max(id);
        self.channels.entry(id).or_insert_with(|| Channel {
            channel_id: id,
            name: name.to_owned(),
            max_players: max,
            app_id,
            ..Channel::default()
        })
    }

    pub(crate) fn create_channel(&mut self, name: &str, app_id: i32, max: i32) -> i32 {
        self.next_channel_id += 1;
        let id = self.next_channel_id;
        self.channel_or_create(id, name, app_id, max);
        id
    }

    /// Games of `app_id` that are not inactive.
    pub(crate) fn games(&self, app_id: i32) -> impl Iterator<Item = &Game> {
        self.games.values().filter(move |g| g.app_id == app_id && g.status != GameStatus::Inactive)
    }

    pub(crate) fn create_game(
        &mut self,
        name: &str,
        app_id: i32,
        host: i32,
        host_name: &str,
        max: i32,
    ) -> i32 {
        self.next_game_id += 1;
        let id = self.next_game_id;
        self.games.insert(
            id,
            Game {
                game_id: id,
                name: name.to_owned(),
                app_id,
                host_account_id: host,
                host_name: host_name.to_owned(),
                min_players: 2,
                max_players: max,
                stats: vec![0; 256],
                created_ms: now_ms(),
                ..Game::default()
            },
        );
        id
    }

    /// A connection of `account` entered lobby `world`.
    pub(crate) fn connected(&mut self, account: i32, world: i32, lobby: &str) {
        let presence = self.presence.entry(account).or_default();
        presence.connections += 1;
        presence.virtual_player = false;
        presence.status = IN_CHAT_WORLD;
        presence.lobby_world_id = world;
        presence.lobby_name = lobby.to_owned();
        presence.game_world_id = 0;
        presence.game_name.clear();
    }

    /// A connection of `account` left.
    pub(crate) fn disconnected(&mut self, account: i32) {
        if let Some(presence) = self.presence.get_mut(&account)
            && !presence.virtual_player
        {
            presence.connections = presence.connections.saturating_sub(1);
            if presence.connections == 0 {
                self.presence.remove(&account);
            }
        }
    }

    /// Puts `account` in lobby `world` as a virtual player (the debug
    /// API): room lists, counts and FindPlayer show it as online. Adding
    /// it again moves it.
    pub(crate) fn add_virtual(&mut self, account: i32, world: i32, lobby: &str) {
        self.presence.insert(
            account,
            Presence {
                status: IN_CHAT_WORLD,
                lobby_world_id: world,
                lobby_name: lobby.to_owned(),
                virtual_player: true,
                ..Presence::default()
            },
        );
    }

    /// Takes virtual player `account` out; `false` when it is not one.
    pub(crate) fn remove_virtual(&mut self, account: i32) -> bool {
        if self.presence.get(&account).is_some_and(|p| p.virtual_player) {
            self.presence.remove(&account);
            return true;
        }
        false
    }

    pub(crate) fn joined_game(&mut self, account: i32, world: i32, name: &str) {
        if let Some(presence) = self.presence.get_mut(&account) {
            presence.status = IN_GAME_WORLD;
            presence.game_world_id = world;
            presence.game_name = name.to_owned();
        }
    }

    pub(crate) fn left_game(&mut self, account: i32) {
        if let Some(presence) = self.presence.get_mut(&account) {
            presence.status = IN_CHAT_WORLD;
            presence.game_world_id = 0;
            presence.game_name.clear();
        }
    }
}

/// A ban.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Ban {
    /// The account name or IP address.
    pub(crate) name: String,
    pub(crate) reason: String,
    /// When it ends, in ms since the Unix epoch (none: never).
    pub(crate) until_ms: Option<u64>,
}

impl Ban {
    fn active(&self) -> bool {
        self.until_ms.is_none_or(|until| until > now_ms())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct BanList {
    accounts: Vec<Ban>,
    ip_addresses: Vec<Ban>,
}

/// The store.
#[derive(Debug)]
pub(crate) struct Store {
    data: Mutex<Data>,
    dir: Option<PathBuf>,
    bans: Mutex<(Option<SystemTime>, BanList)>,
}

impl Store {
    /// A store kept in `dir` (none: memory only, for tests).
    pub(crate) fn open(dir: Option<PathBuf>) -> Result<Self, String> {
        let mut data = Data { next_account_id: 1, ..Data::default() };
        if let Some(dir) = &dir {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            let path = dir.join(SNAPSHOT);
            let backup = dir.join(format!("{SNAPSHOT}.bak"));
            let text = fs::read_to_string(&path).or_else(|_| fs::read_to_string(&backup));
            if let Ok(text) = text {
                let snapshot: Snapshot = serde_json::from_str(&text)
                    .map_err(|e| format!("{} is unreadable: {e}", path.display()))?;
                data.next_account_id = snapshot.next_account_id;
                data.next_clan_id = snapshot.next_clan_id;
                data.next_invitation_id = snapshot.next_invitation_id;
                data.next_clan_message_id = snapshot.next_clan_message_id;
                for account in snapshot.accounts {
                    data.next_account_id = data.next_account_id.max(account.account_id);
                    data.accounts.insert(account.account_id, account);
                }
                for clan in snapshot.clans {
                    data.next_clan_id = data.next_clan_id.max(clan.clan_id);
                    let newest = clan.messages.iter().map(|m| m.message_id).max().unwrap_or(0);
                    data.next_clan_message_id = data.next_clan_message_id.max(newest);
                    data.clans.insert(clan.clan_id, clan);
                }
                for invitation in snapshot.invitations {
                    data.next_invitation_id = data.next_invitation_id.max(invitation.invitation_id);
                    data.invitations.insert(invitation.invitation_id, invitation);
                }
            }
            let bans = dir.join(BANS);
            if !bans.exists() {
                let empty =
                    serde_json::to_string_pretty(&BanList::default()).expect("serializable");
                let _ = fs::write(bans, empty);
            }
        }
        Ok(Self { data: Mutex::new(data), dir, bans: Mutex::new((None, BanList::default())) })
    }

    /// Locks everything.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().expect("store lock")
    }

    /// Writes the snapshot if something changed (the old one kept as
    /// `.bak`). Returns an error to log.
    pub(crate) fn save_if_dirty(&self) -> Result<bool, String> {
        let Some(dir) = &self.dir else { return Ok(false) };
        let json = {
            let mut data = self.lock();
            if !data.dirty {
                return Ok(false);
            }
            data.dirty = false;
            let mut accounts: Vec<Account> = data.accounts.values().cloned().collect();
            accounts.sort_by_key(|a| a.account_id);
            let mut clans: Vec<Clan> = data.clans.values().cloned().collect();
            clans.sort_by_key(|c| c.clan_id);
            let mut invitations: Vec<Invitation> = data.invitations.values().cloned().collect();
            invitations.sort_by_key(|i| i.invitation_id);
            serde_json::to_string_pretty(&Snapshot {
                next_account_id: data.next_account_id,
                next_clan_id: data.next_clan_id,
                next_invitation_id: data.next_invitation_id,
                next_clan_message_id: data.next_clan_message_id,
                accounts,
                clans,
                invitations,
            })
            .expect("serializable")
        };
        write_atomically(dir, &json).inspect_err(|_| self.lock().dirty = true)?;
        Ok(true)
    }

    /// The active ban on `account` or `ip`, if any.
    pub(crate) fn ban(&self, account: Option<&str>, ip: Option<IpAddr>) -> Option<String> {
        let dir = self.dir.as_ref()?;
        let path = dir.join(BANS);
        let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let mut bans = self.bans.lock().expect("ban lock");
        if modified != bans.0
            && let Ok(list) = fs::read_to_string(&path).map(|t| serde_json::from_str(&t))
        {
            bans.1 = list.unwrap_or_default();
            bans.0 = modified;
        }
        let by_name = account.and_then(|name| {
            bans.1.accounts.iter().find(|b| b.active() && b.name.eq_ignore_ascii_case(name))
        });
        let by_ip = ip.and_then(|ip| {
            bans.1.ip_addresses.iter().find(|b| b.active() && b.name.trim().parse() == Ok(ip))
        });
        by_name.or(by_ip).map(|ban| ban.reason.clone())
    }
}

fn write_atomically(dir: &Path, json: &str) -> Result<(), String> {
    let path = dir.join(SNAPSHOT);
    let temporary = dir.join(format!("{SNAPSHOT}.tmp"));
    fs::write(&temporary, json)
        .map_err(|e| format!("cannot write {}: {e}", temporary.display()))?;
    if path.exists() {
        let _ = fs::copy(&path, dir.join(format!("{SNAPSHOT}.bak")));
    }
    fs::rename(&temporary, &path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

/// SHA-1 of a password, lowercase hex.
pub(crate) fn hash_password(password: &str) -> String {
    crypto::hex(&crypto::sha1(password.as_bytes())).to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("ps2-online-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(Some(dir.clone())).unwrap();
        let id = store.lock().create_account("Seal", hash_password("pw")).account_id;
        let clan = store.lock().create_clan(10683, "Team", id);
        assert!(store.save_if_dirty().unwrap());
        assert!(!store.save_if_dirty().unwrap(), "nothing new to write");

        let again = Store::open(Some(dir.clone())).unwrap();
        let data = again.lock();
        let account = data.account_by_name("seal").unwrap();
        assert_eq!((account.account_id, account.clan_id), (id, clan));
        assert_eq!(account.password_hash, hash_password("pw"));
        drop(data);
        assert_eq!(again.lock().create_account("Other", String::new()).account_id, id + 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bans_are_read_from_their_file() {
        let dir = std::env::temp_dir().join(format!("ps2-online-bans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(Some(dir.clone())).unwrap();
        assert_eq!(store.ban(Some("cheater"), None), None);
        fs::write(
            dir.join(BANS),
            r#"{"accounts":[{"name":"Cheater","reason":"aimbot"}],"ipAddresses":[{"name":"10.0.0.5","reason":"spam"}]}"#,
        )
        .unwrap();
        // A coarse file clock may not tick between the writes; force a re-read.
        store.bans.lock().unwrap().0 = None;
        assert_eq!(store.ban(Some("cheater"), None).as_deref(), Some("aimbot"));
        assert_eq!(store.ban(None, Some("10.0.0.5".parse().unwrap())).as_deref(), Some("spam"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_designers_snapshot_is_read() {
        let dir = std::env::temp_dir().join(format!("ps2-online-compat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A record as CodeDesigner.Ps2.Multiplayer's InMemoryStorage writes it.
        fs::write(
            dir.join(SNAPSHOT),
            r#"{"NextAccountId": 8, "NextClanId": 0, "NextInvitationId": 0, "NextClanMessageId": 0,
               "Accounts": [{"AccountId": 2, "AccountName": "qqq", "PasswordHash": "40fa37ec",
                 "Stats": "", "IsBanned": false, "CreatedAt": "2026-10-08T08:24:03.9270812Z",
                 "LastLoginAt": "2026-10-26T01:46:03.7394004Z", "AccountStats": "RYUgACMD",
                 "LadderStats": [803, 0], "Buddies": [5], "Ignores": [], "ClanId": 0}],
               "Clans": [], "Invitations": []}"#,
        )
        .unwrap();
        let store = Store::open(Some(dir.clone())).unwrap();
        let data = store.lock();
        let account = data.account_by_name("QQQ").unwrap();
        assert_eq!((account.account_id, account.password_hash.as_str()), (2, "40fa37ec"));
        assert_eq!(account.account_stats, [0x45, 0x85, 0x20, 0x00, 0x23, 0x03]);
        assert_eq!(account.ladder_stats, Some(vec![803, 0]));
        assert_eq!(account.buddies, [5]);
        // 2026-10-08T08:24:03.927Z.
        assert_eq!(account.created_ms, 1_791_447_843_927);
        drop(data);
        assert_eq!(store.lock().create_account("New", String::new()).account_id, 9);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn presence_counts_connections() {
        let mut data = Data::default();
        data.connected(7, 0x44, "US EAST");
        data.connected(7, 0x44, "US EAST");
        data.joined_game(7, 3, "Game");
        assert_eq!(data.presence[&7].status, IN_GAME_WORLD);
        data.disconnected(7);
        assert!(data.presence.contains_key(&7));
        data.disconnected(7);
        assert!(!data.presence.contains_key(&7));
    }

    #[test]
    fn virtual_players_stay_until_removed() {
        let mut data = Data::default();
        data.add_virtual(8, 0x44, "US EAST");
        data.disconnected(8);
        assert_eq!(data.presence[&8].lobby_world_id, 0x44, "no connection to lose");
        data.add_virtual(8, 0x45, "US CENTRAL");
        assert_eq!(data.presence[&8].lobby_world_id, 0x45, "moved");
        assert!(data.remove_virtual(8));
        assert!(!data.remove_virtual(8));
        data.connected(9, 0x44, "US EAST");
        assert!(!data.remove_virtual(9), "a real player");
    }
}
