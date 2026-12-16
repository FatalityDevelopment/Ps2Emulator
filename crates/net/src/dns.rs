//! The DNS server: answers `A` queries with the host's resolver, or with
//! the address a [`Services`] rule gives the name. With
//! [`Services::online_server`] it asks that server's DNS first (a
//! standalone `ps2-online`), answering its loopback addresses with the
//! gateway's, and the host's resolver only when it does not answer.
//!
//! Resolving can block, so it runs on a thread per query; the NAT sends
//! the reply when [`Resolver::finished`] returns it.

use std::{
    net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

use crate::Services;

const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;
const TTL_SECONDS: u32 = 60;
/// Response, recursion desired and available.
const FLAGS_ANSWER: u16 = 0x8180;
/// Rcode 3: no such name.
const NO_SUCH_NAME: u16 = 3;
const FORMAT_ERROR: u16 = 1;
/// How long the online server's DNS has to answer.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(2);

/// A question: the name, its wire form, type and class.
struct Question {
    name: String,
    wire: Vec<u8>,
    kind: u16,
    class: u16,
}

/// Parses the single question of `query`.
fn question(query: &[u8]) -> Option<Question> {
    if query.len() < 12 || query[2] & 0x80 != 0 || u16::from_be_bytes([query[4], query[5]]) != 1 {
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
        if length > 63 {
            return None; // compression is not used in questions
        }
        labels.push(String::from_utf8_lossy(query.get(at + 1..at + 1 + length)?).into_owned());
        at += 1 + length;
    }
    let tail = query.get(at..at + 4)?;
    Some(Question {
        name: labels.join("."),
        wire: query[12..at].to_vec(),
        kind: u16::from_be_bytes([tail[0], tail[1]]),
        class: u16::from_be_bytes([tail[2], tail[3]]),
    })
}

/// The response to `query` with `addresses` (`None`: the name does not
/// exist).
fn response(query: &[u8], question: &Question, addresses: Option<&[Ipv4Addr]>) -> Vec<u8> {
    let addresses = addresses.unwrap_or_default();
    let mut reply = query[..2].to_vec();
    let rd = u16::from(query[2] & 1) << 8;
    let rcode = if addresses.is_empty() && question.kind == TYPE_A { NO_SUCH_NAME } else { 0 };
    reply.extend_from_slice(&((FLAGS_ANSWER & !0x0100) | rd | rcode).to_be_bytes());
    for count in [1, addresses.len() as u16, 0, 0] {
        reply.extend_from_slice(&count.to_be_bytes());
    }
    reply.extend_from_slice(&question.wire);
    reply.extend_from_slice(&question.kind.to_be_bytes());
    reply.extend_from_slice(&question.class.to_be_bytes());
    for address in addresses {
        reply.extend_from_slice(&[0xc0, 12]); // the name, by pointer
        reply.extend_from_slice(&TYPE_A.to_be_bytes());
        reply.extend_from_slice(&CLASS_IN.to_be_bytes());
        reply.extend_from_slice(&TTL_SECONDS.to_be_bytes());
        reply.extend_from_slice(&4u16.to_be_bytes());
        reply.extend_from_slice(&address.octets());
    }
    reply
}

/// Where a name in a message at `at` ends (labels, or a pointer).
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *message.get(at)?;
        match length {
            0 => return Some(at + 1),
            _ if length & 0xc0 == 0xc0 => return Some(at + 2),
            _ => at += 1 + usize::from(length),
        }
    }
}

/// The `A` records of a DNS reply, or `None` when it says the name does
/// not exist (or is not a reply).
fn reply_addresses(reply: &[u8]) -> Option<Vec<Ipv4Addr>> {
    let be16 = |at: usize| Some(u16::from_be_bytes([*reply.get(at)?, *reply.get(at + 1)?]));
    if reply.len() < 12 || reply[2] & 0x80 == 0 || u16::from(reply[3] & 0x0f) == NO_SUCH_NAME {
        return None;
    }
    let mut at = 12;
    for _ in 0..be16(4)? {
        at = skip_name(reply, at)? + 4;
    }
    let mut addresses = Vec::new();
    for _ in 0..be16(6)? {
        at = skip_name(reply, at)?;
        let (kind, length) = (be16(at)?, usize::from(be16(at + 8)?));
        let data = reply.get(at + 10..at + 10 + length)?;
        if kind == TYPE_A && length == 4 {
            addresses.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
        }
        at += 10 + length;
    }
    Some(addresses)
}

