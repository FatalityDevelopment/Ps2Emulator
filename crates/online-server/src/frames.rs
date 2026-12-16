//! The servers' own traffic as Ethernet frames, for the `Network`
//! service's capture.
//!
//! The servers see payloads on host sockets, not frames, so each payload
//! becomes the frame a wire between the console and the server would have
//! carried: Ethernet, IPv4 and TCP or UDP with valid checksums, the real
//! client and server addresses and ports, and for TCP a three-way
//! handshake when a connection is accepted, sequence and acknowledgement
//! numbers that count every byte each way, payloads cut to 1460-byte
//! segments and a FIN exchange when it closes. Frames from the console are
//! [`CaptureDirection::Tx`] (`NET_TX`), frames to it
//! [`CaptureDirection::Rx`] (`NET_RX`), as the emulator's own capture
//! names them from the console's side. Payloads over IPv6 are skipped.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

use ps2_dev9::{Capture, CaptureDirection};
use ps2_online::traffic::{Direction, Event, Flow, Tap, Transport};

/// The MAC address the frames give every server.
pub(crate) const SERVER_MAC: [u8; 6] = [0x02, 0x50, 0x53, 0x32, 0x00, 0x01];
/// The most payload one synthesized TCP segment carries (Ethernet MTU
/// less the IPv4 and TCP headers).
const MSS: usize = 1460;
/// The most payload one UDP frame carries; longer datagrams are cut.
const MAX_UDP: usize = 65_507;
const ETHERTYPE_IPV4: u16 = 0x0800;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const TTL: u8 = 64;
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
/// The window every synthesized segment advertises.
const WINDOW: u16 = 0xffff;

/// The client's MAC address: locally administered, with its IPv4 address.
fn client_mac(ip: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = ip.octets();
    [0x02, 0x00, a, b, c, d]
}

/// `address` as IPv4, if it is (an IPv4-mapped IPv6 address counts).
fn v4(address: SocketAddr) -> Option<SocketAddrV4> {
    match address.ip() {
        IpAddr::V4(ip) => Some(SocketAddrV4::new(ip, address.port())),
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map(|ip| SocketAddrV4::new(ip, address.port())),
    }
}

