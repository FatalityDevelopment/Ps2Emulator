//! Parsing and building the Ethernet, ARP, IPv4, UDP, TCP and ICMP headers
//! the NAT handles. Multi-byte fields are big-endian (network order).

use std::net::Ipv4Addr;

pub(crate) const ETHERTYPE_IPV4: u16 = 0x0800;
pub(crate) const ETHERTYPE_ARP: u16 = 0x0806;
pub(crate) const PROTO_ICMP: u8 = 1;
pub(crate) const PROTO_TCP: u8 = 6;
pub(crate) const PROTO_UDP: u8 = 17;

pub(crate) const TCP_FIN: u8 = 0x01;
pub(crate) const TCP_SYN: u8 = 0x02;
pub(crate) const TCP_RST: u8 = 0x04;
pub(crate) const TCP_PSH: u8 = 0x08;
pub(crate) const TCP_ACK: u8 = 0x10;

pub(crate) fn be16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

pub(crate) fn ip_at(bytes: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3])
}

/// The ones'-complement sum of `data` (padded with a zero byte), added to
/// `sum`.
fn add(mut sum: u32, data: &[u8]) -> u32 {
    let mut words = data.chunks_exact(2);
    for word in &mut words {
        sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
    }
    if let [last] = words.remainder() {
        sum += u32::from(*last) << 8;
    }
    sum
}

/// The Internet checksum of `data` on top of `sum`.
fn checksum(sum: u32, data: &[u8]) -> u16 {
    let mut sum = add(sum, data);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The TCP/UDP pseudo-header sum.
fn pseudo_header(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, length: usize) -> u32 {
    let mut sum = add(0, &source.octets());
    sum = add(sum, &destination.octets());
    sum + u32::from(protocol) + length as u32
}

/// An Ethernet frame.
pub(crate) fn ethernet(
    destination: [u8; 6],
    source: [u8; 6],
    ethertype: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(&destination);
    frame.extend_from_slice(&source);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// An ARP request or reply for IPv4 over Ethernet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Arp {
    pub(crate) op: u16,
    pub(crate) sender_mac: [u8; 6],
    pub(crate) sender_ip: Ipv4Addr,
    pub(crate) target_mac: [u8; 6],
    pub(crate) target_ip: Ipv4Addr,
}

impl Arp {
    pub(crate) const REQUEST: u16 = 1;
    pub(crate) const REPLY: u16 = 2;

    pub(crate) fn parse(packet: &[u8]) -> Option<Self> {
        if packet.len() < 28 || be16(packet, 0) != 1 || be16(packet, 2) != ETHERTYPE_IPV4 {
            return None;
        }
        if packet[4] != 6 || packet[5] != 4 {
            return None;
        }
        Some(Self {
            op: be16(packet, 6),
            sender_mac: packet[8..14].try_into().expect("6 bytes"),
            sender_ip: ip_at(packet, 14),
            target_mac: packet[18..24].try_into().expect("6 bytes"),
            target_ip: ip_at(packet, 24),
        })
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut packet = vec![0, 1, 0x08, 0x00, 6, 4];
        packet.extend_from_slice(&self.op.to_be_bytes());
        packet.extend_from_slice(&self.sender_mac);
        packet.extend_from_slice(&self.sender_ip.octets());
        packet.extend_from_slice(&self.target_mac);
        packet.extend_from_slice(&self.target_ip.octets());
        packet
    }
}

/// A parsed IPv4 packet (unfragmented).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ipv4<'a> {
    pub(crate) source: Ipv4Addr,
    pub(crate) destination: Ipv4Addr,
    pub(crate) protocol: u8,
    pub(crate) payload: &'a [u8],
}

impl<'a> Ipv4<'a> {
    /// Parses `packet`, rejecting bad headers and fragments.
    pub(crate) fn parse(packet: &'a [u8]) -> Option<Self> {
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return None;
        }
        let header = usize::from(packet[0] & 0x0f) * 4;
        let total = usize::from(be16(packet, 2));
        let fragmented = be16(packet, 6) & 0x3fff != 0; // MF or an offset
        if header < 20 || total < header || total > packet.len() || fragmented {
            return None;
        }
        Some(Self {
            source: ip_at(packet, 12),
            destination: ip_at(packet, 16),
            protocol: packet[9],
            payload: &packet[header..total],
        })
    }
}

