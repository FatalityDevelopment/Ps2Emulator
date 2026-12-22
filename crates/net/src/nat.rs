//! The virtual network the PS2 sees: a gateway that answers ARP, DHCP,
//! DNS and pings itself, and forwards UDP and TCP through host sockets.
//!
//! Traffic to the gateway's own address (other than DHCP and DNS) goes to
//! the host's loopback interface, so the PS2 can reach servers running on
//! the host, or to [`Services::online_server`] when one is set; a
//! [`Services`] port leads to the address it names instead. UDP replies
//! come back from the address the PS2 sent to.

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    Config, Services, dhcp,
    dns::Resolver,
    packet::{
        Arp, ETHERTYPE_ARP, ETHERTYPE_IPV4, Ipv4, PROTO_ICMP, PROTO_TCP, PROTO_UDP, TCP_ACK,
        TCP_SYN, Tcp, Udp, ethernet, icmp, ipv4, udp,
    },
    tcp::{self, Endpoint, Session},
};

/// The gateway's MAC address (PCSX2's internal servers use it too).
pub(crate) const GATEWAY_MAC: [u8; 6] = [0x76, 0x6d, 0xf4, 0x63, 0x30, 0x31];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];
const DHCP_SERVER: u16 = 67;
const DHCP_CLIENT: u16 = 68;
const DNS: u16 = 53;
const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;
/// UDP associations without traffic for this long are closed.
const UDP_IDLE: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DATAGRAM: usize = 1472;

/// Host peers one UDP association remembers at most.
const MAX_PEERS: usize = 256;

/// A UDP association: one host socket per PS2 source port.
struct UdpAssociation {
    socket: UdpSocket,
    ps2: Endpoint,
    last_used: Instant,
    /// Each host address the PS2 sent to, and the address it used: replies
    /// come back from where the PS2 sent them.
    peers: HashMap<SocketAddr, Endpoint>,
}

/// A host connection attempt that finished.
struct Connected {
    key: TcpKey,
    stream: io::Result<TcpStream>,
}

/// A TCP connection: the PS2's port and where it connected.
type TcpKey = (u16, Endpoint);

/// The NAT state, owned by the backend's worker thread.
pub(crate) struct Nat {
    config: Config,
    ps2_mac: [u8; 6],
    to_ps2: Sender<Vec<u8>>,
    /// Frames sent to the PS2 and not yet taken.
    waiting: Arc<AtomicUsize>,
    udp: HashMap<u16, UdpAssociation>,
    tcp: HashMap<TcpKey, Session>,
    connects: (Sender<Connected>, Receiver<Connected>),
    resolver: Resolver,
    services: Services,
}