/// Asks `server`'s DNS (port 53) `query`; `None` if it does not answer.
fn forward(query: &[u8], server: Ipv4Addr) -> Option<Vec<u8>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.set_read_timeout(Some(FORWARD_TIMEOUT)).ok()?;
    socket.send_to(query, (server, 53)).ok()?;
    let mut buffer = [0u8; 1500];
    loop {
        let (length, _) = socket.recv_from(&mut buffer).ok()?;
        if length >= 2 && buffer[..2] == query[..2] {
            return Some(buffer[..length].to_vec());
        }
    }
}

/// The IPv4 addresses of `name`, or `None` if it does not resolve.
fn resolve(name: &str) -> Option<Vec<Ipv4Addr>> {
    let addresses: Vec<Ipv4Addr> = (name, 0)
        .to_socket_addrs()
        .ok()?
        .filter_map(|address| match address {
            SocketAddr::V4(v4) => Some(*v4.ip()),
            SocketAddr::V6(_) => None,
        })
        .collect();
    (!addresses.is_empty()).then_some(addresses)
}

/// A finished query: the reply and who asked (the PS2's address and port).
pub(crate) struct Answer {
    pub(crate) client: (Ipv4Addr, u16),
    pub(crate) reply: Vec<u8>,
}

/// Queries being resolved.
pub(crate) struct Resolver {
    channel: Channel,
    /// Names answered without asking the host.
    services: Services,
    /// The gateway: what the online server's loopback answers become.
    gateway: Ipv4Addr,
}

/// The finished queries.
struct Channel {
    done: Receiver<Answer>,
    sender: Sender<Answer>,
}

impl Default for Channel {
    fn default() -> Self {
        let (sender, done) = mpsc::channel();
        Self { done, sender }
    }
}

impl Resolver {
    /// A resolver that answers the names `services` covers itself, on
    /// the network whose gateway is `gateway`.
    pub(crate) fn new(services: Services, gateway: Ipv4Addr) -> Self {
        Self { channel: Channel::default(), services, gateway }
    }

    /// Starts answering `query` from `client`. A query that is not one
    /// question is answered at once with a format error.
    pub(crate) fn query(&self, query: &[u8], client: (Ipv4Addr, u16)) {
        let Some(question) = question(query) else {
            if query.len() >= 12 {
                let mut reply = query[..12].to_vec();
                reply[2] = 0x80 | (query[2] & 1);
                reply[3] = FORMAT_ERROR as u8;
                reply[4..12].fill(0);
                let _ = self.channel.sender.send(Answer { client, reply });
            }
            return;
        };
        if let Some(address) = self.services.resolve(&question.name) {
            let addresses = if question.kind == TYPE_A { vec![address] } else { Vec::new() };
            let reply = response(query, &question, Some(&addresses));
            let _ = self.channel.sender.send(Answer { client, reply });
            return;
        }
        let query = query.to_vec();
        let sender = self.channel.sender.clone();
        let (online_server, gateway) = (self.services.online_server, self.gateway);
        let lookup = move || {
            if let Some(reply) = online_server.and_then(|server| forward(&query, server)) {
                let gateway = |a: Ipv4Addr| if a.is_loopback() { gateway } else { a };
                let addresses = reply_addresses(&reply)
                    .map(|addresses| addresses.into_iter().map(gateway).collect::<Vec<_>>());
                let reply = response(&query, &question, addresses.as_deref());
                let _ = sender.send(Answer { client, reply });
                return;
            }
            let addresses = if question.kind == TYPE_A && question.class == CLASS_IN {
                resolve(&question.name)
            } else {
                Some(Vec::new()) // other types: no records
            };
            let reply = response(&query, &question, addresses.as_deref());
            let _ = sender.send(Answer { client, reply });
        };
        if thread::Builder::new().name("dns".into()).spawn(lookup).is_err() {
            // No thread: the client will retry.
        }
    }

