//! MUIS, the Medius Universe Information Server: the first server SOCOM II
//! contacts. After three anti-cheat rounds it sends the universe entry
//! (where MAS is, the patch level) and the universe news.

use std::sync::Arc;

use super::{
    base::{Conn, Handler, Options, message_id},
    io::Reader,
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
        let universe = (message_class == class::MESSAGE_CLASS_LOBBY_EXT
            && kind == lobby_ext::GET_UNIVERSE_EXTRA_INFO)
            || (message_class == class::MESSAGE_CLASS_LOBBY && kind == lobby::GET_UNIVERSE);
        if !universe {
            self.shared
                .log
                .debug(NAME, || format!("unhandled class {message_class} type {kind:#04X}"));
            return;
        }
        let mut r = Reader::new(body);
        conn.state.muis_message_id = message_id(body);
        r.skip(21);
        conn.state.muis_info_type = if r.remaining() >= 4 { r.u32() } else { u32::MAX };
        conn.state.muis_lobby_ext = message_class == class::MESSAGE_CLASS_LOBBY_EXT;
        self.shared.log.info(NAME, format!("client {}: GetUniverse", conn.peer.id));
        if conn.state.muis_round == 0 {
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
        let mut news = vec![0u8; 0x120];
        news[..21].copy_from_slice(&id[..21]);
        put(&mut news, 0x1C, 256, &config.universe_news);
        news[0x11C] = 1; // end of news
        conn.peer.send_app(class::MESSAGE_CLASS_LOBBY, lobby::UNIVERSE_NEWS_RESPONSE, &news);
    }
}
