//! MUIS, the Medius Universe Information Server: the first server SOCOM II
//! contacts. After three anti-cheat rounds it sends the universe entry
//! (where MAS is, the patch level) and the universe news.
//!
//! Newer clients (v > 108) get the answer at once. SOCOM: Combined Assault
//! asks with GetUniverseInformation (lobby 0xC8) and reads the SVO URL
//! (lobby ext 0x1E), the universe's variable information (lobby ext 0x11)
//! and the same news (lobby 0xC9).

use std::sync::Arc;

use super::{
    base::{Conn, Handler, Options, message_id},
    io::{Reader, Writer},
    scert::{Packet, context},
    types::{class, lobby, lobby_ext, rt},
};
use crate::Shared;

const NAME: &str = "MUIS";

pub(crate) struct Muis {
    pub(crate) shared: Arc<Shared>,
}

fn put(dst: &mut [u8], at: usize, width: usize, text: &str) {
    for (i, c) in text.chars().take(width.saturating_sub(1)).enumerate() {
        dst[at + i] = if c.is_ascii() { c as u8 } else { b'?' };
    }
}

fn put_i32(dst: &mut [u8], at: usize, value: i32) {
    dst[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

impl Handler for Muis {
    fn name(&self) -> &'static str {
        NAME
    }

    fn options(&self) -> Options {
        Options { cryptkey_game: true, ..Options::default() }
    }

    fn on_medius(&self, conn: &mut Conn, message_class: u8, kind: u8, body: &[u8]) {
        let status_list =
            message_class == class::MESSAGE_CLASS_LOBBY && kind == lobby::GET_UNIVERSE_INFORMATION;
        let universe = status_list
            || (message_class == class::MESSAGE_CLASS_LOBBY_EXT
                && kind == lobby_ext::GET_UNIVERSE_EXTRA_INFO)
            || (message_class == class::MESSAGE_CLASS_LOBBY && kind == lobby::GET_UNIVERSE);
        if !universe {
            self.shared.log.info(NAME, format!("unhandled class {message_class} type {kind:#04X}"));
            return;
        }
        let newer = conn.state.medius_version > 108;
        let mut r = Reader::new(body);
        conn.state.muis_message_id = message_id(body);
        // [message ID:21], then the info filter (GetUniverseInformation pads
        // the ID to 24, then [filter:4][character encoding:4][language:4]).
        r.skip(if status_list { 24 } else { 21 });
        conn.state.muis_info_type = if r.remaining() >= 4 { r.u32() } else { u32::MAX };
        conn.state.muis_lobby_ext = message_class == class::MESSAGE_CLASS_LOBBY_EXT;
        conn.state.muis_status_list = status_list;
        self.shared.log.info(
            NAME,
            format!(
                "client {}: GetUniverse (class {message_class} type {kind:#04X}, filter {:#X})",
                conn.peer.id, conn.state.muis_info_type
            ),
        );
        if newer {
            self.universe(conn);
        } else if conn.state.muis_round == 0 {
            conn.state.muis_round = 1;
            cheat_query(conn);
        }
    }

    fn on_cheat_response(&self, conn: &mut Conn, _payload: &[u8]) {
        if conn.state.muis_round == 0 {
            return;
        }
        conn.state.muis_round += 1;
        match conn.state.muis_round {
            2 => {
                conn.peer.send(
                    Packet::new(rt::SERVER_MEMORY_POKE, vec![0; 14]),
                    context::SERVER_SESSION,
                );
                cheat_query(conn);
            }
            3 => cheat_query(conn),
            4 => self.universe(conn),
            _ => {}
        }
    }
}

fn cheat_query(conn: &mut Conn) {
    conn.peer.send(Packet::new(rt::SERVER_CHEAT_QUERY, vec![0; 13]), context::SERVER_SESSION);
}

impl Muis {
    /// The universe entry (0x338 bytes, laid out for SOCOM II's parser at
    /// EE 0x0031AE88) and the universe news (0x120 bytes), both encrypted.
    fn universe(&self, conn: &mut Conn) {
        let shared = &self.shared;
        let config = &shared.config;
        let ip = shared.server_ip.to_string();
        shared.log.info(
            NAME,
            format!("client {}: universe sent, MAS at {ip}:{}", conn.peer.id, config.mas_port),
        );
        let id = &conn.state.muis_message_id;
        if conn.state.muis_status_list {
            let filter = conn.state.muis_info_type;
            if filter & info::SVO_URL != 0 {
                let mut w = Writer::new();
                w.bytes(&id[..21]).bytes(&counted_string(&svo_url(shared)));
                conn.peer.send_app(
                    class::MESSAGE_CLASS_LOBBY_EXT,
                    lobby_ext::UNIVERSE_SVO_URL_RESPONSE,
                    &w.finish(),
                );
            }
            conn.peer.send_app(
                class::MESSAGE_CLASS_LOBBY_EXT,
                lobby_ext::UNIVERSE_VARIABLE_INFORMATION_RESPONSE,
                &variable_information(shared, id, filter),
            );
            self.news(conn);
            return;
        }
        let mut entry = vec![0u8; 0x338];
        entry[..21].copy_from_slice(&id[..21]);
        put(&mut entry, 0x01C, 128, &config.universe_name);
        put(&mut entry, 0x09C, 128, &ip);
        put_i32(&mut entry, 0x11C, i32::from(config.mas_port));
        put(&mut entry, 0x120, 256, &config.universe_description);
        put_i32(&mut entry, 0x220, 1);
        put_i32(&mut entry, 0x224, shared.store.lock().presence.len() as i32);
        put_i32(&mut entry, 0x228, config.max_clients.max(1) as i32);
        entry[0x2B4] = 1; // connect to MAS
        let version = config.universe_patch_version.trim();
        if !version.is_empty() {
            let url = config.patch_url(&ip, config.patch_port);
            put(&mut entry, 0x2B5, 128, &format!("{version} {url}"));
        }
        entry[0x335] = 1; // end of list
        if conn.state.muis_lobby_ext {
            conn.peer.send_app(
                class::MESSAGE_CLASS_LOBBY_EXT,
                lobby_ext::UNIVERSE_STATUS_LIST_EXTRA_INFO_RESPONSE,
                &entry,
            );
        } else {
            conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::GET_UNIVERSE_RESPONSE, &entry);
        }
        self.news(conn);
    }

    /// The universe news (0x120 bytes).
    fn news(&self, conn: &mut Conn) {
        let config = &self.shared.config;
        let id = &conn.state.muis_message_id;
        let mut news = vec![0u8; 0x120];
        news[..21].copy_from_slice(&id[..21]);
        put(&mut news, 0x1C, 256, &config.universe_news);
        news[0x11C] = 1; // end of news
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::UNIVERSE_NEWS_RESPONSE, &news);
    }
}