impl Nat {
    pub(crate) fn new(
        config: Config,
        services: Services,
        to_ps2: Sender<Vec<u8>>,
        waiting: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            resolver: Resolver::new(services.clone(), config.gateway),
            services,
            config,
            ps2_mac: BROADCAST_MAC,
            to_ps2,
            waiting,
            udp: HashMap::new(),
            tcp: HashMap::new(),
            connects: mpsc::channel(),
        }
    }

    /// Drops every connection (the PS2's adapter was reset).
    pub(crate) fn reset(&mut self) {
        self.udp.clear();
        self.tcp.clear();
    }

    fn send_frame(&self, ethertype: u16, payload: &[u8]) {
        if self.to_ps2.send(ethernet(self.ps2_mac, GATEWAY_MAC, ethertype, payload)).is_ok() {
            self.waiting.fetch_add(1, Ordering::Release);
        }
    }

    fn send_ip(&self, source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, payload: &[u8]) {
        self.send_frame(ETHERTYPE_IPV4, &ipv4(source, destination, protocol, payload));
    }

    /// The host address for `address` as the PS2 sees it: the gateway
    /// is the online server, if one is set, or the host's loopback.
    fn host_address(&self, address: Ipv4Addr) -> Ipv4Addr {
        if address == self.config.gateway {
            self.services.online_server.unwrap_or(Ipv4Addr::LOCALHOST)
        } else {
            address
        }
    }

    /// The address the PS2 sees for host `address`.
    fn guest_address(&self, address: Ipv4Addr) -> Ipv4Addr {
        if address.is_loopback() { self.config.gateway } else { address }
    }

    /// The host address a PS2 datagram or connection to `(address, port)`
    /// goes to: a service's, or the host's own.
    fn host_endpoint(
        &self,
        redirects: &HashMap<u16, SocketAddr>,
        address: Ipv4Addr,
        port: u16,
    ) -> SocketAddr {
        if address == self.config.gateway
            && let Some(target) = redirects.get(&port)
        {
            return *target;
        }
        SocketAddr::V4(SocketAddrV4::new(self.host_address(address), port))
    }

    /// Where the PS2 sees a datagram from host `from` come from: the
    /// gateway port of the service at `from`, if one is.
    fn guest_endpoint(&self, from: SocketAddrV4) -> (Ipv4Addr, u16) {
        let service = self.services.udp.iter().find(|(_, target)| **target == SocketAddr::V4(from));
        match service {
            Some((port, _)) => (self.config.gateway, *port),
            None => (self.guest_address(*from.ip()), from.port()),
        }
    }

    /// Handles a frame from the PS2.
    pub(crate) fn handle_ps2(&mut self, frame: &[u8]) {
        if frame.len() < 14 {
            return;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        let payload = &frame[14..];
        match ethertype {
            ETHERTYPE_ARP => self.arp(frame, payload),
            ETHERTYPE_IPV4 => {
                self.ps2_mac.copy_from_slice(&frame[6..12]);
                if let Some(packet) = Ipv4::parse(payload) {
                    self.ip(&packet);
                }
            }
            _ => {}
        }
    }

    /// Answers who-has for any address but the PS2's own: everything is
    /// behind the gateway.
    fn arp(&mut self, frame: &[u8], payload: &[u8]) {
        let Some(request) = Arp::parse(payload) else { return };
        self.ps2_mac.copy_from_slice(&frame[6..12]);
        let own = request.target_ip == request.sender_ip || request.target_ip == self.config.ps2;
        if request.op != Arp::REQUEST || own {
            return;
        }
        let reply = Arp {
            op: Arp::REPLY,
            sender_mac: GATEWAY_MAC,
            sender_ip: request.target_ip,
            target_mac: request.sender_mac,
            target_ip: request.sender_ip,
        };
        self.send_frame(ETHERTYPE_ARP, &reply.encode());
    }

    fn ip(&mut self, packet: &Ipv4<'_>) {
        match packet.protocol {
            PROTO_UDP => {
                if let Some(datagram) = Udp::parse(packet.payload) {
                    self.udp(packet, &datagram);
                }
            }
            PROTO_TCP => {
                if let Some(segment) = Tcp::parse(packet.payload) {
                    self.tcp(packet, &segment);
                }
            }
            PROTO_ICMP => self.icmp(packet),
            _ => {}
        }
    }

    /// Pings to the gateway are answered; others need raw sockets and are
    /// dropped.
    fn icmp(&mut self, packet: &Ipv4<'_>) {
        let message = packet.payload;
        if packet.destination != self.config.gateway
            || message.len() < 8
            || message[0] != ICMP_ECHO_REQUEST
        {
            return;
        }
        let reply = icmp(ICMP_ECHO_REPLY, 0, &message[4..]);
        self.send_ip(self.config.gateway, packet.source, PROTO_ICMP, &reply);
    }

    fn udp(&mut self, packet: &Ipv4<'_>, datagram: &Udp<'_>) {
        let ps2 = (packet.source, datagram.source_port);
        let gateway = self.config.gateway;
        if datagram.destination_port == DHCP_SERVER {
            if let Some(reply) = dhcp::reply(datagram.data, &self.config) {
                let datagram =
                    udp((gateway, DHCP_SERVER), (Ipv4Addr::BROADCAST, DHCP_CLIENT), &reply);
                self.send_ip(gateway, Ipv4Addr::BROADCAST, PROTO_UDP, &datagram);
            }
            return;
        }
        if packet.destination == gateway && datagram.destination_port == DNS {
            self.resolver.query(datagram.data, ps2);
            return;
        }
        if packet.destination.is_broadcast() || packet.destination.is_multicast() {
            return;
        }
        let destination =
            self.host_endpoint(&self.services.udp, packet.destination, datagram.destination_port);
        let association = match self.udp.entry(datagram.source_port) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return };
                if socket.set_nonblocking(true).is_err() {
                    return;
                }
                let peers = HashMap::new();
                entry.insert(UdpAssociation { socket, ps2, last_used: Instant::now(), peers })
            }
        };
        association.ps2 = ps2;
        association.last_used = Instant::now();
        if association.peers.len() >= MAX_PEERS {
            association.peers.clear();
        }
        association.peers.insert(destination, (packet.destination, datagram.destination_port));
        let _ = association.socket.send_to(datagram.data, destination);
    }

    fn tcp(&mut self, packet: &Ipv4<'_>, segment: &Tcp<'_>) {
        let ps2 = (packet.source, segment.source_port);
        let remote = (packet.destination, segment.destination_port);
        let key = (segment.source_port, remote);
        if let Some(session) = self.tcp.get_mut(&key) {
            let replies = session.handle_ps2(segment);
            for reply in replies {
                self.send_ip(remote.0, ps2.0, PROTO_TCP, &reply);
            }
            return;
        }
        if segment.flags & (TCP_SYN | TCP_ACK) != TCP_SYN {
            // Not ours: a stale or unknown connection.
            if segment.flags & crate::packet::TCP_RST == 0 {
                self.send_ip(remote.0, ps2.0, PROTO_TCP, &tcp::reset_for(ps2, remote, segment));
            }
            return;
        }
        let isn = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos() ^ since.as_secs() as u32);
        self.tcp.insert(key, Session::new(ps2, remote, segment, isn));
        let address = self.host_endpoint(&self.services.tcp, remote.0, remote.1);
        let done = self.connects.0.clone();
        let connect = move || {
            let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT);
            let _ = done.send(Connected { key, stream });
        };
        if thread::Builder::new().name("tcp-connect".into()).spawn(connect).is_err() {
            self.tcp.remove(&key);
        }
    }

    /// Moves host traffic to the PS2: connections made, DNS answers, UDP
    /// datagrams and TCP data. Call often.
    pub(crate) fn poll(&mut self) {
        let gateway = self.config.gateway;
        while let Ok(Connected { key, stream }) = self.connects.1.try_recv() {
            if let Some(session) = self.tcp.get_mut(&key) {
                let reply = session.connected(stream);
                let (ps2, remote) = (session.ps2, session.remote);
                self.send_ip(remote.0, ps2.0, PROTO_TCP, &reply);
            }
        }
        while let Some(answer) = self.resolver.finished() {
            let datagram = udp((gateway, DNS), answer.client, &answer.reply);
            self.send_ip(gateway, answer.client.0, PROTO_UDP, &datagram);
        }
        let mut buffer = [0u8; MAX_DATAGRAM];
        let mut datagrams = Vec::new();
        self.udp.retain(|_, association| {
            while let Ok((length, SocketAddr::V4(from))) = association.socket.recv_from(&mut buffer)
            {
                association.last_used = Instant::now();
                let used = association.peers.get(&SocketAddr::V4(from)).copied();
                datagrams.push((association.ps2, from, used, buffer[..length].to_vec()));
            }
            association.last_used.elapsed() < UDP_IDLE
        });
        for (ps2, from, used, data) in datagrams {
            let source = used.unwrap_or_else(|| self.guest_endpoint(from));
            self.send_ip(source.0, ps2.0, PROTO_UDP, &udp(source, ps2, &data));
        }
        let mut segments = Vec::new();
        self.tcp.retain(|_, session| {
            for segment in session.poll() {
                segments.push((session.remote.0, session.ps2.0, segment));
            }
            !session.done
        });
        for (source, destination, segment) in segments {
            self.send_ip(source, destination, PROTO_TCP, &segment);
        }
    }
}
