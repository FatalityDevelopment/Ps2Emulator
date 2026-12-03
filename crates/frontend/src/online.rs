//! The private online servers (`ps2-online`): inside the emulator behind
//! the network adapter's gateway (`--online`), or alone for real consoles
//! (`ps2 online`).

use std::{path::Path, sync::Arc};

use ps2_online::{Config, Level, Mode, Online, State};

/// The settings in `path`, or the defaults.
fn settings(path: Option<&Path>) -> Result<Config, String> {
    path.map_or_else(|| Ok(Config::default()), Config::load)
}

/// Prints the log's lines at `level` and above on a thread of its own,
/// until the servers stop.
fn print_log(online: &Online, level: Level, prefix: &'static str) {
    let (backlog, mut lines) = online.log().subscribe();
    let print = move |entry: &ps2_online::Entry| {
        if entry.level >= level {
            println!("{prefix}{entry}");
        }
    };
    backlog.iter().for_each(print);
    let printer = move || {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match lines.blocking_recv() {
                Ok(entry) => print(&entry),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    };
    let _ = std::thread::Builder::new().name("online-log".into()).spawn(printer);
}

/// One line per server: its name, port and state.
fn summary(online: &Online) -> String {
    online
        .status()
        .iter()
        .map(|s| {
            let state = match &s.state {
                State::Listening => String::new(),
                other => format!(" ({})", other.name()),
            };
            format!("{} {}{state}", s.name, s.port)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Starts the servers for the emulated console; returns them and what the
/// NAT gateway at `gateway` must do to lead the console there. Warnings
/// and errors are printed as they happen.
pub(crate) fn start_in_emulator(
    path: Option<&Path>,
    gateway: std::net::Ipv4Addr,
) -> Result<(Arc<Online>, ps2_net::Services), String> {
    let online = Online::start(settings(path)?, Mode::Emulator)?;
    let services = online.services(gateway);
    println!("online: {}", summary(&online));
    print_log(&online, Level::Warn, "online: ");
    Ok((Arc::new(online), services))
}

/// Runs the servers for real consoles until the process is stopped.
pub(crate) fn run_standalone(path: Option<&Path>) -> Result<(), String> {
    let online = Online::start(settings(path)?, Mode::Standalone)?;
    println!("online servers for {}: {}", online.server_ip(), summary(&online));
    println!("set the console's primary DNS to {}; stop with Ctrl+C", online.server_ip());
    print_log(&online, Level::Debug, "");
    loop {
        std::thread::park();
    }
}
