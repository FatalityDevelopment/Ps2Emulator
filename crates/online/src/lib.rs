//! Private online servers for PS2 games: DNS, the DNAS gateway, the patch
//! HTTP server and the Medius servers (MUIS, MAS, MLS, NAT and DME),
//! ported from Code Designer's `CodeDesigner.Ps2.Multiplayer`. The
//! `ps2-online` program (`crates/online-server`) runs them; the emulator
//! reaches it with `--online-server`.
//!
//! [`Online::start`] runs them on a small Tokio runtime of their own. In
//! [`Mode::Standalone`] they listen on their usual ports for consoles on
//! the network. In [`Mode::Emulator`] every server listens on a free
//! loopback port and [`Online::services`] tells a NAT gateway (`ps2-net`)
//! which names to answer and which ports lead where (the tests use it).
//! A [`Tap`] given to [`Online::start_tapped`] sees every payload.
//!
//! Every server writes to one [`Log`] (the "PS2 Online" output channel)
//! and keeps a [`Probe`] of its state and traffic (the status screen).

pub mod config;
mod crypto;
mod debug_api;
mod dnas;
mod dns;
pub mod log;
mod medius;
mod nat;
mod patch;
pub mod status;
mod svo;
#[cfg(test)]
mod tests;
pub mod traffic;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use tokio::{net::TcpListener, runtime::Runtime};

pub use config::{Config, Mode};
pub use log::{Entry, Level, Log};
pub use status::{Activity, Probe, ServerStatus, State};
pub use traffic::Tap;

/// What every server shares.
pub(crate) struct Shared {
    pub(crate) config: Config,
    pub(crate) log: Arc<Log>,
    pub(crate) data_dir: PathBuf,
    /// The address consoles are told to connect to.
    pub(crate) server_ip: Ipv4Addr,
    pub(crate) dnas_logins: dnas::Logins,
    pub(crate) store: medius::store::Store,
    pub(crate) worlds: medius::world::Worlds,
    /// Who sees the traffic, if anyone.
    pub(crate) tap: traffic::MaybeTap,
    /// When the servers started: the clock every console in a game shares.
    pub(crate) started: Instant,
}

/// The running servers.
pub struct Online {
    runtime: Runtime,
    shared: Arc<Shared>,
    probes: Vec<Arc<Probe>>,
    mode: Mode,
    /// Why each server that could not bind its port failed.
    bind_errors: Vec<String>,
}

impl std::fmt::Debug for Online {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Online").field("mode", &self.mode).finish_non_exhaustive()
    }
}

/// The gateway's address in the emulator's virtual network, where the
/// console finds every server.
pub const EMULATOR_GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

impl Online {
    /// Starts every enabled server. A server that cannot start is marked
    /// failed (with why) and the others run on.
    pub fn start(config: Config, mode: Mode) -> Result<Self, String> {
        Self::start_tapped(config, mode, None)
    }

