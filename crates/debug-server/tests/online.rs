//! The Online service over a real socket.

mod common;

use std::sync::Arc;

use common::Emulator;
use ps2_debug_server::proto::{Empty, OnlineLogRequest, online_client::OnlineClient};
use ps2_online::{Config, Mode, Online};
use tokio_stream::StreamExt;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn without_online_servers_nothing_runs() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut online = OnlineClient::connect(emulator.url()).await.unwrap();
        let status = online.status(Empty {}).await.unwrap().into_inner();
        assert!(!status.running);
        assert!(online.log(OnlineLogRequest { backlog: true }).await.is_err());
    });
}

#[test]
fn status_and_log_come_from_the_servers() {
    let dir = std::env::temp_dir().join(format!("ps2-debug-online-{}", std::process::id()));
    let config = Config {
        data_directory: dir.display().to_string(),
        dnas_enabled: false,
        ..Config::default()
    };
    let servers = Arc::new(Online::start(config, Mode::Emulator).unwrap());
    let shared = Arc::clone(&servers);
    let emulator =
        Emulator::start_full(false, |_| {}, move |session| session.server.set_online(shared));
    runtime().block_on(async {
        let mut online = OnlineClient::connect(emulator.url()).await.unwrap();
        let status = online.status(Empty {}).await.unwrap().into_inner();
        assert!(status.running);
        assert_eq!(status.server_ip, "192.0.2.1");
        let mls = status.servers.iter().find(|s| s.name == "MLS").unwrap();
        assert_eq!((mls.state.as_str(), mls.port, mls.protocol.as_str()), ("online", 10075, "TCP"));
        assert!(mls.address.starts_with("127.0.0.1:"));
        let dnas = status.servers.iter().find(|s| s.name == "DNAS").unwrap();
        assert_eq!(dnas.state, "disabled");

        let mut log = online.log(OnlineLogRequest { backlog: true }).await.unwrap().into_inner();
        let first = log.next().await.unwrap().unwrap();
        assert!(!first.server.is_empty() && !first.text.is_empty());
        servers.log().info("MAS", "a line written now");
        loop {
            let line = log.next().await.unwrap().unwrap();
            if line.text == "a line written now" {
                assert_eq!((line.level.as_str(), line.server.as_str()), ("info", "MAS"));
                break;
            }
        }
    });
    drop(emulator);
    let _ = std::fs::remove_dir_all(&dir);
}
