//! Packet capture for tools (PINE `MsgNetCapture` and friends): traffic
//! counters, and a bounded queue of the frames that pass a direction and a
//! [`CaptureFilter`].
//!
//! Follows the PCSX2 fork Code Designer uses (`NetCapture.cpp`): counters
//! run whether or not capture is on, a full queue counts the frame as
//! dropped, and disabling capture empties the queue.

use std::{collections::VecDeque, time::SystemTime};

/// Queue length used when a client asks for 0.
const DEFAULT_QUEUE: u16 = 1000;
const ETHERNET_HEADER: usize = 14;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const IP_ICMP: u8 = 1;
const IP_TCP: u8 = 6;
const IP_UDP: u8 = 17;

/// Which way a frame went, as seen from the PS2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDirection {
    /// Sent by the PS2.
    Tx = 0,
    /// Received by the PS2.
    Rx = 1,
}

/// Which directions are captured (PINE's `direction` byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectionFilter {
    /// Both (0).
    #[default]
    Both,
    /// Only frames the PS2 sends (1).
    TxOnly,
    /// Only frames the PS2 receives (2).
    RxOnly,
}

impl DirectionFilter {
    /// From PINE's encoding; unknown values capture both directions.
    pub fn from_byte(value: u8) -> Self {
        match value {
            1 => Self::TxOnly,
            2 => Self::RxOnly,
            _ => Self::Both,
        }
    }

    fn passes(self, direction: CaptureDirection) -> bool {
        match self {
            Self::Both => true,
            Self::TxOnly => direction == CaptureDirection::Tx,
            Self::RxOnly => direction == CaptureDirection::Rx,
        }
    }
}

/// A protocol to capture ([`CaptureFilter::Protocol`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// Everything (0).
    All,
    /// IPv4 TCP (1).
    Tcp,
    /// IPv4 UDP (2).
    Udp,
    /// IPv4 ICMP (3).
    Icmp,
    /// ARP (4).
    Arp,
    /// UDP to or from port 53 (5).
    Dns,
    /// UDP to or from ports 67/68 (6).
    Dhcp,
    /// Any other value: passes everything, as in PCSX2.
    Other(u8),
}

impl Protocol {
    /// From PINE's encoding.
    pub fn from_byte(value: u8) -> Self {
        match value {
            0 => Self::All,
            1 => Self::Tcp,
            2 => Self::Udp,
            3 => Self::Icmp,
            4 => Self::Arp,
            5 => Self::Dns,
            6 => Self::Dhcp,
            other => Self::Other(other),
        }
    }
}

/// What the capture keeps (PINE `MsgNetSetFilter`). Frames too short for
/// an Ethernet header always pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureFilter {
    /// Every frame (type 0).
    #[default]
    None,
    /// By protocol (type 1).
    Protocol(Protocol),
    /// IPv4 TCP or UDP with this source or destination port (type 2).
    Port(u16),
    /// IPv4 with this source or destination address (type 3).
    Ip([u8; 4]),
}

