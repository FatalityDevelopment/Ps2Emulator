//! MAS, the Medius Authentication Server: session keys, account login and
//! registration, the usage policy. A login answers with where the lobby
//! (MLS) and the NAT helper are.

use std::sync::Arc;

use super::{
    base::{Conn, Handler, PlayerStatus, message_id},
    io::{Reader, Writer, width},
    net_connection_info, session_key,
    store::hash_password,
    types::{class, lobby, lobby_ext, status},
};
use crate::{Shared, crypto::hex};

const NAME: &str = "MAS";
/// The world a login lands in.
const DEFAULT_WORLD: i32 = 1;
/// `MediusAccountType::MediusMasterAccount`.
const MASTER_ACCOUNT: i32 = 1;

pub(crate) struct Mas {
    pub(crate) shared: Arc<Shared>,
}

impl Handler for Mas {
    fn name(&self) -> &'static str {
        NAME
    }

    fn on_medius(&self, conn: &mut Conn, message_class: u8, kind: u8, body: &[u8]) {
        match (message_class, kind) {
            (class::MESSAGE_CLASS_LOBBY, lobby::SESSION_BEGIN) => {
                self.session_begin(conn, body, true);
            }
            (class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::EXTENDED_SESSION_BEGIN_REQUEST) => {
                // SOCOM: Combined Assault (v111) reads the padded 48-byte reply
                // (EE 0x0086A198: status at 24, key at 28).
                let padded = conn.state.medius_version > 108;
                self.session_begin(conn, body, padded);
            }
            (class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGIN) => self.account_login(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::ANONYMOUS_LOGIN) => {
                self.anonymous_login(conn, body);
            }
            (class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_REGISTRATION) => self.register(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGOUT) => self.logout(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::TICKET_LOGIN) => self.ticket_login(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::GET_MY_IP) => self.get_my_ip(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::POLICY) => policy(&self.shared, conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::VERSION_SERVER) => version_server(conn, body),
            (class::MESSAGE_CLASS_LOBBY, lobby::GET_WORLD_SECURITY_LEVEL) => {
                let mut w = status_reply(body, status::MEDIUS_SUCCESS);
                if conn.state.medius_version > 108 || conn.state.early {
                    // [world:4][app type:4] from the request (after the
                    // padded message ID and session key), then the level:
                    // the 40 bytes SOCOM: Combined Assault reads.
                    let mut r = Reader::new(body);
                    // An early client packs both after the unpadded message ID.
                    r.skip(if conn.state.early { 40 } else { 24 + width::SESSION_KEY + 3 });
                    let (world, app_type) = (r.i32(), r.i32());
                    w.i32(world).i32(app_type);
                }
                w.i32(0); // no security
                conn.peer.send_app_plain(
                    class::MESSAGE_CLASS_LOBBY,
                    lobby::GET_WORLD_SECURITY_LEVEL_RESPONSE,
                    &w.finish(),
                );
            }
            (class::MESSAGE_CLASS_LOBBY, lobby::SET_LOCALIZATION_PARAMS) => {
                // SOCOM II will not finish logging in without this ack.
                let w = status_reply(body, status::MEDIUS_SUCCESS).finish();
                conn.peer.send_app_plain(
                    class::MESSAGE_CLASS_LOBBY,
                    lobby::SET_LOCALIZATION_PARAMS_RESPONSE,
                    &w,
                );
            }
            (class::MESSAGE_CLASS_LOBBY_EXT, lobby_ext::DNAS_SIGNATURE_POST) => {
                self.dnas_signature(conn, body);
            }
            (class::MESSAGE_CLASS_LOBBY_EXT, kind) if lobby_ext_info(conn, kind, body) => {}
            _ => self.shared.log.info(
                NAME,
                format!("unhandled message class {message_class} type {kind:#04X}: {}", hex(body)),
            ),
        }
    }
}

/// `[message ID:21][pad:3][status:4]`, the start of most replies.
pub(crate) fn status_reply(body: &[u8], code: i32) -> Writer {
    let mut w = Writer::new();
    w.bytes(&message_id(body)).pad(3).i32(code);
    w
}

