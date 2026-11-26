//! A one-line-per-layer text summary of an Ethernet frame (PINE
//! `MsgNetDisassemble`), in the format of the PCSX2 fork Code Designer
//! uses.

use std::fmt::Write;

fn mac(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn ip(bytes: &[u8]) -> String {
    format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])
}

fn be16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

/// Summarizes `frame`, ending each line with `\n`.
pub fn dissect(frame: &[u8]) -> String {
    if frame.len() < 14 {
        return "[Packet too short to dissect]".to_owned();
    }
    let ethertype = be16(frame, 12);
    let payload = &frame[14..];
    let mut out = format!(
        "[Ethernet] dst={} src={} type=0x{ethertype:04X}\n",
        mac(&frame[..6]),
        mac(&frame[6..12])
    );
    match ethertype {
        0x0806 => arp(payload, &mut out),
        0x0800 => ipv4(payload, &mut out),
        _ => {
            let _ = writeln!(
                out,
                "[Unknown EtherType 0x{ethertype:04X}] {} bytes payload",
                payload.len()
            );
        }
    }
    out
}

fn arp(packet: &[u8], out: &mut String) {
    if packet.len() < 8 {
        return;
    }
    let op = be16(packet, 6);
    let name = match op {
        1 => "request",
        2 => "reply",
        _ => "?",
    };
    let (hardware, protocol) = (usize::from(packet[4]), usize::from(packet[5]));
    let field = |at: usize, len: usize, format: fn(&[u8]) -> String, valid: bool| {
        packet.get(at..at + len).filter(|_| valid).map_or_else(|| "?".to_owned(), format)
    };
    let sender_hw = field(8, hardware, mac, hardware == 6);
    let sender_ip = field(8 + hardware, protocol, ip, protocol == 4);
    let target_hw = field(8 + hardware + protocol, hardware, mac, hardware == 6);
    let target_ip = field(8 + 2 * hardware + protocol, protocol, ip, protocol == 4);
    let _ = writeln!(
        out,
        "[ARP] op={op} ({name}) sender={sender_hw}/{sender_ip} target={target_hw}/{target_ip}"
    );
}

fn ipv4(packet: &[u8], out: &mut String) {
    if packet.len() < 20 {
        out.push_str("[IPv4] (header too short)\n");
        return;
    }
    let protocol = packet[9];
    let name = match protocol {
        1 => "ICMP",
        2 => "IGMP",
        6 => "TCP",
        17 => "UDP",
        _ => "?",
    };
    let _ = writeln!(
        out,
        "[IPv4] src={} dst={} proto={protocol} ({name}) ttl={} len={}",
        ip(&packet[12..16]),
        ip(&packet[16..20]),
        packet[8],
        packet.len()
    );
    // The payload ends where the IP total length says (Ethernet pads short
    // frames), within what was captured.
    let header = (usize::from(packet[0] & 0x0f) * 4).max(20);
    let end = usize::from(be16(packet, 2)).clamp(header, packet.len().max(header));
    let Some(payload) = packet.get(header..end.min(packet.len())) else { return };
    match protocol {
        1 if payload.len() >= 4 => {
            let _ = writeln!(out, "[ICMP] type={} code={}", payload[0], payload[1]);
        }
        6 if payload.len() >= 20 => tcp(payload, out),
        17 if payload.len() >= 8 => {
            let data = usize::from(be16(payload, 4)).min(payload.len()).saturating_sub(8);
            let _ = writeln!(
                out,
                "[UDP] src={} dst={} payload={data}B",
                be16(payload, 0),
                be16(payload, 2)
            );
        }
        _ => {}
    }
}

fn tcp(segment: &[u8], out: &mut String) {
    let flags = segment[13];
    let names: Vec<&str> =
        [(0x02, "SYN"), (0x10, "ACK"), (0x01, "FIN"), (0x04, "RST"), (0x08, "PSH"), (0x20, "URG")]
            .into_iter()
            .filter(|&(bit, _)| flags & bit != 0)
            .map(|(_, name)| name)
            .collect();
    let flags = if names.is_empty() { "none".to_owned() } else { names.join(" ") };
    let header = usize::from(segment[12] >> 4) * 4;
    let _ = writeln!(
        out,
        "[TCP] src={} dst={} seq={} ack={} flags=[{flags}] win={} payload={}B",
        be16(segment, 0),
        be16(segment, 2),
        be32(segment, 4),
        be32(segment, 8),
        be16(segment, 14),
        segment.len().saturating_sub(header)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS2: [u8; 6] = [0x00, 0x04, 0x1f, 0x82, 0x30, 0x31];

    fn ethernet(ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut frame = [[0xff; 6], PS2].concat();
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn ipv4_packet(protocol: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet =
            vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, protocol, 0, 0, 10, 0, 0, 2, 8, 8, 8, 8];
        packet.extend_from_slice(payload);
        let length = packet.len() as u16;
        packet[2..4].copy_from_slice(&length.to_be_bytes());
        packet
    }

    #[test]
    fn short_frames_and_unknown_types() {
        assert_eq!(dissect(&[0; 13]), "[Packet too short to dissect]");
        assert_eq!(
            dissect(&ethernet(0x86dd, &[0; 40])),
            "[Ethernet] dst=FF:FF:FF:FF:FF:FF src=00:04:1F:82:30:31 type=0x86DD\n\
             [Unknown EtherType 0x86DD] 40 bytes payload\n"
        );
        assert!(dissect(&ethernet(0x0800, &[0x45; 10])).ends_with("[IPv4] (header too short)\n"));
    }

    #[test]
    fn arp_requests() {
        let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
        arp.extend_from_slice(&PS2);
        arp.extend_from_slice(&[10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 10, 0, 0, 1]);
        assert!(dissect(&ethernet(0x0806, &arp)).ends_with(
            "[ARP] op=1 (request) sender=00:04:1F:82:30:31/10.0.0.2 target=00:00:00:00:00:00/10.0.0.1\n"
        ));
    }

    #[test]
    fn ip_layers() {
        let udp = ipv4_packet(17, &[0x04, 0xd2, 0, 53, 0, 12, 0, 0, 1, 2, 3, 4]);
        let mut frame = ethernet(0x0800, &udp);
        frame.resize(60, 0); // Ethernet padding is not payload
        let text = dissect(&frame);
        assert!(text.contains("[IPv4] src=10.0.0.2 dst=8.8.8.8 proto=17 (UDP) ttl=64 len=46\n"));
        assert!(text.ends_with("[UDP] src=1234 dst=53 payload=4B\n"), "{text}");

        let mut segment =
            vec![0, 80, 0x13, 0x88, 0, 0, 0, 1, 0, 0, 0, 2, 0x50, 0x12, 0x10, 0, 0, 0, 0, 0];
        segment.extend_from_slice(b"hi");
        let text = dissect(&ethernet(0x0800, &ipv4_packet(6, &segment)));
        assert!(
            text.ends_with(
                "[TCP] src=80 dst=5000 seq=1 ack=2 flags=[SYN ACK] win=4096 payload=2B\n"
            )
        );
        let text = dissect(&ethernet(0x0800, &ipv4_packet(1, &[8, 0, 0, 0])));
        assert!(text.contains("proto=1 (ICMP)") && text.ends_with("[ICMP] type=8 code=0\n"));
    }
}
