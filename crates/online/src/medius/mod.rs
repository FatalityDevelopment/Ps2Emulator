//! The Medius servers (SOCOM II era, Medius v108): MUIS lists the
//! universe, MAS logs players in, MLS is the lobby (chat, rooms, games,
//! friends, clans, stats), DME relays game traffic, and NAT tells
//! consoles their public address.

pub(crate) mod base;
pub(crate) mod dme;
pub(crate) mod io;
pub(crate) mod mas;
pub(crate) mod mls;
pub(crate) mod muis;
pub(crate) mod scert;
pub(crate) mod store;
pub(crate) mod types;
pub(crate) mod world;

use std::net::Ipv4Addr;

use io::{Writer, width};

/// `NetAddressType` values.
mod address_type {
    pub(crate) const NONE: i32 = 0;
    pub(crate) const EXTERNAL: i32 = 1;
    pub(crate) const NAT_SERVICE: i32 = 3;
}
/// `NetConnectionType::ClientServerTCP`.
const CLIENT_SERVER_TCP: i32 = 1;

/// A fresh 16-character session key.
pub(crate) fn session_key() -> String {
    crate::crypto::hex(&crate::crypto::random::<8>())
}

/// A NetAddress: `[type:4][address:16][port:4]`.
pub(crate) fn net_address(w: &mut Writer, kind: i32, address: Option<(Ipv4Addr, u16)>) {
    match address {
        Some((ip, port)) => {
            w.i32(kind).string(&ip.to_string(), width::NET_ADDRESS).u32(u32::from(port))
        }
        None => w.i32(address_type::NONE).pad(width::NET_ADDRESS).u32(0),
    };
}

/// The v108 NetConnectionInfo: `[type:4][lobby address:24][NAT address:24]
/// [world:4][server RSA key:64][session key:17][access key:17][pad:2]`
/// (156 bytes; the 2-byte pad is what SOCOM II accepted).
pub(crate) fn net_connection_info(
    w: &mut Writer,
    lobby: Option<(Ipv4Addr, u16)>,
    nat: Option<(Ipv4Addr, u16)>,
    world: i32,
    server_key: bool,
    session_key: &str,
    access_key: &str,
) {
    let kind = if lobby.is_some() { CLIENT_SERVER_TCP } else { 0 };
    w.i32(kind);
    net_address(w, address_type::EXTERNAL, lobby);
    net_address(w, address_type::NAT_SERVICE, nat);
    w.i32(world);
    if server_key {
        w.bytes(&scert::rsa::SERVER.public());
    } else {
        w.pad(64);
    }
    w.string(session_key, width::SESSION_KEY).string(access_key, width::ACCESS_KEY).pad(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_connection_info_is_156_bytes() {
        let mut w = Writer::new();
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        net_connection_info(
            &mut w,
            Some((ip, 10075)),
            Some((ip, 10069)),
            1,
            true,
            "ABCDEF0123456789",
            "ABCDEF0123456789",
        );
        let bytes = w.finish();
        assert_eq!(bytes.len(), 156);
        assert_eq!(&bytes[..4], &[1, 0, 0, 0]);
        assert_eq!(&bytes[8..19], b"192.0.2.1\0\0");
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 10075);
    }
}