/// Lobby-ext requests both MAS and MLS answer (SOCOM: Combined Assault
/// asks them right after logging in); `false` if `kind` is not one.
/// GetAccessLevelInfo gets `[...status][access level:4]` (32 bytes; see
/// [`VERIFIED_ACCOUNT`]), GetServerTime `[...status][GMT seconds:4][time
/// zone:4]` (36 bytes; zone 0 is GMT): the sizes its client consumes.
/// The access level every account gets: bit 0x2 marks it verified. SOCOM:
/// Combined Assault keeps that bit (its callback at EE 0x5D6B40) and
/// refuses friend invitations from an unverified account ("You must verify
/// your SOCOM: Combined Assault account"); retail verified accounts on its
/// community pages. Every account here counts as verified.
pub(crate) const VERIFIED_ACCOUNT: i32 = 0x2;

pub(crate) fn lobby_ext_info(conn: &mut Conn, kind: u8, body: &[u8]) -> bool {
    let mut w = status_reply(body, status::MEDIUS_SUCCESS);
    let reply = match kind {
        lobby_ext::GET_ACCESS_LEVEL_INFO => {
            w.i32(VERIFIED_ACCOUNT);
            lobby_ext::GET_ACCESS_LEVEL_INFO_RESPONSE
        }
        // Two SOCOM CA sends on the lobby whose replies are a status (28
        // bytes) and a status and a word (32 bytes); it only needs success.
        0x0B => 0x0C,
        0x33 => {
            w.i32(0);
            0x34
        }
        lobby_ext::GET_SERVER_TIME => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i32);
            w.i32(now).i32(0);
            lobby_ext::GET_SERVER_TIME_RESPONSE
        }
        _ => return false,
    };
    conn.peer.send_app_plain(class::MESSAGE_CLASS_LOBBY_EXT, reply, &w.finish());
    true
}

/// VersionServerResponse: `[message ID:21][version:56]`, no status.
pub(crate) fn version_server(conn: &mut Conn, body: &[u8]) {
    let mut w = Writer::new();
    w.bytes(&message_id(body)).string("Ps2Emulator Medius 1.0.0", width::VERSION_SERVER);
    conn.peer.send_app_plain(
        class::MESSAGE_CLASS_LOBBY,
        lobby::VERSION_SERVER_RESPONSE,
        &w.finish(),
    );
}

/// PolicyResponse: the usage policy, `[...status][text:256][end:1][pad:3]`.
pub(crate) fn policy(shared: &Shared, conn: &mut Conn, body: &[u8]) {
    let mut w = status_reply(body, status::MEDIUS_SUCCESS);
    w.string(&shared.config.eula_text, width::POLICY).u8(1).pad(3);
    conn.peer.send_app_plain(class::MESSAGE_CLASS_LOBBY, lobby::POLICY_RESPONSE, &w.finish());
}

/// Whether MAS answers this lobby message for an early client whose login
/// server is the lobby's port (SOCOM 1 connects to 10075 for both).
pub(crate) fn is_login_message(kind: u8) -> bool {
    matches!(
        kind,
        lobby::SESSION_BEGIN
            | lobby::ACCOUNT_LOGIN
            | lobby::ACCOUNT_REGISTRATION
            | lobby::ACCOUNT_LOGOUT
            | lobby::ANONYMOUS_LOGIN
            | lobby::GET_MY_IP
            | lobby::GET_WORLD_SECURITY_LEVEL
    )
}

impl Mas {
    fn session_begin(&self, conn: &mut Conn, body: &[u8], old: bool) {
        conn.state.session_key = session_key();
        conn.state.status = PlayerStatus::InAuthWorld;
        self.shared.log.info(
            NAME,
            format!("client {}: session begins, key {}", conn.peer.id, conn.state.session_key),
        );
        let mut w = Writer::new();
        w.bytes(&message_id(body));
        if old {
            w.pad(3);
        }
        w.i32(status::MEDIUS_SUCCESS).string(&conn.state.session_key, width::SESSION_KEY);
        if old {
            let short = matches!(conn.state.app_id, 10694 | 21064);
            w.pad(if short { 1 } else { 3 });
        }
        conn.peer.send_app_plain(
            class::MESSAGE_CLASS_LOBBY,
            lobby::SESSION_BEGIN_RESPONSE,
            &w.finish(),
        );
    }

