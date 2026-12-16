//! The DNS server for real consoles (standalone mode; inside the emulator
//! the NAT gateway answers): the DNAS and Medius names (and the configured
//! mappings) resolve to this server, everything else is forwarded to a
//! public resolver or refused.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use tokio::{net::UdpSocket, time::timeout};

use crate::{Shared, status::Probe, traffic::Direction};

const NAME: &str = "DNS";
const UPSTREAM: &str = "8.8.8.8:53";
const TYPE_A: u16 = 1;
const REFUSED: u8 = 5;

/// A query's name, type and where its question ends.
pub(crate) fn question(query: &[u8]) -> Option<(String, u16, usize)> {
    if query.len() < 12 {
        return None;
    }
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let length = usize::from(*query.get(at)?);
        if length == 0 {
            at += 1;
            break;
        }
        if length & 0xC0 != 0 {
            return None; // questions are not compressed
        }
        labels.push(String::from_utf8_lossy(query.get(at + 1..at + 1 + length)?).into_owned());
        at += 1 + length;
    }
    let kind = u16::from_be_bytes(query.get(at..at + 2)?.try_into().ok()?);
    Some((labels.join("."), kind, at + 4))
}

/// An answer to `query` (whose question ends at `end`) with `address`,
/// or no records when there is none.
pub(crate) fn answer(query: &[u8], end: usize, address: Option<Ipv4Addr>) -> Vec<u8> {
    let mut reply = query[..end].to_vec();
    reply[2] = 0x80 | (query[2] & 0x01);
    reply[3] = 0x80;
    reply[4..12].copy_from_slice(&[0, 1, 0, u8::from(address.is_some()), 0, 0, 0, 0]);
    if let Some(address) = address {
        reply.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        reply.extend_from_slice(&address.octets());
    }
    reply
}

/// REFUSED for `query`.
pub(crate) fn refused(query: &[u8], end: usize) -> Vec<u8> {
    let mut reply = query[..end].to_vec();
    reply[2] = 0x80 | (query[2] & 0x01);
    reply[3] = REFUSED;
    reply[4..12].copy_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    reply
}

async fn forward(query: &[u8]) -> Option<Vec<u8>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    socket.send_to(query, UPSTREAM).await.ok()?;
    let mut buffer = vec![0u8; 1500];
    let (n, _) = timeout(Duration::from_secs(3), socket.recv_from(&mut buffer)).await.ok()?.ok()?;
    buffer.truncate(n);
    Some(buffer)
}

pub(crate) async fn serve(
    socket: UdpSocket,
    shared: Arc<Shared>,
    probe: Arc<Probe>,
    rules: ps2_net::Services,
) {
    let socket = Arc::new(socket);
    let rules = Arc::new(rules);
    let mut buffer = [0u8; 1500];
    loop {
        let Ok((n, client)) = socket.recv_from(&mut buffer).await else { continue };
        probe.received(n);
        shared.record_datagram(&socket, client, Direction::ToServer, &buffer[..n]);
        let query = buffer[..n].to_vec();
        let (socket, shared, probe, rules) =
            (Arc::clone(&socket), Arc::clone(&shared), Arc::clone(&probe), Arc::clone(&rules));
        tokio::spawn(
            async move { respond(&socket, client, &query, &shared, &probe, &rules).await },
        );
    }
}

async fn respond(
    socket: &UdpSocket,
    client: SocketAddr,
    query: &[u8],
    shared: &Shared,
    probe: &Probe,
    rules: &ps2_net::Services,
) {
    let Some((name, kind, end)) = question(query) else { return };
    probe.request();
    let reply = if let Some(address) = rules.resolve(&name) {
        let address = (kind == TYPE_A).then_some(address);
        if let Some(address) = address {
            shared.log.info(NAME, format!("{client}: {name} → {address}"));
        }
        answer(query, end, address)
    } else if shared.config.dns_forward_unknown {
        match forward(query).await {
            Some(reply) => reply,
            None => return,
        }
    } else {
        shared.log.debug(NAME, || format!("{client}: {name} refused"));
        refused(query, end)
    };
    if let Ok(sent) = socket.send_to(&reply, client).await {
        probe.sent(sent);
        shared.record_datagram(socket, client, Direction::ToClient, &reply[..sent]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.extend_from_slice(&[0, 0, 1, 0, 1]);
        q
    }

    #[test]
    fn answers_and_refusals_keep_the_question() {
        let q = query("gate1.us.dnas.playstation.org");
        let (name, kind, end) = question(&q).unwrap();
        assert_eq!((name.as_str(), kind, end), ("gate1.us.dnas.playstation.org", 1, q.len()));
        let a = answer(&q, end, Some(Ipv4Addr::new(10, 0, 0, 2)));
        assert_eq!(&a[..4], &[0x12, 0x34, 0x81, 0x80]);
        assert_eq!(&a[6..8], &[0, 1], "one answer");
        assert_eq!(&a[a.len() - 4..], &[10, 0, 0, 2]);
        let r = refused(&q, end);
        assert_eq!(r[3] & 0x0F, REFUSED);
        assert_eq!(r.len(), q.len());
    }
}