impl CaptureFilter {
    /// Whether `frame` passes.
    pub fn passes(&self, frame: &[u8]) -> bool {
        if *self == Self::None || frame.len() < ETHERNET_HEADER {
            return true;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        let ip = &frame[ETHERNET_HEADER..];
        let is_ipv4 = ethertype == ETHERTYPE_IPV4;
        match *self {
            Self::None | Self::Protocol(Protocol::All | Protocol::Other(_)) => true,
            Self::Protocol(Protocol::Arp) => ethertype == ETHERTYPE_ARP,
            // PCSX2 checks the whole frame against 20 bytes here.
            Self::Protocol(_) if !is_ipv4 || frame.len() < 20 => false,
            Self::Protocol(protocol) => match protocol {
                Protocol::Tcp => ip.get(9) == Some(&IP_TCP),
                Protocol::Udp => ip.get(9) == Some(&IP_UDP),
                Protocol::Icmp => ip.get(9) == Some(&IP_ICMP),
                Protocol::Dns | Protocol::Dhcp => {
                    let Some((source, destination)) = ports(ip, &[IP_UDP]) else { return false };
                    let wanted: &[u16] = if protocol == Protocol::Dns { &[53] } else { &[67, 68] };
                    wanted.contains(&source) || wanted.contains(&destination)
                }
                Protocol::All | Protocol::Arp | Protocol::Other(_) => unreachable!("matched above"),
            },
            Self::Port(_) | Self::Ip(_) if !is_ipv4 || frame.len() < 34 => false,
            Self::Port(port) => {
                ports(ip, &[IP_TCP, IP_UDP]).is_some_and(|(s, d)| s == port || d == port)
            }
            Self::Ip(address) => ip[12..16] == address || ip[16..20] == address,
        }
    }
}

/// The source and destination ports of the IPv4 packet `ip` if its
/// protocol is one of `protocols` and the ports are present.
fn ports(ip: &[u8], protocols: &[u8]) -> Option<(u16, u16)> {
    if !protocols.contains(ip.get(9)?) {
        return None;
    }
    let header = usize::from(ip[0] & 0x0f) * 4;
    let ports = ip.get(header..header + 4)?;
    Some((u16::from_be_bytes([ports[0], ports[1]]), u16::from_be_bytes([ports[2], ports[3]])))
}

/// A captured frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedPacket {
    /// Which way it went.
    pub direction: CaptureDirection,
    /// When it was captured, in microseconds since the Unix epoch.
    pub timestamp_us: u64,
    /// The Ethernet frame.
    pub data: Vec<u8>,
}

/// Counters reported by PINE `MsgNetGetStats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureStats {
    /// Frames the PS2 sent.
    pub tx_packets: u32,
    /// Frames the PS2 received.
    pub rx_packets: u32,
    /// Bytes the PS2 sent.
    pub tx_bytes: u64,
    /// Bytes the PS2 received.
    pub rx_bytes: u64,
    /// Frames waiting in the capture queue.
    pub queued: u16,
    /// Frames that passed the filter but found the queue full.
    pub dropped: u32,
}

/// Traffic counters and the capture queue.
#[derive(Debug, Clone, Default)]
pub struct Capture {
    enabled: bool,
    directions: DirectionFilter,
    limit: u16,
    filter: CaptureFilter,
    queue: VecDeque<CapturedPacket>,
    stats: CaptureStats,
}

impl Capture {
    /// Starts capturing `directions`, keeping up to `limit` frames (0:
    /// 1000).
    pub fn enable(&mut self, directions: DirectionFilter, limit: u16) {
        self.directions = directions;
        self.limit = if limit == 0 { DEFAULT_QUEUE } else { limit };
        self.enabled = true;
    }

    /// Stops capturing and empties the queue.
    pub fn disable(&mut self) {
        self.enabled = false;
        self.queue.clear();
    }

    /// Whether capture is on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Replaces the filter.
    pub fn set_filter(&mut self, filter: CaptureFilter) {
        self.filter = filter;
    }

    /// Takes up to `max` captured frames, oldest first.
    pub fn drain(&mut self, max: u16) -> Vec<CapturedPacket> {
        let count = self.queue.len().min(usize::from(max));
        self.queue.drain(..count).collect()
    }

    /// The oldest captured frame, left in the queue.
    pub fn oldest(&self) -> Option<&CapturedPacket> {
        self.queue.front()
    }

    /// Takes the oldest captured frame.
    pub fn take_oldest(&mut self) -> Option<CapturedPacket> {
        self.queue.pop_front()
    }

    /// Current counters.
    pub fn stats(&self) -> CaptureStats {
        CaptureStats { queued: self.queue.len().min(0xffff) as u16, ..self.stats }
    }