    /// Starts every enabled server, as [`start`](Self::start), with `tap`
    /// seeing every connection and payload of the console-facing servers.
    pub fn start_tapped(
        config: Config,
        mode: Mode,
        tap: Option<Arc<dyn Tap>>,
    ) -> Result<Self, String> {
        let level = Level::parse(&config.log_level).unwrap_or(Level::Info);
        let log = Arc::new(Log::new(level));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ps2-online")
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the online servers' runtime: {e}"))?;
        let server_ip = match mode {
            Mode::Emulator => EMULATOR_GATEWAY,
            Mode::Standalone => resolve_server_ip(&config.server_ip, &log),
        };
        let data_dir = config.data_dir();
        let store = medius::store::Store::open(Some(data_dir.clone()))?;
        let shared = Arc::new(Shared {
            config,
            log,
            data_dir,
            server_ip,
            dnas_logins: dnas::Logins::default(),
            store,
            worlds: medius::world::Worlds::default(),
            tap,
            started: Instant::now(),
        });
        {
            let data = shared.store.lock();
            let (accounts, clans) = (data.accounts.len(), data.clans().count());
            drop(data);
            shared.log.info(
                "Online",
                format!("{accounts} accounts and {clans} clans in {}", shared.data_dir.display()),
            );
        }
        let mut online =
            Self { runtime, shared, probes: Vec::new(), mode, bind_errors: Vec::new() };
        let shared = Arc::clone(&online.shared);
        online.start_dns();
        online.start_dnas();
        online.start_patch();
        let port = shared.config.muis_port;
        online.start_medius(
            Arc::new(medius::muis::Muis { shared: Arc::clone(&shared) }),
            "Universe list",
            port,
        );
        let port = shared.config.mas_port;
        online.start_medius(
            Arc::new(medius::mas::Mas { shared: Arc::clone(&shared) }),
            "Account login",
            port,
        );
        let port = shared.config.mls_port;
        let mls = Arc::new(medius::mls::Mls::new(Arc::clone(&shared)));
        online.start_medius(Arc::clone(&mls), "Lobby", port);
        online.start_nat();
        let port = shared.config.dme_port;
        online.start_medius(
            Arc::new(medius::dme::Dme { shared: Arc::clone(&shared) }),
            "Game worlds",
            port,
        );
        online.start_debug_api(mls);
        let saver = Arc::clone(&shared);
        online.runtime.spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if let Err(error) = saver.store.save_if_dirty() {
                    saver.log.error("Store", error);
                }
            }
        });
        Ok(online)
    }

    /// The address a server of the console's `port` binds.
    fn bind_address(&self, port: u16) -> SocketAddr {
        match self.mode {
            Mode::Emulator => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Mode::Standalone => {
                let ip = self.shared.config.bind_address.parse().unwrap_or(IpAddr::from([0; 4]));
                SocketAddr::new(ip, port)
            }
        }
    }

    fn probe(
        &mut self,
        name: &'static str,
        description: &'static str,
        protocol: &'static str,
        port: u16,
    ) -> Arc<Probe> {
        let probe = Arc::new(Probe::new(name, description, protocol, port));
        self.probes.push(Arc::clone(&probe));
        probe
    }

    /// Binds a TCP listener for `probe`, or marks it failed.
    fn listen(&mut self, probe: &Probe) -> Option<TcpListener> {
        let address = self.bind_address(probe.port);
        let bound = self.runtime.block_on(TcpListener::bind(address)).and_then(|listener| {
            let local = listener.local_addr()?;
            Ok((listener, local))
        });
        match bound {
            Ok((listener, local)) => {
                probe.listening(local);
                self.shared
                    .log
                    .info(probe.name, format!("listening on {local} (port {})", probe.port));
                Some(listener)
            }
            Err(error) => {
                let text = format!("cannot listen on {address}: {error}");
                self.shared.log.error(probe.name, text.clone());
                self.bind_errors.push(format!("{}: {text}", probe.name));
                probe.set_state(State::Failed(text));
                None
            }
        }
    }

    /// Binds a UDP socket for `probe`, or marks it failed.
    fn listen_udp(&mut self, probe: &Probe) -> Option<tokio::net::UdpSocket> {
        let address = self.bind_address(probe.port);
        let bound =
            self.runtime.block_on(tokio::net::UdpSocket::bind(address)).and_then(|socket| {
                let local = socket.local_addr()?;
                Ok((socket, local))
            });
        match bound {
            Ok((socket, local)) => {
                probe.listening(local);
                self.shared
                    .log
                    .info(probe.name, format!("listening on {local} (UDP port {})", probe.port));
                Some(socket)
            }
            Err(error) => {
                let text = format!("cannot listen on {address}: {error}");
                self.shared.log.error(probe.name, text.clone());
                self.bind_errors.push(format!("{}: {text}", probe.name));
                probe.set_state(State::Failed(text));
                None
            }
        }
    }

    fn start_dns(&mut self) {
        let shared = Arc::clone(&self.shared);
        let probe = self.probe(
            "DNS",
            "Name lookups (DNAS and Medius names)",
            "UDP",
            shared.config.dns_port,
        );
        if self.mode == Mode::Emulator {
            probe.set_state(State::External("answered by the emulator's network gateway".into()));
            return;
        }
        if !shared.config.dns_enabled || shared.config.dns_port == 0 {
            probe.set_state(State::Disabled);
            return;
        }
        if let Some(socket) = self.listen_udp(&probe) {
            let rules = name_rules(&shared, shared.server_ip);
            self.runtime.spawn(dns::serve(socket, shared, probe, rules));
        }
    }

    fn start_patch(&mut self) {
        let shared = Arc::clone(&self.shared);
        let probe =
            self.probe("Patch", "Game patch download (HTTP)", "TCP", shared.config.patch_port);
        if !shared.config.patch_enabled || shared.config.patch_port == 0 {
            probe.set_state(State::Disabled);
            return;
        }
        if let Some(listener) = self.listen(&probe) {
            let source = Arc::clone(&shared);
            let stats: patch::Stats = Arc::new(move || activity(&source));
            self.runtime.spawn(patch::serve(listener, shared, probe, stats));
        }
    }

    fn start_nat(&mut self) {
        let shared = Arc::clone(&self.shared);
        let port = shared.config.nat_port;
        for (name, description, port) in [
            (nat::NAME, "Address discovery for peer-to-peer play", port),
            (
                nat::EARLY_NAME,
                "Address discovery for SOCOM 1's voice chat",
                if port == 0 { 0 } else { nat::EARLY_PORT },
            ),
        ] {
            let probe = self.probe(name, description, "UDP", port);
            if port == 0 {
                probe.set_state(State::Disabled);
                continue;
            }
            if let Some(socket) = self.listen_udp(&probe) {
                self.runtime.spawn(nat::serve(socket, Arc::clone(&shared), probe));
            }
        }
    }

    fn start_dnas(&mut self) {
        let shared = Arc::clone(&self.shared);
        let config = &shared.config;
        let probe = self.probe("DNAS", "Disc authentication (HTTPS)", "TCP", config.dnas_port);
        if !config.dnas_enabled || config.dnas_port == 0 {
            probe.set_state(State::Disabled);
            return;
        }
        if config.uses_external_dnas() {
            let host = config.external_dnas_server.trim().to_owned();
            self.shared
                .log
                .info("DNAS", format!("consoles are sent to the external DNAS server {host}"));
            probe.set_state(State::External(host));
            return;
        }
        let gateway = match dnas::Gateway::new(&self.shared) {
            Ok(gateway) => Arc::new(gateway),
            Err(error) => {
                self.shared.log.error("DNAS", format!("cannot start: {error}"));
                probe.set_state(State::Failed(error));
                return;
            }
        };
        if let Some(listener) = self.listen(&probe) {
            let shared = Arc::clone(&self.shared);
            self.runtime.spawn(dnas::serve(listener, gateway, shared, probe));
        }
    }

    fn start_medius<H: medius::base::Handler>(
        &mut self,
        handler: Arc<H>,
        description: &'static str,
        port: u16,
    ) {
        let probe = self.probe(handler.name(), description, "TCP", port);
        if port == 0 {
            probe.set_state(State::Disabled);
            return;
        }
        if let Some(listener) = self.listen(&probe) {
            let shared = Arc::clone(&self.shared);
            self.runtime.spawn(medius::base::serve(listener, handler, shared, probe));
        }
    }

    /// The debug API, on loopback only, when a port is set.
    fn start_debug_api(&mut self, mls: Arc<medius::mls::Mls>) {
        let shared = Arc::clone(&self.shared);
        let port = shared.config.debug_api_port;
        let probe = self.probe(
            debug_api::NAME,
            "Lobby and game-world tools for scripts (localhost)",
            "TCP",
            port,
        );
        if !shared.config.debug_api_enabled || port == 0 {
            probe.set_state(State::Disabled);
            return;
        }
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        match self.runtime.block_on(TcpListener::bind(address)) {
            Ok(listener) => {
                probe.listening(address);
                shared.log.warn(
                    debug_api::NAME,
                    format!("listening on {address} (fake clients enabled)"),
                );
                self.runtime.spawn(debug_api::serve(listener, shared, mls, probe));
            }
            Err(error) => {
                let text = format!("cannot listen on {address}: {error}");
                shared.log.error(debug_api::NAME, text.clone());
                self.bind_errors.push(format!("{}: {text}", debug_api::NAME));
                probe.set_state(State::Failed(text));
            }
        }
    }

    /// The log every server writes.
    pub fn log(&self) -> &Arc<Log> {
        &self.shared.log
    }

    /// Every server's status, in start order.
    pub fn status(&self) -> Vec<ServerStatus> {
        self.probes.iter().map(|probe| probe.snapshot()).collect()
    }

    /// Who is online and what is being played.
    pub fn activity(&self) -> Activity {
        activity(&self.shared)
    }

    /// The address consoles are told to use.
    pub fn server_ip(&self) -> Ipv4Addr {
        self.shared.server_ip
    }

    /// Why each server that could not bind its port failed, as
    /// `"NAME: cannot listen on ADDRESS: ERROR"`.
    pub fn bind_errors(&self) -> &[String] {
        &self.bind_errors
    }
}