/// The universe info filter's bits (MediusUniverseVariableInformationInfoFilter).
mod info {
    pub(super) const ID: u32 = 1 << 2;
    pub(super) const NAME: u32 = 1 << 3;
    pub(super) const DNS: u32 = 1 << 4;
    pub(super) const DESCRIPTION: u32 = 1 << 5;
    pub(super) const STATUS: u32 = 1 << 6;
    pub(super) const BILLING: u32 = 1 << 7;
    pub(super) const EXTRA_INFO: u32 = 1 << 8;
    pub(super) const SVO_URL: u32 = 1 << 9;
}

/// The SVO URL: the index of [`crate::svo`] on the patch HTTP server.
/// A string as SOCOM: Combined Assault's serializer reads one (EE
/// 0x00827928): its length with the closing NUL, in one byte below 128 or
/// as `[0x80 | high][low]`, then the bytes and the NUL.
pub(crate) fn counted_string(text: &str) -> Vec<u8> {
    let bytes = &text.as_bytes()[..text.len().min(0x7FFD)];
    let length = bytes.len() + 1;
    let mut out = if length < 0x80 {
        vec![length as u8]
    } else {
        vec![0x80 | (length >> 8) as u8, length as u8]
    };
    out.extend_from_slice(bytes);
    out.push(0);
    out
}

fn svo_url(shared: &Shared) -> String {
    crate::svo::index_url(&shared.server_ip.to_string(), shared.config.patch_port)
}

/// The universe's variable information as SOCOM: Combined Assault parses it
/// (EE 0x0086BB90), packed: `[message ID:21][status:4][filter:4]`, then
/// for each bit of `filter`: ID `[id:4]`, NAME `[128]`, DNS `[128][port:4]`,
/// DESCRIPTION `[256]`, STATUS `[status:4][users:4][max users:4]`, BILLING
/// `[8][128]`, EXTRA_INFO `[128]` (SVO_URL came in its own message), then
/// `[end of list:1]`. The filter is echoed: the client keeps it as the
/// fields it now has.
fn variable_information(shared: &Shared, id: &[u8], filter: u32) -> Vec<u8> {
    let config = &shared.config;
    let mut w = Writer::new();
    w.bytes(&id[..21]).i32(0).u32(filter);
    if filter & info::ID != 0 {
        w.i32(1);
    }
    if filter & info::NAME != 0 {
        w.string(&config.universe_name, 128);
    }
    if filter & info::DNS != 0 {
        w.string(&shared.server_ip.to_string(), 128).i32(i32::from(config.mas_port));
    }
    if filter & info::DESCRIPTION != 0 {
        w.string(&config.universe_description, 256);
    }
    if filter & info::STATUS != 0 {
        w.i32(1)
            .i32(shared.store.lock().presence.len() as i32)
            .i32(config.max_clients.max(1) as i32);
    }
    if filter & info::BILLING != 0 {
        w.string("", 8).string("", 128);
    }
    if filter & info::EXTRA_INFO != 0 {
        w.string("", 128);
    }
    w.u8(1);
    w.finish()
}

#[cfg(test)]
mod tests {
    #[test]
    fn counted_strings_carry_their_length() {
        assert_eq!(super::counted_string("ab"), [3, b'a', b'b', 0]);
        let long = "x".repeat(200);
        let out = super::counted_string(&long);
        assert_eq!(&out[..2], &[0x80, 201]);
        assert_eq!(out.len(), 2 + 201);
    }
}