    /// Records `frame` going `direction`.
    pub fn record(&mut self, direction: CaptureDirection, frame: &[u8]) {
        if frame.is_empty() {
            return;
        }
        let (packets, bytes) = match direction {
            CaptureDirection::Tx => (&mut self.stats.tx_packets, &mut self.stats.tx_bytes),
            CaptureDirection::Rx => (&mut self.stats.rx_packets, &mut self.stats.rx_bytes),
        };
        *packets = packets.wrapping_add(1);
        *bytes = bytes.wrapping_add(frame.len() as u64);
        if !self.enabled || !self.directions.passes(direction) || !self.filter.passes(frame) {
            return;
        }
        if self.queue.len() >= usize::from(self.limit) {
            self.stats.dropped = self.stats.dropped.wrapping_add(1);
            return;
        }
        let timestamp_us = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_micros() as u64);
        self.queue.push_back(CapturedPacket { direction, timestamp_us, data: frame.to_vec() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Ethernet + IPv4 frame with `protocol`, ports and addresses.
    fn ipv4(protocol: u8, source_port: u16, destination_port: u16) -> Vec<u8> {
        let mut frame = vec![0u8; 14 + 20 + 8];
        frame[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        frame[14] = 0x45;
        frame[14 + 9] = protocol;
        frame[14 + 12..14 + 16].copy_from_slice(&[10, 0, 0, 1]);
        frame[14 + 16..14 + 20].copy_from_slice(&[10, 0, 0, 2]);
        frame[34..36].copy_from_slice(&source_port.to_be_bytes());
        frame[36..38].copy_from_slice(&destination_port.to_be_bytes());
        frame
    }

    fn arp() -> Vec<u8> {
        let mut frame = vec![0u8; 42];
        frame[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        frame
    }

    #[test]
    fn filters_match_pcsx2() {
        let dns = ipv4(IP_UDP, 1234, 53);
        let dhcp = ipv4(IP_UDP, 68, 67);
        let http = ipv4(IP_TCP, 80, 5000);
        let ping = ipv4(IP_ICMP, 0, 0);
        let by = |protocol| CaptureFilter::Protocol(Protocol::from_byte(protocol));
        assert!(by(1).passes(&http) && !by(1).passes(&dns));
        assert!(by(2).passes(&dns) && !by(2).passes(&http));
        assert!(by(3).passes(&ping) && !by(3).passes(&arp()));
        assert!(by(4).passes(&arp()) && !by(4).passes(&dns));
        assert!(by(5).passes(&dns) && !by(5).passes(&dhcp));
        assert!(by(6).passes(&dhcp) && !by(6).passes(&dns));
        assert!(by(0).passes(&arp()) && by(9).passes(&arp()));
        assert!(CaptureFilter::Port(80).passes(&http));
        assert!(!CaptureFilter::Port(80).passes(&ping), "no ports on ICMP");
        assert!(CaptureFilter::Ip([10, 0, 0, 2]).passes(&dns));
        assert!(!CaptureFilter::Ip([10, 0, 0, 3]).passes(&dns));
        assert!(!CaptureFilter::Ip([0; 4]).passes(&arp()));
        assert!(CaptureFilter::Port(1).passes(&[0; 13]), "too short to parse");
    }

    #[test]
    fn counters_run_and_the_queue_is_bounded() {
        let mut capture = Capture::default();
        capture.record(CaptureDirection::Tx, &[1; 60]);
        assert_eq!(capture.stats().tx_packets, 1, "counted while disabled");
        assert_eq!(capture.stats().queued, 0);

        capture.enable(DirectionFilter::RxOnly, 2);
        for _ in 0..3 {
            capture.record(CaptureDirection::Rx, &[2; 64]);
        }
        capture.record(CaptureDirection::Tx, &[3; 64]);
        let stats = capture.stats();
        assert_eq!((stats.rx_packets, stats.rx_bytes, stats.tx_packets), (3, 192, 2));
        assert_eq!((stats.queued, stats.dropped), (2, 1));
        let drained = capture.drain(1);
        assert_eq!(drained.len(), 1);
        assert_eq!((drained[0].direction, drained[0].data.len()), (CaptureDirection::Rx, 64));
        capture.disable();
        assert_eq!(capture.stats().queued, 0, "disabling empties the queue");
    }
}