impl Shared {
    /// Reports a datagram on `socket` to the tap, if one is set.
    pub(crate) fn record_datagram(
        &self,
        socket: &tokio::net::UdpSocket,
        client: SocketAddr,
        direction: traffic::Direction,
        data: &[u8],
    ) {
        if self.tap.is_some()
            && let Ok(local) = socket.local_addr()
        {
            let server = traffic::server_address(local, self.server_ip);
            traffic::datagram(&self.tap, server, client, direction, data);
        }
    }

    /// Wraps an accepted connection from `client` so the tap sees it.
    pub(crate) fn tapped(
        &self,
        stream: tokio::net::TcpStream,
        client: SocketAddr,
    ) -> traffic::Tapped<tokio::net::TcpStream> {
        traffic::Tapped::accepted(stream, client, self.server_ip, self.tap.clone())
    }
}

/// Who is online and what is being played.
fn activity(shared: &Shared) -> Activity {
    {
        let (accounts, players_online, games) = {
            let data = shared.store.lock();
            (data.accounts.len() as u32, data.presence.len() as u32, data.games.len() as u32)
        };
        let players_in_games =
            shared.worlds.lock().worlds.values().map(|w| w.connected() as u32).sum();
        Activity {
            accounts,
            players_online,
            games,
            players_in_games,
            dnas_logins: shared.dnas_logins.count() as u32,
        }
    }
}

