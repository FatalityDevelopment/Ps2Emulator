//! Network backends for the DEV9 adapter (`ps2-dev9`).
//!
//! [`Sockets`] is a user-mode NAT, like PCSX2's "Sockets" API: the PS2
//! sits alone on a virtual network behind a gateway, which
//!
//! - answers ARP for every address, so all traffic goes through it;
//! - runs DHCP (the PS2 gets [`Config::ps2`]) and DNS (resolved with the
//!   host's resolver, `A` records only);
//! - answers pings to itself (pings beyond would need raw sockets);
//! - forwards UDP and TCP through host sockets, so games reach the
//!   internet without privileges or a TAP device. Traffic to the gateway
//!   itself goes to the host's loopback interface.
//!
//! [`Services`] puts servers behind the gateway: names it answers itself,
//! gateway ports that lead to a host address, and a standalone online
//! server (`ps2-online`) whose DNS answers first and which stands behind
//! the gateway's own address.
//!
//! The NAT runs on its own thread; the emulator only exchanges frames
//! with it through channels.

mod dhcp;
mod dns;
mod nat;
mod packet;
mod tcp;

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

use ps2_dev9::NetBackend;

use nat::Nat;

/// How long the NAT thread waits for a frame before checking its sockets.
const POLL_INTERVAL: Duration = Duration::from_millis(1);
/// PCSX2's `NetApi::Sockets`.
const API_SOCKETS: u8 = 4;

/// The virtual network's addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// The gateway, DHCP and DNS server.
    pub gateway: Ipv4Addr,
    /// The address DHCP gives the PS2.
    pub ps2: Ipv4Addr,
    /// The network mask.
    pub netmask: Ipv4Addr,
}

impl Default for Config {
    /// PCSX2's: gateway `192.0.2.1`, PS2 `192.0.2.100`, a /24.
    fn default() -> Self {
        Self {
            gateway: Ipv4Addr::new(192, 0, 2, 1),
            ps2: Ipv4Addr::new(192, 0, 2, 100),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
        }
    }
}

/// Servers the gateway stands in for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Services {
    /// Names DNS answers itself, as `(suffix, address)`: a suffix matches
    /// the name and every name under it (`dnas.playstation.org` matches
    /// `gate1.us.dnas.playstation.org`). The first match wins.
    pub names: Vec<(String, Ipv4Addr)>,
    /// Gateway TCP ports and the host addresses they lead to.
    pub tcp: HashMap<u16, SocketAddr>,
    /// Gateway UDP ports and the host addresses they lead to.
    pub udp: HashMap<u16, SocketAddr>,
    /// A standalone online server (`ps2-online`): DNS asks its port 53
    /// first (its loopback answers become the gateway), and traffic to the
    /// gateway's own address goes to it instead of the host's loopback.
    pub online_server: Option<Ipv4Addr>,
}

impl Services {
    /// The address `name` is answered with, if a rule covers it.
    pub fn resolve(&self, name: &str) -> Option<Ipv4Addr> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        self.names.iter().find_map(|(suffix, address)| {
            let suffix = suffix.trim_start_matches("*.").trim_end_matches('.').to_ascii_lowercase();
            let matches = name == suffix
                || name.strip_suffix(&suffix).is_some_and(|head| head.ends_with('.'));
            matches.then_some(*address)
        })
    }
}

/// A message to the NAT thread.
enum Message {
    Frame(Vec<u8>),
    Reset,
}

/// The user-mode NAT backend.
#[derive(Debug)]
pub struct Sockets {
    to_nat: Sender<Message>,
    from_nat: Receiver<Vec<u8>>,
    /// Frames in `from_nat`, raised after each is sent: the emulator asks
    /// for one a million times a second, and this is far cheaper to read
    /// than an empty channel.
    waiting: Arc<AtomicUsize>,
}

impl Sockets {
    /// Starts the NAT thread.
    pub fn start(config: Config) -> io::Result<Self> {
        Self::start_with(config, Services::default())
    }

    /// Starts the NAT thread with `services` behind the gateway.
    pub fn start_with(config: Config, services: Services) -> io::Result<Self> {
        let (to_nat, requests) = mpsc::channel();
        let (to_ps2, from_nat) = mpsc::channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let sent = waiting.clone();
        thread::Builder::new().name("net-nat".into()).spawn(move || {
            let mut nat = Nat::new(config, services, to_ps2, sent);
            loop {
                match requests.recv_timeout(POLL_INTERVAL) {
                    Ok(message) => handle(&mut nat, message),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                while let Ok(message) = requests.try_recv() {
                    handle(&mut nat, message);
                }
                nat.poll();
            }
        })?;
        Ok(Self { to_nat, from_nat, waiting })
    }
}

fn handle(nat: &mut Nat, message: Message) {
    match message {
        Message::Frame(frame) => nat.handle_ps2(&frame),
        Message::Reset => nat.reset(),
    }
}

impl NetBackend for Sockets {
    fn send(&mut self, frame: &[u8]) {
        let _ = self.to_nat.send(Message::Frame(frame.to_vec()));
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        if self.waiting.load(Ordering::Acquire) == 0 {
            return None;
        }
        let frame = self.from_nat.try_recv().ok()?;
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        Some(frame)
    }

    fn reset(&mut self) {
        let _ = self.to_nat.send(Message::Reset);
    }

    fn api(&self) -> u8 {
        API_SOCKETS
    }
}

#[cfg(test)]
mod tests;