    /// A finished query, if any.
    pub(crate) fn finished(&self) -> Option<Answer> {
        self.channel.done.try_recv().ok()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A recursive query for `name`, type `kind`.
    pub(crate) fn query(name: &str, kind: u16) -> Vec<u8> {
        let mut query = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            query.push(label.len() as u8);
            query.extend_from_slice(label.as_bytes());
        }
        query.push(0);
        query.extend_from_slice(&kind.to_be_bytes());
        query.extend_from_slice(&CLASS_IN.to_be_bytes());
        query
    }

    #[test]
    fn answers_carry_the_question_and_addresses() {
        let q = query("example.test", TYPE_A);
        let parsed = question(&q).unwrap();
        assert_eq!(parsed.name, "example.test");
        let reply = response(&q, &parsed, Some(&[Ipv4Addr::new(1, 2, 3, 4)]));
        assert_eq!(&reply[..4], &[0x12, 0x34, 0x81, 0x80]);
        assert_eq!(&reply[4..12], &[0, 1, 0, 1, 0, 0, 0, 0]);
        assert_eq!(&reply[12..12 + q.len() - 12], &q[12..]);
        assert_eq!(&reply[reply.len() - 4..], &[1, 2, 3, 4]);
        let missing = response(&q, &parsed, None);
        assert_eq!(missing[3] & 0x0f, NO_SUCH_NAME as u8);
    }

    #[test]
    fn service_names_are_answered_without_the_host() {
        let services = Services {
            names: vec![("dnas.playstation.org".into(), Ipv4Addr::new(192, 0, 2, 1))],
            ..Services::default()
        };
        let resolver = Resolver::new(services, Ipv4Addr::new(192, 0, 2, 1));
        resolver.query(&query("gate1.us.dnas.playstation.org", TYPE_A), (Ipv4Addr::LOCALHOST, 9));
        let answer = resolver.finished().expect("answered at once");
        assert_eq!(&answer.reply[answer.reply.len() - 4..], &[192, 0, 2, 1]);
    }

    #[test]
    fn localhost_resolves_on_a_thread() {
        let resolver = Resolver::new(Services::default(), Ipv4Addr::new(192, 0, 2, 1));
        resolver.query(&query("localhost", TYPE_A), (Ipv4Addr::new(192, 0, 2, 100), 5000));
        let answer = loop {
            if let Some(answer) = resolver.finished() {
                break answer;
            }
            thread::yield_now();
        };
        assert_eq!(answer.client.1, 5000);
        assert_eq!(&answer.reply[answer.reply.len() - 4..], &[127, 0, 0, 1]);
    }

    #[test]
    fn replies_give_their_a_records() {
        let q = query("mls.pdonline.scea.com", TYPE_A);
        let parsed = question(&q).unwrap();
        let both = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(10, 0, 0, 5)];
        assert_eq!(reply_addresses(&response(&q, &parsed, Some(&both))), Some(both.to_vec()));
        assert_eq!(reply_addresses(&response(&q, &parsed, None)), None);
        assert_eq!(reply_addresses(&q), None, "a query is not a reply");
    }

    #[test]
    fn names_in_replies_may_be_pointers_or_labels() {
        // A CNAME (its name a pointer, its data labels) before the A record.
        let mut reply = query("a.test", TYPE_A);
        reply[2] = 0x81;
        reply[3] = 0x80;
        reply[7] = 2;
        reply.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 8]);
        reply.extend_from_slice(&[1, b'b', 4, b't', b'e', b's', b't', 0]);
        reply.extend_from_slice(&[1, b'b', 0xc0, 14, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 9, 8, 7, 6]);
        assert_eq!(reply_addresses(&reply), Some(vec![Ipv4Addr::new(9, 8, 7, 6)]));
    }

    #[test]
    fn without_an_answer_from_the_online_server_the_host_resolves() {
        // Nothing listens on port 53 of this loopback address.
        let services =
            Services { online_server: Some(Ipv4Addr::new(127, 0, 0, 77)), ..Services::default() };
        let resolver = Resolver::new(services, Ipv4Addr::new(192, 0, 2, 1));
        resolver.query(&query("localhost", TYPE_A), (Ipv4Addr::new(192, 0, 2, 100), 5000));
        let answer = loop {
            if let Some(answer) = resolver.finished() {
                break answer;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(&answer.reply[answer.reply.len() - 4..], &[127, 0, 0, 1]);
    }
}