impl Online {
    /// What the emulator's NAT gateway must do for the console to reach
    /// these servers: the DNAS and Medius names it answers with
    /// `gateway`, and the gateway ports that lead to each server's
    /// loopback port.
    pub fn services(&self, gateway: Ipv4Addr) -> ps2_net::Services {
        let mut services = name_rules(&self.shared, gateway);
        // The debug API is for this machine's scripts, not the console.
        for probe in self.probes.iter().filter(|p| p.name != debug_api::NAME) {
            let Some(address) = probe.address() else { continue };
            let table = if probe.protocol == "UDP" { &mut services.udp } else { &mut services.tcp };
            table.insert(probe.port, address);
        }
        services
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        if let Err(error) = self.shared.store.save_if_dirty() {
            self.shared.log.error("Store", error);
        }
        self.shared.log.info("Online", "servers stopped");
    }
}

/// The names consoles find the servers by, answered with `server`: the
/// configured mappings, DNAS (or the external DNAS server) and Medius:
/// `*.pdonline.scea.com` (SOCOM II, which also serves the patch) and
/// `*.online.scea.com` (later games: SOCOM CA asks for
/// `socomca.ps2.online.scea.com`).
fn name_rules(shared: &Shared, server: Ipv4Addr) -> ps2_net::Services {
    let mut services = ps2_net::Services::default();
    let config = &shared.config;
    for mapping in &config.dns_mappings {
        if let Ok(address) = mapping.address.trim().parse() {
            services.names.push((mapping.name.trim().to_owned(), address));
        }
    }
    if config.uses_external_dnas() {
        match resolve_host(config.external_dnas_server.trim()) {
            Some(address) => services.names.push(("dnas.playstation.org".into(), address)),
            None => shared.log.warn(
                "DNS",
                format!(
                    "the external DNAS server {:?} does not resolve",
                    config.external_dnas_server
                ),
            ),
        }
    } else {
        services.names.push(("dnas.playstation.org".into(), server));
    }
    for medius in MEDIUS_DOMAINS {
        services.names.push((medius.into(), server));
    }
    services
}

/// The domains the Medius servers are found under.
const MEDIUS_DOMAINS: [&str; 2] = ["pdonline.scea.com", "online.scea.com"];

/// The first IPv4 address `host` resolves to.
fn resolve_host(host: &str) -> Option<Ipv4Addr> {
    if let Ok(address) = host.parse() {
        return Some(address);
    }
    use std::net::ToSocketAddrs;
    (host, 0).to_socket_addrs().ok()?.find_map(|address| match address.ip() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    })
}

/// The address to announce: the configured one, or for `auto` the
/// address this machine reaches the network from.
fn resolve_server_ip(configured: &str, log: &Log) -> Ipv4Addr {
    let configured = configured.trim();
    if !configured.is_empty() && !configured.eq_ignore_ascii_case("auto") {
        if let Some(address) = resolve_host(configured) {
            return address;
        }
        log.warn("Online", format!("server IP {configured:?} does not resolve; using auto"));
    }
    // Connecting a UDP socket sends nothing but picks the outgoing interface.
    let local = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        })
        .ok()
        .and_then(|address| match address.ip() {
            IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
            _ => None,
        });
    let address = local.unwrap_or(Ipv4Addr::LOCALHOST);
    log.info("Online", format!("server IP auto-resolved to {address}"));
    address
}
