//! The Medius NAT helper (UDP): answers a console with the address and
//! port it was seen from, `[ip:4][port:2 BE]`, so it can tell other
//! players where to reach it.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use tokio::net::UdpSocket;

use crate::{Shared, status::Probe, traffic::Direction};

pub(crate) const NAME: &str = "NAT";
pub(crate) const EARLY_NAME: &str = "NAT (SOCOM 1)";
/// The UDP port SOCOM 1 has built in for its voice chat's query (EE
/// 0x003511D4); later games are told [`crate::Config::nat_port`].
pub(crate) const EARLY_PORT: u16 = 10070;

/// The reply to a datagram from `from`.
pub(crate) fn reply(from: SocketAddr) -> [u8; 6] {
    let ip = match from.ip() {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
    };
    let mut out = [0u8; 6];
    out[..4].copy_from_slice(&ip.octets());
    out[4..].copy_from_slice(&from.port().to_be_bytes());
    out
}

pub(crate) async fn serve(socket: UdpSocket, shared: Arc<Shared>, probe: Arc<Probe>) {
    let mut buffer = [0u8; 2048];
    loop {
        let (n, from) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            Err(error) => {
                // Windows reports an earlier send's ICMP unreachable here; carry on.
                shared.log.debug(NAME, || format!("receive failed: {error}"));
                continue;
            }
        };
        probe.received(n);
        shared.record_datagram(&socket, from, Direction::ToServer, &buffer[..n]);
        // Short datagrams and the console's own 0xD4-terminated probes get no answer.
        if n < 4 || buffer[n - 1] == 0xD4 {
            continue;
        }
        probe.request();
        let answer = reply(from);
        shared.log.debug(NAME, || format!("echo to {from}"));
        match socket.send_to(&answer, from).await {
            Ok(sent) => {
                probe.sent(sent);
                shared.record_datagram(&socket, from, Direction::ToClient, &answer[..sent]);
            }
            Err(error) => shared.log.warn(NAME, format!("send to {from} failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_is_ip_then_big_endian_port() {
        let from: SocketAddr = "10.1.2.3:10070".parse().unwrap();
        assert_eq!(reply(from), [10, 1, 2, 3, 0x27, 0x56]);
    }
}
