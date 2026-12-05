//! The debug server and MCP server, or stand-ins when they are compiled
//! out (`--no-default-features`, without the `debug-server` feature).
//!
//! The rest of the frontend uses only this module, so the feature is
//! checked in one place. Without it, `--debug-server` and `ps2 mcp` are
//! refused at run time and no networking code is linked in.

use std::{net::SocketAddr, path::Path};

/// Default debug server address for `ps2 mcp --attach`.
pub(crate) const DEFAULT_ATTACH: &str = "127.0.0.1:28100";

#[cfg(feature = "debug-server")]
pub(crate) use ps2_debug_server::Session;

/// Starts a debug server on `addr`; with `mcp` (`Some(readonly)`) it
/// also serves the HTTP MCP endpoint on the same port. With `port_file`,
/// writes where it listens there (see [`port_file_json`]).
#[cfg(feature = "debug-server")]
pub(crate) fn start(
    addr: SocketAddr,
    mcp: Option<bool>,
    port_file: Option<&Path>,
) -> Result<Session, String> {
    let session = Session::start_with(addr, mcp.map(ps2_mcp::http_routes))
        .map_err(|e| format!("debug server on {addr}: {e}"))?;
    let local = session.server.local_addr();
    if let Some(path) = port_file {
        let json = port_file_json(local.port(), std::process::id());
        std::fs::write(path, json).map_err(|e| format!("--port-file {}: {e}", path.display()))?;
    }
    println!("debug server: listening on {local}");
    if mcp.is_some() {
        println!("MCP server: http://{local}{}", ps2_mcp::HTTP_PATH);
    }
    Ok(session)
}

/// Serves the MCP tools on stdio, driving the debug server at `attach`.
#[cfg(feature = "debug-server")]
pub(crate) fn run_mcp(attach: &str, readonly: bool) -> Result<(), String> {
    ps2_mcp::run_stdio(attach, readonly)
}

/// Serves the online servers' status and log to the session's clients.
#[cfg(feature = "debug-server")]
pub(crate) fn set_online(session: &Session, online: std::sync::Arc<ps2_online::Online>) {
    session.server.set_online(online);
}

/// Tells the session's clients how the GS draws ("GPU · <device>", "CPU").
#[cfg(feature = "debug-server")]
pub(crate) fn set_renderer(session: &Session, renderer: String) {
    session.server.set_renderer(renderer);
}

#[cfg(feature = "debug-server")]
pub(crate) use ps2_debug_server::MemcardPaths;

/// The files of the session's memory cards, which clients may swap.
#[cfg(feature = "debug-server")]
pub(crate) fn memcard_paths(session: &Session) -> MemcardPaths {
    session.server.memcard_paths()
}

/// Records the file of the card in `port`.
#[cfg(feature = "debug-server")]
pub(crate) fn set_memcard_path(paths: &MemcardPaths, port: usize, path: &Path) {
    paths.set(port, Some(path.to_path_buf()));
}

/// Saves each memory card to its current file, if it changed.
#[cfg(feature = "debug-server")]
pub(crate) fn save_memcards(
    system: &mut ps2_system::System,
    paths: &MemcardPaths,
) -> Result<(), String> {
    for port in 0..2 {
        if let (Some(card), Some(path)) = (system.bus.sio2.memcard_mut(port), paths.get(port))
            && ps2_debug_server::save_card(&path, card)
                .map_err(|e| format!("{}: {e}", path.display()))?
        {
            println!("memory card saved to {}", path.display());
        }
    }
    Ok(())
}

/// What `--port-file` holds, as the Console Debug Protocol asks of every
/// emulator: the port (the address is the loopback interface or what
/// `--debug-server` named), the process and the protocol versions served.
#[cfg(feature = "debug-server")]
pub(crate) fn port_file_json(port: u16, pid: u32) -> String {
    format!(
        r#"{{"port":{port},"pid":{pid},"protocol":"1.0","emulator":"Ps2Emulator","services":["consoledbg.v1","ps2debug.v1"]}}"#
    )
}

#[cfg(not(feature = "debug-server"))]
const NOT_BUILT: &str = "this ps2 was built without the `debug-server` feature";

/// Stands in for the memory card paths; there is no session to have them.
#[cfg(not(feature = "debug-server"))]
#[derive(Debug)]
pub(crate) enum MemcardPaths {}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn memcard_paths(session: &Session) -> MemcardPaths {
    match *session {}
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn set_memcard_path(paths: &MemcardPaths, _port: usize, _path: &Path) {
    match *paths {}
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn save_memcards(
    _system: &mut ps2_system::System,
    paths: &MemcardPaths,
) -> Result<(), String> {
    match *paths {}
}

/// Stands in for the debug session; it cannot be created.
#[cfg(not(feature = "debug-server"))]
#[derive(Debug)]
pub(crate) enum Session {}

#[cfg(not(feature = "debug-server"))]
impl Session {
    pub(crate) fn run_field(
        &mut self,
        _system: &mut ps2_system::System,
        _cycles: u64,
        _stop: &std::sync::atomic::AtomicBool,
    ) -> Result<(), ps2_ee::EeError> {
        match *self {}
    }

    pub(crate) fn console(&self, _ee: &[u8], _iop: &[u8]) {
        match *self {}
    }
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn start(
    _addr: SocketAddr,
    _mcp: Option<bool>,
    _port_file: Option<&Path>,
) -> Result<Session, String> {
    Err(format!("--debug-server: {NOT_BUILT}"))
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn set_online(session: &Session, _online: std::sync::Arc<ps2_online::Online>) {
    match *session {}
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn set_renderer(session: &Session, _renderer: String) {
    match *session {}
}

#[cfg(not(feature = "debug-server"))]
pub(crate) fn run_mcp(_attach: &str, _readonly: bool) -> Result<(), String> {
    Err(format!("`ps2 mcp`: {NOT_BUILT}"))
}

#[cfg(all(test, feature = "debug-server"))]
mod tests {
    #[test]
    fn the_default_attach_address_is_the_mcp_servers() {
        assert_eq!(super::DEFAULT_ATTACH, ps2_mcp::DEFAULT_ADDR);
    }

    #[test]
    fn the_port_file_says_where_and_what_is_served() {
        assert_eq!(
            super::port_file_json(28100, 42),
            r#"{"port":28100,"pid":42,"protocol":"1.0","emulator":"Ps2Emulator","services":["consoledbg.v1","ps2debug.v1"]}"#
        );
    }
}