/// An IPv4 packet (no options, don't fragment, TTL 64).
pub(crate) fn ipv4(
    source: Ipv4Addr,
    destination: Ipv4Addr,
    protocol: u8,
    payload: &[u8],
) -> Vec<u8> {
    let total = (20 + payload.len()) as u16;
    let mut packet = vec![0x45, 0];
    packet.extend_from_slice(&total.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0x40, 0, 64, protocol, 0, 0]);
    packet.extend_from_slice(&source.octets());
    packet.extend_from_slice(&destination.octets());
    let sum = checksum(0, &packet);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

/// A parsed UDP datagram.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Udp<'a> {
    pub(crate) source_port: u16,
    pub(crate) destination_port: u16,
    pub(crate) data: &'a [u8],
}

impl<'a> Udp<'a> {
    pub(crate) fn parse(datagram: &'a [u8]) -> Option<Self> {
        if datagram.len() < 8 {
            return None;
        }
        let length = usize::from(be16(datagram, 4));
        if length < 8 || length > datagram.len() {
            return None;
        }
        Some(Self {
            source_port: be16(datagram, 0),
            destination_port: be16(datagram, 2),
            data: &datagram[8..length],
        })
    }
}

/// A UDP datagram with its checksum.
pub(crate) fn udp(source: (Ipv4Addr, u16), destination: (Ipv4Addr, u16), data: &[u8]) -> Vec<u8> {
    let length = 8 + data.len();
    let mut datagram = Vec::with_capacity(length);
    datagram.extend_from_slice(&source.1.to_be_bytes());
    datagram.extend_from_slice(&destination.1.to_be_bytes());
    datagram.extend_from_slice(&(length as u16).to_be_bytes());
    datagram.extend_from_slice(&[0, 0]);
    datagram.extend_from_slice(data);
    let sum = checksum(pseudo_header(source.0, destination.0, PROTO_UDP, length), &datagram);
    // 0 means "no checksum"; an all-ones result is sent instead.
    let sum = if sum == 0 { 0xffff } else { sum };
    datagram[6..8].copy_from_slice(&sum.to_be_bytes());
    datagram
}

/// A parsed TCP segment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tcp<'a> {
    pub(crate) source_port: u16,
    pub(crate) destination_port: u16,
    pub(crate) seq: u32,
    pub(crate) ack: u32,
    pub(crate) flags: u8,
    pub(crate) window: u16,
    /// The MSS option, if present.
    pub(crate) mss: Option<u16>,
    pub(crate) data: &'a [u8],
}

impl<'a> Tcp<'a> {
    pub(crate) fn parse(segment: &'a [u8]) -> Option<Self> {
        if segment.len() < 20 {
            return None;
        }
        let header = usize::from(segment[12] >> 4) * 4;
        if header < 20 || header > segment.len() {
            return None;
        }
        let mut mss = None;
        let mut options = &segment[20..header];
        while let [kind, rest @ ..] = options {
            match *kind {
                0 => break,
                1 => options = rest,
                _ => {
                    let Some(&length) = rest.first() else { break };
                    let length = usize::from(length);
                    if length < 2 || length > options.len() {
                        break;
                    }
                    if *kind == 2 && length == 4 {
                        mss = Some(be16(options, 2));
                    }
                    options = &options[length..];
                }
            }
        }
        Some(Self {
            source_port: be16(segment, 0),
            destination_port: be16(segment, 2),
            seq: be32(segment, 4),
            ack: be32(segment, 8),
            flags: segment[13],
            window: be16(segment, 14),
            mss,
            data: &segment[header..],
        })
    }
}

/// The fields of a TCP segment to build.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TcpHeader {
    pub(crate) source: (Ipv4Addr, u16),
    pub(crate) destination: (Ipv4Addr, u16),
    pub(crate) seq: u32,
    pub(crate) ack: u32,
    pub(crate) flags: u8,
    pub(crate) window: u16,
    /// An MSS option to include (on SYNs).
    pub(crate) mss: Option<u16>,
}

