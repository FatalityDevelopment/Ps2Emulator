//! The NAT end to end: a fake PS2 exchanges frames with [`Sockets`] while
//! real host sockets on the loopback interface play the internet.

use std::{
    io::{Read, Write},
    net::{TcpListener, UdpSocket},
    time::Instant,
};

use super::*;
use crate::{
    nat::GATEWAY_MAC,
    packet::{
        Arp, ETHERTYPE_ARP, ETHERTYPE_IPV4, Ipv4, PROTO_ICMP, PROTO_TCP, PROTO_UDP, TCP_ACK,
        TCP_FIN, TCP_PSH, TCP_SYN, Tcp, TcpHeader, Udp, ethernet, icmp, ipv4, tcp, udp,
    },
};

const PS2_MAC: [u8; 6] = ps2_dev9::DEFAULT_MAC;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Ps2 {
    backend: Sockets,
    config: Config,
}

impl Ps2 {
    fn new() -> Self {
        Self::with(Services::default())
    }

    fn with(services: Services) -> Self {
        let config = Config::default();
        Self { backend: Sockets::start_with(config, services).unwrap(), config }
    }

    fn ip(&self) -> Ipv4Addr {
        self.config.ps2
    }

    fn gateway(&self) -> Ipv4Addr {
        self.config.gateway
    }

    fn send_ip(&mut self, destination: Ipv4Addr, protocol: u8, payload: &[u8]) {
        let packet = ipv4(self.ip(), destination, protocol, payload);
        self.backend.send(&ethernet(GATEWAY_MAC, PS2_MAC, ETHERTYPE_IPV4, &packet));
    }

    fn send_tcp(
        &mut self,
        port: u16,
        remote: (Ipv4Addr, u16),
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) {
        let header = TcpHeader {
            source: (self.ip(), port),
            destination: remote,
            seq,
            ack,
            flags,
            window: 8192,
            mss: (flags & TCP_SYN != 0).then_some(1460),
        };
        self.send_ip(remote.0, PROTO_TCP, &tcp(&header, data));
    }

    /// The next frame for which `pick` returns something.
    fn expect<T>(&mut self, mut pick: impl FnMut(&[u8]) -> Option<T>) -> T {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            match self.backend.recv() {
                Some(frame) => {
                    assert_eq!(&frame[6..12], &GATEWAY_MAC, "from the gateway");
                    if let Some(found) = pick(&frame) {
                        return found;
                    }
                }
                None => thread::sleep(Duration::from_millis(1)),
            }
        }
        panic!("no matching frame within {TIMEOUT:?}");
    }

    /// The next IPv4 packet's protocol and payload.
    fn expect_ip(&mut self, protocol: u8) -> (Ipv4Addr, Vec<u8>) {
        self.expect(|frame| {
            let packet = Ipv4::parse(&frame[14..])?;
            (packet.protocol == protocol).then(|| (packet.source, packet.payload.to_vec()))
        })
    }

    /// The next TCP segment: (seq, ack, flags, data).
    fn expect_tcp(&mut self) -> (u32, u32, u8, Vec<u8>) {
        let (_, segment) = self.expect_ip(PROTO_TCP);
        let segment = Tcp::parse(&segment).unwrap();
        (segment.seq, segment.ack, segment.flags, segment.data.to_vec())
    }
}

#[test]
fn arp_and_ping_reach_the_gateway() {
    let mut ps2 = Ps2::new();
    let request = Arp {
        op: Arp::REQUEST,
        sender_mac: PS2_MAC,
        sender_ip: ps2.ip(),
        target_mac: [0; 6],
        target_ip: ps2.gateway(),
    };
    ps2.backend.send(&ethernet([0xff; 6], PS2_MAC, ETHERTYPE_ARP, &request.encode()));
    let reply = ps2.expect(|frame| Arp::parse(&frame[14..]));
    assert_eq!(
        (reply.op, reply.sender_mac, reply.sender_ip),
        (Arp::REPLY, GATEWAY_MAC, ps2.gateway())
    );

    let gateway = ps2.gateway();
    ps2.send_ip(gateway, PROTO_ICMP, &icmp(8, 0, &[0, 1, 0, 7, b'p', b'i', b'n', b'g']));
    let (source, echo) = ps2.expect_ip(PROTO_ICMP);
    assert_eq!((source, echo[0]), (gateway, 0), "echo reply");
    assert_eq!(&echo[4..], &[0, 1, 0, 7, b'p', b'i', b'n', b'g']);
}

#[test]
fn dhcp_offers_the_configured_address() {
    let mut ps2 = Ps2::new();
    let discover = dhcp::tests::request(1, PS2_MAC);
    let datagram = udp((Ipv4Addr::UNSPECIFIED, 68), (Ipv4Addr::BROADCAST, 67), &discover);
    let packet = ipv4(Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, PROTO_UDP, &datagram);
    ps2.backend.send(&ethernet([0xff; 6], PS2_MAC, ETHERTYPE_IPV4, &packet));
    let offer = ps2.expect(|frame| {
        let packet = Ipv4::parse(&frame[14..])?;
        assert_eq!(&frame[..6], &PS2_MAC);
        Some(Udp::parse(packet.payload)?.data.to_vec())
    });
    assert_eq!(&offer[16..20], &ps2.ip().octets());
}