/// The ones'-complement sum of `data` added to `sum`.
fn add(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for pair in &mut chunks {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let [last] = chunks.remainder() {
        sum += u32::from(*last) << 8;
    }
    sum
}

/// The Internet checksum of `data` with `sum` already added.
fn checksum(sum: u32, data: &[u8]) -> u16 {
    let mut sum = add(sum, data);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The TCP/UDP pseudo-header's sum.
fn pseudo(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, length: usize) -> u32 {
    let sum = add(add(0, &source.octets()), &destination.octets());
    sum + u32::from(protocol) + length as u32
}

/// One TCP connection's next sequence number each way.
#[derive(Debug, Clone, Copy)]
struct Sequence {
    /// The next byte the client sends.
    client: u32,
    /// The next byte the server sends.
    server: u32,
}

/// Builds the frames and keeps the capture queue.
#[derive(Debug, Default)]
pub(crate) struct Frames {
    /// The capture queue and its counters.
    pub(crate) capture: Capture,
    connections: HashMap<(SocketAddrV4, SocketAddrV4), Sequence>,
    /// The next IPv4 identification.
    ip_id: u16,
    /// Varies each connection's initial sequence numbers.
    isn: u32,
}

impl Frames {
    /// Records `event` on `flow` as frames.
    pub(crate) fn record(&mut self, flow: &Flow, event: Event<'_>) {
        let (Some(client), Some(server)) = (v4(flow.client), v4(flow.server)) else { return };
        match (flow.transport, event) {
            (Transport::Udp, Event::Data(direction, data)) => {
                self.udp(client, server, direction, &data[..data.len().min(MAX_UDP)]);
            }
            (Transport::Udp, _) => {}
            (Transport::Tcp, Event::Opened) => self.open(client, server),
            (Transport::Tcp, Event::Data(direction, data)) => {
                self.tcp_data(client, server, direction, data);
            }
            (Transport::Tcp, Event::Closed) => self.close(client, server),
        }
    }

    /// The handshake: SYN, SYN-ACK, ACK.
    fn open(&mut self, client: SocketAddrV4, server: SocketAddrV4) {
        let sequence = self.start(client, server);
        let (c, s) = (sequence.client.wrapping_sub(1), sequence.server.wrapping_sub(1));
        self.tcp(client, server, Direction::ToServer, c, 0, SYN, &[]);
        self.tcp(client, server, Direction::ToClient, s, c.wrapping_add(1), SYN | ACK, &[]);
        self.tcp(
            client,
            server,
            Direction::ToServer,
            c.wrapping_add(1),
            s.wrapping_add(1),
            ACK,
            &[],
        );
    }

    /// A new connection's sequence numbers (each one past its SYN).
    fn start(&mut self, client: SocketAddrV4, server: SocketAddrV4) -> Sequence {
        let clock = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        self.isn = self.isn.wrapping_add(0x0101_0101) ^ clock;
        let sequence = Sequence {
            client: self.isn.wrapping_add(1),
            server: self.isn.rotate_left(16).wrapping_add(1),
        };
        self.connections.insert((client, server), sequence);
        sequence
    }

    fn tcp_data(
        &mut self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        direction: Direction,
        data: &[u8],
    ) {
        let mut sequence = match self.connections.get(&(client, server)) {
            Some(sequence) => *sequence,
            None => self.start(client, server),
        };
        for segment in data.chunks(MSS) {
            let (seq, ack) = match direction {
                Direction::ToServer => (&mut sequence.client, sequence.server),
                Direction::ToClient => (&mut sequence.server, sequence.client),
            };
            let at = *seq;
            *seq = at.wrapping_add(segment.len() as u32);
            self.tcp(client, server, direction, at, ack, PSH | ACK, segment);
        }
        self.connections.insert((client, server), sequence);
    }

    /// The close: FIN from the server, FIN from the client, the last ACK.
    fn close(&mut self, client: SocketAddrV4, server: SocketAddrV4) {
        let Some(Sequence { client: c, server: s }) = self.connections.remove(&(client, server))
        else {
            return;
        };
        self.tcp(client, server, Direction::ToClient, s, c, FIN | ACK, &[]);
        self.tcp(client, server, Direction::ToServer, c, s.wrapping_add(1), FIN | ACK, &[]);
        self.tcp(
            client,
            server,
            Direction::ToClient,
            s.wrapping_add(1),
            c.wrapping_add(1),
            ACK,
            &[],
        );
    }

    /// Source and destination for `direction`.
    fn ends(
        client: SocketAddrV4,
        server: SocketAddrV4,
        direction: Direction,
    ) -> (SocketAddrV4, SocketAddrV4) {
        match direction {
            Direction::ToServer => (client, server),
            Direction::ToClient => (server, client),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tcp(
        &mut self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        direction: Direction,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) {
        let (from, to) = Self::ends(client, server, direction);
        let mut segment = Vec::with_capacity(20 + data.len());
        segment.extend_from_slice(&from.port().to_be_bytes());
        segment.extend_from_slice(&to.port().to_be_bytes());
        segment.extend_from_slice(&seq.to_be_bytes());
        segment.extend_from_slice(&if flags & ACK != 0 { ack } else { 0 }.to_be_bytes());
        segment.push(5 << 4); // 20-byte header
        segment.push(flags);
        segment.extend_from_slice(&WINDOW.to_be_bytes());
        segment.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent pointer
        segment.extend_from_slice(data);
        let sum = checksum(pseudo(*from.ip(), *to.ip(), PROTO_TCP, segment.len()), &segment);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());
        self.emit(client, server, direction, PROTO_TCP, &segment);
    }

    fn udp(
        &mut self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        direction: Direction,
        data: &[u8],
    ) {
        let (from, to) = Self::ends(client, server, direction);
        let length = 8 + data.len();
        let mut datagram = Vec::with_capacity(length);
        datagram.extend_from_slice(&from.port().to_be_bytes());
        datagram.extend_from_slice(&to.port().to_be_bytes());
        datagram.extend_from_slice(&(length as u16).to_be_bytes());
        datagram.extend_from_slice(&[0, 0]);
        datagram.extend_from_slice(data);
        let sum = match checksum(pseudo(*from.ip(), *to.ip(), PROTO_UDP, length), &datagram) {
            0 => 0xffff, // 0 means "no checksum"
            sum => sum,
        };
        datagram[6..8].copy_from_slice(&sum.to_be_bytes());
        self.emit(client, server, direction, PROTO_UDP, &datagram);
    }

    /// Wraps `payload` in IPv4 and Ethernet and records the frame.
    fn emit(
        &mut self,
        client: SocketAddrV4,
        server: SocketAddrV4,
        direction: Direction,
        protocol: u8,
        payload: &[u8],
    ) {
        let (from, to) = Self::ends(client, server, direction);
        let (client_mac, server_mac) = (client_mac(*client.ip()), SERVER_MAC);
        let (source_mac, destination_mac, captured) = match direction {
            Direction::ToServer => (client_mac, server_mac, CaptureDirection::Tx),
            Direction::ToClient => (server_mac, client_mac, CaptureDirection::Rx),
        };
        let total = 20 + payload.len();
        let mut frame = Vec::with_capacity(14 + total);
        frame.extend_from_slice(&destination_mac);
        frame.extend_from_slice(&source_mac);
        frame.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let header = 14;
        frame.extend_from_slice(&[0x45, 0]);
        frame.extend_from_slice(&(total as u16).to_be_bytes());
        frame.extend_from_slice(&self.ip_id.to_be_bytes());
        self.ip_id = self.ip_id.wrapping_add(1);
        frame.extend_from_slice(&[0x40, 0, TTL, protocol, 0, 0]); // don't fragment
        frame.extend_from_slice(&from.ip().octets());
        frame.extend_from_slice(&to.ip().octets());
        let sum = checksum(0, &frame[header..header + 20]);
        frame[header + 10..header + 12].copy_from_slice(&sum.to_be_bytes());
        frame.extend_from_slice(payload);
        self.capture.record(captured, &frame);
    }
}

/// The tap the servers report to.
#[derive(Debug, Default)]
pub(crate) struct Recorder(pub(crate) Mutex<Frames>);

impl Recorder {
    /// The frames, locked.
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Frames> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Tap for Recorder {
    fn record(&self, flow: &Flow, event: Event<'_>) {
        self.lock().record(flow, event);
    }
}

#[cfg(test)]
mod tests {
    use ps2_dev9::{CapturedPacket, DirectionFilter, dissect};

    use super::*;

    fn flow(transport: Transport) -> Flow {
        Flow {
            transport,
            client: "192.168.1.20:5123".parse().unwrap(),
            server: "192.168.1.5:10075".parse().unwrap(),
        }
    }

    fn frames(events: &[(Transport, Event<'_>)]) -> Vec<CapturedPacket> {
        let mut frames = Frames::default();
        frames.capture.enable(DirectionFilter::Both, 0);
        for (transport, event) in events {
            frames.record(&flow(*transport), *event);
        }
        frames.capture.drain(1000)
    }

    fn be32(frame: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(frame[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn a_connection_has_a_handshake_counted_data_and_a_close() {
        let captured = frames(&[
            (Transport::Tcp, Event::Opened),
            (Transport::Tcp, Event::Data(Direction::ToServer, b"hello")),
            (Transport::Tcp, Event::Data(Direction::ToClient, b"hi")),
            (Transport::Tcp, Event::Data(Direction::ToServer, b"!")),
            (Transport::Tcp, Event::Closed),
        ]);
        assert_eq!(captured.len(), 9);
        let flags: Vec<u8> = captured.iter().map(|p| p.data[14 + 20 + 13]).collect();
        assert_eq!(
            flags,
            [SYN, SYN | ACK, ACK, PSH | ACK, PSH | ACK, PSH | ACK, FIN | ACK, FIN | ACK, ACK]
        );
        let directions: Vec<_> = captured.iter().map(|p| p.direction).collect();
        use CaptureDirection::{Rx, Tx};
        assert_eq!(directions, [Tx, Rx, Tx, Tx, Rx, Tx, Rx, Tx, Rx]);
        let seq = |i: usize| be32(&captured[i].data, 14 + 20 + 4);
        let ack = |i: usize| be32(&captured[i].data, 14 + 20 + 8);
        // The client's bytes: SYN, then "hello" and "!" back to back.
        assert_eq!(seq(3), seq(0).wrapping_add(1));
        assert_eq!(seq(5), seq(3).wrapping_add(5));
        // The server acknowledges what the client sent before it.
        assert_eq!(ack(4), seq(3).wrapping_add(5));
        assert_eq!(seq(4), seq(1).wrapping_add(1));
        assert_eq!(ack(5), seq(4).wrapping_add(2));
        // Addresses, ports and payload as a dissector reads them.
        let data = &captured[3].data;
        assert_eq!(&data[14 + 12..14 + 16], &[192, 168, 1, 20]);
        assert_eq!(&data[14 + 16..14 + 20], &[192, 168, 1, 5]);
        assert_eq!(&data[14 + 20 + 20..], b"hello");
        let summary = dissect(data);
        assert!(summary.contains("192.168.1.20") && summary.contains("10075"), "{summary}");
    }

    #[test]
    fn checksums_verify() {
        let captured = frames(&[
            (Transport::Tcp, Event::Data(Direction::ToClient, b"odd")),
            (Transport::Udp, Event::Data(Direction::ToServer, b"query")),
        ]);
        for packet in &captured {
            let ip = &packet.data[14..34];
            assert_eq!(checksum(0, ip), 0, "IPv4 header");
            let (source, destination) =
                (Ipv4Addr::from(be32(ip, 12)), Ipv4Addr::from(be32(ip, 16)));
            let rest = &packet.data[34..];
            assert_eq!(checksum(pseudo(source, destination, ip[9], rest.len()), rest), 0);
        }
        let udp = &captured[1].data;
        assert_eq!(udp[14 + 9], PROTO_UDP);
        assert_eq!(&udp[34 + 8..], b"query");
    }

    #[test]
    fn long_payloads_are_cut_to_segments() {
        let big = vec![7u8; MSS * 2 + 10];
        let captured = frames(&[(Transport::Tcp, Event::Data(Direction::ToClient, &big))]);
        let sizes: Vec<usize> = captured.iter().map(|p| p.data.len() - 54).collect();
        assert_eq!(sizes, [MSS, MSS, 10]);
        let seq = |i: usize| be32(&captured[i].data, 14 + 20 + 4);
        assert_eq!(seq(1), seq(0).wrapping_add(MSS as u32));
    }
}
