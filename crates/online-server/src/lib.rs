//! `ps2-online`: the private online servers of `ps2-online` (DNS, DNAS,
//! patch, MUIS, MAS, MLS, NAT, DME) as a program of their own, for real
//! consoles on the network and for the emulator (`ps2 --network
//! --online-server <ip>`).
//!
//! The servers run in [`Mode::Standalone`] on their usual ports. A gRPC
//! control channel on the loopback interface serves `ps2debug.v1.Online`
//! (state and log) and `ps2debug.v1.Network` (a capture of the servers' own
//! traffic as Ethernet frames, see [`frames`]) from `proto/ps2debug.proto`,
//! so Code Designer Studio drives it as it drives the emulator. The
//! program stops on Ctrl+C or when its standard input closes.

mod control;
mod frames;

use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use ps2_online::{Config, Entry, Mode, Online};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;

/// Types and services generated from `proto/ps2debug.proto`.
#[allow(missing_docs, unreachable_pub, clippy::all)]
pub mod proto {
    tonic::include_proto!("ps2debug.v1");
}

/// The usage text.
pub const USAGE: &str = "\
usage: ps2-online [--settings <file.json>] [--bind <ip>] [--server-ip <ip>]
                  [--control-port <port>] [--port-file <path>]

Runs the private online servers (DNS, DNAS, patch, MUIS, MAS, MLS, NAT, DME)
on their usual ports until Ctrl+C or until standard input closes.

  --settings <path>      the servers' settings (JSON, camelCase fields; anything
                         left out, or a missing file, keeps its default)
  --bind <ip>            the address every server listens on (default: the
                         settings' bindAddress, 0.0.0.0)
  --server-ip <ip>       the address DNS answers and Medius hands out (default:
                         the settings' serverIp, `auto`: this machine's LAN address)
  --control-port <port>  the gRPC control channel's port on 127.0.0.1
                         (ps2debug.v1.Online and Network); 0, the default, picks
                         a free port
  --port-file <path>     once the control channel listens, write
                         {\"port\":N,\"pid\":P} to <path>
";

/// The command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Args {
    /// `--settings`.
    pub settings: Option<PathBuf>,
    /// `--bind`.
    pub bind: Option<IpAddr>,
    /// `--server-ip`.
    pub server_ip: Option<Ipv4Addr>,
    /// `--control-port`.
    pub control_port: u16,
    /// `--port-file`.
    pub port_file: Option<PathBuf>,
    /// `--help`.
    pub help: bool,
}

impl Args {
    /// Parses the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
            match flag.as_str() {
                "--settings" => parsed.settings = Some(PathBuf::from(value("--settings")?)),
                "--bind" => {
                    let text = value("--bind")?;
                    let ip = text.parse().map_err(|_| format!("--bind: {text:?} is not an IP"))?;
                    parsed.bind = Some(ip);
                }
                "--server-ip" => {
                    let text = value("--server-ip")?;
                    let ip = text
                        .parse()
                        .map_err(|_| format!("--server-ip: {text:?} is not an IPv4 address"))?;
                    parsed.server_ip = Some(ip);
                }
                "--control-port" => {
                    let text = value("--control-port")?;
                    parsed.control_port = text
                        .parse()
                        .map_err(|_| format!("--control-port: {text:?} is not a port"))?;
                }
                "--port-file" => parsed.port_file = Some(PathBuf::from(value("--port-file")?)),
                "-h" | "--help" => parsed.help = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(parsed)
    }

    /// The settings, with the command line's addresses.
    fn config(&self) -> Result<Config, String> {
        let mut config = match &self.settings {
            Some(path) if path.exists() => Config::load(path)?,
            _ => Config::default(),
        };
        if let Some(bind) = self.bind {
            config.bind_address = bind.to_string();
        }
        if let Some(server_ip) = self.server_ip {
            config.server_ip = server_ip.to_string();
        }
        Ok(config)
    }
}

/// What the port file holds.
fn port_file_json(port: u16) -> String {
    format!(r#"{{"port":{port},"pid":{}}}"#, std::process::id())
}

/// Writes `text` to `path` whole: a reader never sees half of it.
fn write_whole(path: &Path, text: &str) -> Result<(), String> {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|e| format!("cannot write the port file {}: {e}", path.display()))
}

/// Prints the log to standard error on a thread of its own.
fn print_log(online: &Online) {
    let (backlog, mut lines) = online.log().subscribe();
    let print = |entry: &Entry| eprintln!("{entry}");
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
    let _ = std::thread::Builder::new().name("log".into()).spawn(printer);
}

/// Resolves when the program should stop: Ctrl+C, or standard input
/// reaching its end (the launcher closed it).
async fn stop_requested() -> &'static str {
    let (closed, stdin_closed) = tokio::sync::oneshot::channel();
    let watch = move || {
        let mut buffer = [0u8; 256];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut buffer), Ok(n) if n > 0) {}
        let _ = closed.send(());
    };
    let _ = std::thread::Builder::new().name("stdin".into()).spawn(watch);
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "Ctrl+C",
        _ = stdin_closed => "standard input closed",
    }
}