    /// A login reply: `[...status][account:4][type:4][world:4][NetConnectionInfo]`.
    fn login_reply(
        &self,
        conn: &Conn,
        body: &[u8],
        code: i32,
        account: i32,
        server_key: bool,
    ) -> Vec<u8> {
        let mut w = status_reply(body, code);
        w.i32(account).i32(MASTER_ACCOUNT);
        if code == status::MEDIUS_SUCCESS {
            w.i32(DEFAULT_WORLD);
            let config = &self.shared.config;
            net_connection_info(
                &mut w,
                Some((self.shared.server_ip, config.mls_port)),
                Some((self.shared.server_ip, config.nat_port)),
                DEFAULT_WORLD,
                server_key,
                &conn.state.session_key,
                &conn.state.session_key,
            );
        } else {
            w.i32(0);
            net_connection_info(&mut w, None, None, 0, false, "", "");
        }
        w.finish()
    }

    fn account_login(&self, conn: &mut Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::MESSAGE_ID);
        let _session = r.string(width::SESSION_KEY);
        let name = r.string(width::ACCOUNT_NAME);
        let password = r.string(width::PASSWORD);
        let ip = conn.peer.address.ip();
        let outcome = {
            let mut data = self.shared.store.lock();
            let existing = data
                .account_by_name(&name)
                .map(|a| (a.account_id, a.password_hash.clone(), a.is_banned));
            match existing {
                None if self.shared.config.auto_create_accounts => {
                    let id = data.create_account(&name, hash_password(&password)).account_id;
                    self.shared.log.info(NAME, format!("created account {name:?} (id {id})"));
                    Ok((id, false))
                }
                None => Err(status::MEDIUS_ACCOUNT_NOT_FOUND),
                Some((_, hash, _)) if hash != hash_password(&password) => {
                    Err(status::MEDIUS_LOGIN_FAILED)
                }
                Some((id, _, banned)) => Ok((id, banned)),
            }
        };
        let (id, flagged) = match outcome {
            Ok(found) => found,
            Err(code) => {
                self.shared.log.warn(NAME, format!("login of {name:?} refused ({code})"));
                let reply = self.login_reply(conn, body, code, 0, false);
                conn.peer.send_app_plain(
                    class::MESSAGE_CLASS_LOBBY,
                    lobby::ACCOUNT_LOGIN_RESPONSE,
                    &reply,
                );
                return;
            }
        };
        if let Some(reason) =
            self.shared.store.ban(Some(&name), Some(ip)).or(flagged.then(|| "account flag".into()))
        {
            self.shared.log.warn(NAME, format!("login of {name:?} refused: banned ({reason})"));
            let reply = self.login_reply(conn, body, status::MEDIUS_ACCOUNT_BANNED, 0, false);
            conn.peer.send_app_plain(
                class::MESSAGE_CLASS_LOBBY,
                lobby::ACCOUNT_LOGIN_RESPONSE,
                &reply,
            );
            return;
        }
        {
            let mut data = self.shared.store.lock();
            data.sessions.insert(conn.state.session_key.clone(), id);
            if let Some(account) = data.accounts.get_mut(&id) {
                account.last_login_ms = crate::log::now_ms();
            }
            data.mark_dirty();
        }
        conn.state.account_id = Some(id);
        conn.state.account_name = name.clone();
        conn.state.status = PlayerStatus::InAuthWorld;
        self.log_dnas_check(conn, &name);
        self.shared.log.info(NAME, format!("{name:?} logged in (account {id})"));
        // The login completion must be encrypted; plaintext is parsed, then rejected.
        let reply = self.login_reply(conn, body, status::MEDIUS_SUCCESS, id, true);
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGIN_RESPONSE, &reply);
    }

    fn anonymous_login(&self, conn: &mut Conn, body: &[u8]) {
        conn.state.account_id = Some(0);
        conn.state.account_name = "Anonymous".into();
        conn.state.status = PlayerStatus::InAuthWorld;
        self.shared.log.info(NAME, format!("client {}: anonymous login", conn.peer.id));
        let reply = self.login_reply(conn, body, status::MEDIUS_SUCCESS, -1, true);
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::ANONYMOUS_LOGIN_RESPONSE, &reply);
    }

    fn register(&self, conn: &mut Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::MESSAGE_ID + width::SESSION_KEY);
        if conn.state.early {
            r.skip(2 + 4); // [pad:2][account type:4]
        }
        let name = r.string(width::ACCOUNT_NAME);
        let password = r.string(width::PASSWORD);
        let created = {
            let mut data = self.shared.store.lock();
            if data.account_by_name(&name).is_some() {
                None
            } else {
                Some(data.create_account(&name, hash_password(&password)).account_id)
            }
        };
        let (code, id) = match created {
            Some(id) => {
                self.shared.log.info(NAME, format!("registered account {name:?} (id {id})"));
                (status::MEDIUS_SUCCESS, id)
            }
            None => (status::MEDIUS_ACCOUNT_ALREADY_EXISTS, 0),
        };
        let mut w = status_reply(body, code);
        w.i32(id);
        conn.peer.send_app_plain(
            class::MESSAGE_CLASS_LOBBY,
            lobby::ACCOUNT_REGISTRATION_RESPONSE,
            &w.finish(),
        );
    }

    fn logout(&self, conn: &mut Conn, body: &[u8]) {
        self.shared.log.info(NAME, format!("{:?} logged out", conn.state.account_name));
        conn.state.account_id = None;
        conn.state.account_name.clear();
        conn.state.status = PlayerStatus::Disconnected;
        let w = status_reply(body, status::MEDIUS_SUCCESS).finish();
        conn.peer.send_app_plain(class::MESSAGE_CLASS_LOBBY, lobby::ACCOUNT_LOGOUT_RESPONSE, &w);
    }

    /// TicketLogin: any ticket is accepted (there is no ticket authority).
    fn ticket_login(&self, conn: &mut Conn, body: &[u8]) {
        let mut r = Reader::new(body);
        r.skip(width::MESSAGE_ID + width::SESSION_KEY);
        let name = if r.remaining() >= width::ACCOUNT_NAME {
            r.string(width::ACCOUNT_NAME)
        } else {
            "Player".into()
        };
        let id = {
            let mut data = self.shared.store.lock();
            let id = match data.account_by_name(&name) {
                Some(account) => account.account_id,
                None => data.create_account(&name, String::new()).account_id,
            };
            data.sessions.insert(conn.state.session_key.clone(), id);
            id
        };
        conn.state.account_id = Some(id);
        conn.state.account_name = name.clone();
        conn.state.status = PlayerStatus::InAuthWorld;
        self.shared.log.info(NAME, format!("{name:?} logged in by ticket (account {id})"));
        let reply = self.login_reply(conn, body, status::MEDIUS_SUCCESS, id, false);
        conn.peer.send_app_plain(class::MESSAGE_CLASS_LOBBY, lobby::TICKET_LOGIN_RESPONSE, &reply);
    }

    fn get_my_ip(&self, conn: &mut Conn, body: &[u8]) {
        let ip = conn.peer.ip().to_string();
        let mut w = Writer::new();
        if conn.state.early {
            // [message ID:21][address:20][pad:3][status:4]
            w.bytes(&message_id(body)).string(&ip, width::IP).pad(3).i32(status::MEDIUS_SUCCESS);
        } else {
            w = status_reply(body, status::MEDIUS_SUCCESS);
            w.string(&ip, width::IP);
        }
        conn.peer.send_app_plain(
            class::MESSAGE_CLASS_LOBBY,
            lobby::GET_MY_IP_RESPONSE,
            &w.finish(),
        );
    }

    /// DnasSignaturePost: logged with how it relates to the console's
    /// completed DNAS login (nothing is refused because of it).
    fn dnas_signature(&self, conn: &mut Conn, body: &[u8]) {
        let login = self.shared.dnas_logins.latest_from(conn.peer.address.ip());
        let relation = match &login {
            Some(login) if contains(body, &login.result) => {
                format!("matches the DNAS result of session {}", login.session)
            }
            Some(login) if !login.disc.is_empty() && contains(body, &login.disc) => {
                format!("contains the disc ID of DNAS session {}", login.session)
            }
            Some(login) => {
                format!("unrelated to DNAS session {} ({})", login.session, login.serial)
            }
            None => "no DNAS login from this address".into(),
        };
        self.shared.log.info(
            NAME,
            format!("DnasSignaturePost from {}: {} | {relation}", conn.peer.ip(), hex(body)),
        );
    }

    fn log_dnas_check(&self, conn: &Conn, name: &str) {
        let verdict = match self.shared.dnas_logins.latest_from(conn.peer.address.ip()) {
            Some(login) => {
                format!("DNAS login {} ({}) from this address", login.session, login.serial)
            }
            None => "no DNAS login from this address".into(),
        };
        self.shared.log.debug(NAME, || format!("DNAS check for {name:?}: {verdict}"));
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}
