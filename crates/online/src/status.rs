//! Each server's state and traffic, for the status screen.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use crate::log::now_ms;

/// What a server is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Turned off in the settings.
    Disabled,
    /// Not started yet.
    Starting,
    /// Accepting clients.
    Listening,
    /// Handed to another host (DNAS with an external server).
    External(String),
    /// It could not start: why.
    Failed(String),
}

impl State {
    /// The state's name, as the status screen shows it.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Starting => "starting",
            Self::Listening => "online",
            Self::External(_) => "external",
            Self::Failed(_) => "failed",
        }
    }

    /// More about the state (the error, or the external host).
    pub fn detail(&self) -> &str {
        match self {
            Self::External(text) | Self::Failed(text) => text,
            _ => "",
        }
    }
}

/// A server's counters, updated by the server as it works.
#[derive(Debug)]
pub struct Probe {
    /// The server's short name (`DNAS`, `MLS`, ...).
    pub name: &'static str,
    /// What it is for.
    pub description: &'static str,
    /// `TCP` or `UDP`.
    pub protocol: &'static str,
    /// The port the console uses (the gateway port in the emulator).
    pub port: u16,
    state: Mutex<State>,
    address: Mutex<Option<SocketAddr>>,
    connections: AtomicU32,
    total_connections: AtomicU64,
    requests: AtomicU64,
    errors: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    last_activity_ms: AtomicU64,
}

impl Probe {
    pub(crate) fn new(
        name: &'static str,
        description: &'static str,
        protocol: &'static str,
        port: u16,
    ) -> Self {
        Self {
            name,
            description,
            protocol,
            port,
            state: Mutex::new(State::Starting),
            address: Mutex::new(None),
            connections: AtomicU32::new(0),
            total_connections: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(0),
        }
    }

    pub(crate) fn set_state(&self, state: State) {
        *self.state.lock().expect("status lock") = state;
    }

    pub(crate) fn listening(&self, address: SocketAddr) {
        *self.address.lock().expect("status lock") = Some(address);
        self.set_state(State::Listening);
    }

    /// The address the server is bound to, once it is.
    pub fn address(&self) -> Option<SocketAddr> {
        *self.address.lock().expect("status lock")
    }

    pub(crate) fn touch(&self) {
        self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// A client connected; the guard counts it until dropped.
    pub(crate) fn connected(self: &Arc<Self>) -> Connection {
        self.connections.fetch_add(1, Ordering::Relaxed);
        self.total_connections.fetch_add(1, Ordering::Relaxed);
        self.touch();
        Connection(Arc::clone(self))
    }

    pub(crate) fn request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.touch();
    }

    pub(crate) fn error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn received(&self, bytes: usize) {
        self.bytes_in.fetch_add(bytes as u64, Ordering::Relaxed);
        self.touch();
    }

    pub(crate) fn sent(&self, bytes: usize) {
        self.bytes_out.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The counters now.
    pub fn snapshot(&self) -> ServerStatus {
        ServerStatus {
            name: self.name,
            description: self.description,
            protocol: self.protocol,
            port: self.port,
            state: self.state.lock().expect("status lock").clone(),
            address: self.address(),
            connections: self.connections.load(Ordering::Relaxed),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            bytes_in: self.bytes_in.load(Ordering::Relaxed),
            bytes_out: self.bytes_out.load(Ordering::Relaxed),
            last_activity_ms: self.last_activity_ms.load(Ordering::Relaxed),
        }
    }
}

/// Counts one open connection while it lives.
#[derive(Debug)]
pub(crate) struct Connection(Arc<Probe>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

/// One server's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    /// The server's short name.
    pub name: &'static str,
    /// What it is for.
    pub description: &'static str,
    /// `TCP` or `UDP`.
    pub protocol: &'static str,
    /// The port the console uses.
    pub port: u16,
    /// What it is doing.
    pub state: State,
    /// Where it is bound, once it is.
    pub address: Option<SocketAddr>,
    /// Clients connected now (TCP).
    pub connections: u32,
    /// Clients connected since it started.
    pub total_connections: u64,
    /// Requests or messages handled.
    pub requests: u64,
    /// Requests refused or failed.
    pub errors: u64,
    /// Bytes received.
    pub bytes_in: u64,
    /// Bytes sent.
    pub bytes_out: u64,
    /// The last time a client did something, in ms since the Unix epoch
    /// (0: never).
    pub last_activity_ms: u64,
}

/// The game-level picture: who is online and what is being played.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// Accounts known to the servers.
    pub accounts: u32,
    /// Players logged in to the lobby.
    pub players_online: u32,
    /// Games (rooms) open.
    pub games: u32,
    /// Players in game worlds on the DME.
    pub players_in_games: u32,
    /// DNAS logins completed since the servers started.
    pub dnas_logins: u32,
}