#[test]
fn dns_answers_from_the_host_resolver() {
    let mut ps2 = Ps2::new();
    let gateway = ps2.gateway();
    let ip = ps2.ip();
    ps2.send_ip(
        gateway,
        PROTO_UDP,
        &udp((ip, 4000), (gateway, 53), &dns::tests::query("localhost", 1)),
    );
    let (source, datagram) = ps2.expect_ip(PROTO_UDP);
    let datagram = Udp::parse(&datagram).unwrap();
    assert_eq!((source, datagram.source_port, datagram.destination_port), (gateway, 53, 4000));
    assert_eq!(&datagram.data[datagram.data.len() - 4..], &[127, 0, 0, 1]);
}

#[test]
fn udp_is_forwarded_and_answered() {
    let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    let mut ps2 = Ps2::new();
    let gateway = ps2.gateway();
    let ip = ps2.ip();
    ps2.send_ip(gateway, PROTO_UDP, &udp((ip, 5000), (gateway, port), b"ping"));
    let mut buffer = [0; 16];
    server.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (length, from) = server.recv_from(&mut buffer).unwrap();
    assert_eq!(&buffer[..length], b"ping");
    server.send_to(b"pong", from).unwrap();
    let (source, datagram) = ps2.expect_ip(PROTO_UDP);
    let datagram = Udp::parse(&datagram).unwrap();
    assert_eq!(source, gateway, "loopback appears as the gateway");
    assert_eq!((datagram.source_port, datagram.destination_port), (port, 5000));
    assert_eq!(datagram.data, b"pong");
}

#[test]
fn the_gateway_stands_for_the_online_server() {
    // 127.0.0.2 is loopback too, so a server there stands in for another host.
    let Ok(server) = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0)) else { return };
    let port = server.local_addr().unwrap().port();
    let services =
        Services { online_server: Some(Ipv4Addr::new(127, 0, 0, 2)), ..Services::default() };
    let mut ps2 = Ps2::with(services);
    let gateway = ps2.gateway();
    let ip = ps2.ip();
    ps2.send_ip(gateway, PROTO_UDP, &udp((ip, 5002), (gateway, port), b"ping"));
    let mut buffer = [0; 16];
    server.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (length, from) = server.recv_from(&mut buffer).unwrap();
    assert_eq!(&buffer[..length], b"ping");
    server.send_to(b"pong", from).unwrap();
    let (source, datagram) = ps2.expect_ip(PROTO_UDP);
    let datagram = Udp::parse(&datagram).unwrap();
    assert_eq!(source, gateway, "the reply comes from where the PS2 sent");
    assert_eq!((datagram.source_port, datagram.data), (port, &b"pong"[..]));
}

#[test]
fn tcp_connections_carry_data_both_ways_and_close() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut ps2 = Ps2::new();
    let remote = (ps2.gateway(), port);

    ps2.send_tcp(6000, remote, 100, 0, TCP_SYN, &[]);
    let (mut server, _) = listener.accept().unwrap();
    let (isn, ack, flags, _) = ps2.expect_tcp();
    assert_eq!((ack, flags), (101, TCP_SYN | TCP_ACK));
    ps2.send_tcp(6000, remote, 101, isn + 1, TCP_ACK | TCP_PSH, b"hello");
    let (_, ack, flags, _) = ps2.expect_tcp();
    assert_eq!((ack, flags), (106, TCP_ACK), "data acknowledged");
    let mut buffer = [0; 5];
    server.set_read_timeout(Some(TIMEOUT)).unwrap();
    server.read_exact(&mut buffer).unwrap();
    assert_eq!(&buffer, b"hello");

    server.write_all(b"world").unwrap();
    let (seq, ack, _, data) = ps2.expect_tcp();
    assert_eq!((seq, ack, &data[..]), (isn + 1, 106, &b"world"[..]));
    ps2.send_tcp(6000, remote, 106, isn + 6, TCP_ACK | TCP_FIN, &[]);
    let (_, ack, _, _) = ps2.expect_tcp();
    assert_eq!(ack, 107, "FIN acknowledged");
    assert_eq!(server.read(&mut buffer).unwrap(), 0, "the PS2 closed");
    drop(server);
    let (seq, _, flags, _) = ps2.expect_tcp();
    assert_eq!((seq, flags & TCP_FIN), (isn + 6, TCP_FIN), "the host closed");
    ps2.send_tcp(6000, remote, 107, isn + 7, TCP_ACK, &[]);
}

#[test]
fn refused_connections_are_reset() {
    // A port nothing listens on: bind one, then free it.
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let mut ps2 = Ps2::new();
    let remote = (ps2.gateway(), port);
    ps2.send_tcp(6001, remote, 500, 0, TCP_SYN, &[]);
    let (_, ack, flags, _) = ps2.expect_tcp();
    assert_eq!((ack, flags & crate::packet::TCP_RST), (501, crate::packet::TCP_RST));
}

#[test]
fn the_dev9_adapter_reports_the_sockets_api() {
    let mut dev9 = ps2_dev9::Dev9::new();
    dev9.attach(Box::new(Sockets::start(Config::default()).unwrap()));
    assert_eq!(dev9.api(), API_SOCKETS);
}