/// A TCP segment with its checksum.
pub(crate) fn tcp(header: &TcpHeader, data: &[u8]) -> Vec<u8> {
    let options =
        header.mss.map_or_else(Vec::new, |mss| [&[2u8, 4][..], &mss.to_be_bytes()].concat());
    let length = 20 + options.len();
    let mut segment = Vec::with_capacity(length + data.len());
    segment.extend_from_slice(&header.source.1.to_be_bytes());
    segment.extend_from_slice(&header.destination.1.to_be_bytes());
    segment.extend_from_slice(&header.seq.to_be_bytes());
    segment.extend_from_slice(&header.ack.to_be_bytes());
    segment.extend_from_slice(&[((length / 4) as u8) << 4, header.flags]);
    segment.extend_from_slice(&header.window.to_be_bytes());
    segment.extend_from_slice(&[0, 0, 0, 0]);
    segment.extend_from_slice(&options);
    segment.extend_from_slice(data);
    let sum = checksum(
        pseudo_header(header.source.0, header.destination.0, PROTO_TCP, segment.len()),
        &segment,
    );
    segment[16..18].copy_from_slice(&sum.to_be_bytes());
    segment
}

/// An ICMP message with its checksum.
pub(crate) fn icmp(kind: u8, code: u8, rest: &[u8]) -> Vec<u8> {
    let mut message = vec![kind, code, 0, 0];
    message.extend_from_slice(rest);
    let sum = checksum(0, &message);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    message
}

/// Whether `checksum` over `data` (with a pseudo-header sum) verifies.
#[cfg(test)]
pub(crate) fn verifies(sum: u32, data: &[u8]) -> bool {
    checksum(sum, data) == 0
}

#[cfg(test)]
pub(crate) fn pseudo(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, length: usize) -> u32 {
    pseudo_header(source, destination, protocol, length)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 100);
    const B: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);

    #[test]
    fn built_headers_verify_and_parse_back() {
        let packet = ipv4(A, B, PROTO_UDP, &udp((A, 1234), (B, 53), b"query"));
        assert!(verifies(0, &packet[..20]), "IP header checksum");
        let ip = Ipv4::parse(&packet).unwrap();
        assert_eq!((ip.source, ip.destination, ip.protocol), (A, B, PROTO_UDP));
        assert!(verifies(pseudo(A, B, PROTO_UDP, ip.payload.len()), ip.payload));
        let datagram = Udp::parse(ip.payload).unwrap();
        assert_eq!((datagram.source_port, datagram.destination_port), (1234, 53));
        assert_eq!(datagram.data, b"query");

        let header = TcpHeader {
            source: (B, 80),
            destination: (A, 4000),
            seq: 7,
            ack: 9,
            flags: TCP_SYN | TCP_ACK,
            window: 8192,
            mss: Some(1460),
        };
        let segment = tcp(&header, b"x");
        assert!(verifies(pseudo(B, A, PROTO_TCP, segment.len()), &segment));
        let parsed = Tcp::parse(&segment).unwrap();
        assert_eq!((parsed.seq, parsed.ack, parsed.flags, parsed.window), (7, 9, 0x12, 8192));
        assert_eq!((parsed.mss, parsed.data), (Some(1460), &b"x"[..]));
    }

    #[test]
    fn malformed_and_fragmented_packets_are_rejected() {
        let mut packet = ipv4(A, B, PROTO_UDP, &[0; 8]);
        assert!(Ipv4::parse(&packet[..19]).is_none());
        packet[6] = 0x20; // more fragments
        assert!(Ipv4::parse(&packet).is_none());
        assert!(Udp::parse(&[0, 1, 0, 2, 0, 40, 0, 0]).is_none(), "length past the end");
        assert!(Tcp::parse(&[0; 19]).is_none());
        let arp = Arp { op: 1, sender_mac: [1; 6], sender_ip: A, target_mac: [0; 6], target_ip: B };
        assert_eq!(Arp::parse(&arp.encode()), Some(arp));
    }
}