/// Runs the servers and the control channel until stopped. An error is
/// one line: why the program cannot run.
pub fn run(args: &Args) -> Result<(), String> {
    let config = args.config()?;
    let recorder = Arc::new(frames::Recorder::default());
    let tap: Arc<dyn ps2_online::Tap> = recorder.clone();
    let servers = Online::start_tapped(config, Mode::Standalone, Some(tap))?;
    print_log(&servers);
    if let Some(error) = servers.bind_errors().first() {
        return Err(error.clone());
    }
    let servers = Arc::new(servers);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("control")
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the control channel's runtime: {e}"))?;
    let control = control::Control { servers: Arc::clone(&servers), recorder };
    let port_file = args.port_file.clone();
    let control_port = args.control_port;
    // The servers stay out of the future: `Online` owns a runtime of its
    // own, which may not be dropped inside an asynchronous context.
    let servers = &servers;
    let result = runtime.block_on(async move {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, control_port));
        let listener = TcpListener::bind(address)
            .await
            .map_err(|e| format!("control channel: cannot listen on {address}: {e}"))?;
        let local = listener.local_addr().map_err(|e| e.to_string())?;
        if let Some(path) = &port_file {
            write_whole(path, &port_file_json(local.port()))?;
        }
        servers.log().info("Online", format!("control channel on {local}"));
        let reason = std::sync::Mutex::new("");
        let shutdown = async {
            let why = stop_requested().await;
            *reason.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = why;
        };
        tonic::transport::Server::builder()
            .add_service(proto::online_server::OnlineServer::new(control.clone()))
            .add_service(proto::network_server::NetworkServer::new(control))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown)
            .await
            .map_err(|e| format!("control channel: {e}"))?;
        let why = *reason.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        servers.log().info("Online", format!("stopping ({why})"));
        Ok(())
    });
    // Ends the control tasks (and their handles on the servers) before the
    // servers stop.
    drop(runtime);
    if let Some(path) = &args.port_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Args, String> {
        Args::parse(line.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn every_flag_parses() {
        let args = parse(
            "--settings s.json --bind 127.0.0.1 --server-ip 10.0.0.2 --control-port 0 --port-file p.json",
        )
        .unwrap();
        assert_eq!(args.settings, Some(PathBuf::from("s.json")));
        assert_eq!(args.bind, Some(IpAddr::from([127, 0, 0, 1])));
        assert_eq!(args.server_ip, Some(Ipv4Addr::new(10, 0, 0, 2)));
        assert_eq!((args.control_port, args.port_file), (0, Some(PathBuf::from("p.json"))));
        assert_eq!(parse("").unwrap(), Args::default());
    }

    #[test]
    fn bad_arguments_say_why() {
        assert!(parse("--bind nowhere").unwrap_err().contains("--bind"));
        assert!(parse("--server-ip ::1").unwrap_err().contains("IPv4"));
        assert!(parse("--control-port 70000").unwrap_err().contains("port"));
        assert!(parse("--settings").unwrap_err().contains("needs a value"));
        assert!(parse("--online").unwrap_err().contains("unknown"));
    }

    #[test]
    fn a_missing_settings_file_means_the_defaults_and_the_flags_win() {
        let args =
            parse("--settings no-such-file.json --bind 127.0.0.1 --server-ip 10.0.0.2").unwrap();
        let config = args.config().unwrap();
        assert_eq!(config.bind_address, "127.0.0.1");
        assert_eq!(config.server_ip, "10.0.0.2");
        assert_eq!(config.mls_port, Config::default().mls_port);
    }

    #[test]
    fn the_port_file_names_the_port() {
        let json = port_file_json(28_123);
        assert!(json.starts_with(r#"{"port":28123,"pid":"#), "{json}");
    }
}
