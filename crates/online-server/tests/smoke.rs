//! Starts the `ps2-online` program on free ports and drives it through its
//! control channel, as Code Designer Studio does.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use ps2_online_server::proto::{
    Empty, NetDirection, SetCaptureRequest, TakeCapturedRequest, network_client::NetworkClient,
    online_client::OnlineClient,
};

fn free_tcp() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_udp() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A folder of its own for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ps2-online-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Settings with every server on a free port and the data in `dir`. NAT is
/// off: it also takes SOCOM 1's fixed port, which only one test at a time
/// could have.
fn settings(dir: &Path, mls_port: u16) -> PathBuf {
    let json = serde_json(&[
        ("dataDirectory", format!("{:?}", dir.join("data").display().to_string())),
        ("dnasEnabled", "false".into()),
        ("dnsPort", free_udp().to_string()),
        ("natPort", "0".into()),
        ("patchPort", free_tcp().to_string()),
        ("muisPort", free_tcp().to_string()),
        ("masPort", free_tcp().to_string()),
        ("mlsPort", mls_port.to_string()),
        ("dmePort", free_tcp().to_string()),
        ("debugApiPort", "0".into()),
    ]);
    let path = dir.join("settings.json");
    std::fs::write(&path, json).unwrap();
    path
}

fn serde_json(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields.iter().map(|(k, v)| format!("{k:?}:{v}")).collect();
    format!("{{{}}}", body.join(","))
}

/// The running program, its standard error read on a thread (a full pipe
/// would stall it); killed if a test fails before it stops.
struct Program(Child, Option<std::thread::JoinHandle<String>>);

impl Program {
    /// Everything it wrote to standard error, once it has exited.
    fn stderr(&mut self) -> String {
        self.1.take().map(|reader| reader.join().unwrap()).unwrap_or_default()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(settings: &Path, port_file: &Path) -> Program {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ps2-online"))
        .arg("--settings")
        .arg(settings)
        .args(["--bind", "127.0.0.1", "--server-ip", "127.0.0.1", "--control-port", "0"])
        .arg("--port-file")
        .arg(port_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        text
    });
    Program(child, Some(reader))
}

/// The control port, once the port file names it.
fn control_port(program: &mut Program, port_file: &Path) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(text) = std::fs::read_to_string(port_file) {
            let digits: String = text
                .trim_start_matches("{\"port\":")
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            return digits.parse().unwrap_or_else(|_| panic!("port file {text:?}"));
        }
        if let Some(status) = program.0.try_wait().unwrap() {
            panic!("ps2-online exited ({status}): {}", program.stderr());
        }
        assert!(Instant::now() < deadline, "no port file");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn status_is_running_and_the_servers_traffic_is_captured() {
    let dir = scratch("smoke");
    let mls_port = free_tcp();
    let port_file = dir.join("port.json");
    let mut program = start(&settings(&dir, mls_port), &port_file);
    let url = format!("http://127.0.0.1:{}", control_port(&mut program, &port_file));
    runtime().block_on(async {
        let mut online = OnlineClient::connect(url.clone()).await.unwrap();
        let status = online.status(Empty {}).await.unwrap().into_inner();
        assert!(status.running);
        assert_eq!(status.server_ip, "127.0.0.1");
        let mls = status.servers.iter().find(|s| s.name == "MLS").unwrap();
        assert_eq!(mls.state, "online");
        assert_eq!(mls.address, format!("127.0.0.1:{mls_port}"));

        let mut network = NetworkClient::connect(url).await.unwrap();
        let request = SetCaptureRequest { enable: true, direction: 0, max_queue: 0 };
        assert!(network.set_capture(request).await.unwrap().into_inner().capturing);
        let mut console = TcpStream::connect(("127.0.0.1", mls_port)).unwrap();
        console.write_all(b"\x00\x01\x00X").unwrap(); // not a whole Medius packet
        let client_port = console.local_addr().unwrap().port();
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while frames.len() < 4 && Instant::now() < deadline {
            let take = TakeCapturedRequest { max: 0 };
            frames.extend(network.take_captured(take).await.unwrap().into_inner().frames);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(frames.len() >= 4, "{} frames", frames.len());
        // The handshake, then the payload, from the console's port to MLS.
        let directions: Vec<i32> = frames[..4].iter().map(|f| f.direction).collect();
        let (tx, rx) = (NetDirection::NetTx as i32, NetDirection::NetRx as i32);
        assert_eq!(directions, [tx, rx, tx, tx]);
        let data = &frames[3].data;
        assert_eq!(u16::from_be_bytes([data[34], data[35]]), client_port);
        assert_eq!(u16::from_be_bytes([data[36], data[37]]), mls_port);
        assert_eq!(&data[54..], b"\x00\x01\x00X");
        assert!(frames[3].summary.contains("TCP"), "{}", frames[3].summary);
    });
    // Closing standard input stops it cleanly.
    drop(program.0.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = program.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still running after stdin closed");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}: {}", program.stderr());
    assert!(!port_file.exists(), "the port file is removed on exit");
    drop(program);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_port_in_use_stops_it_with_one_line() {
    let dir = scratch("busy");
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let port_file = dir.join("port.json");
    let mut program = start(&settings(&dir, port), &port_file);
    let status = program.0.wait().unwrap();
    let stderr = program.stderr();
    assert!(!status.success());
    let last = stderr.lines().last().unwrap_or_default();
    assert!(last.starts_with("ps2-online: MLS: cannot listen on"), "{stderr}");
    assert!(!port_file.exists());
    drop(taken);
    let _ = std::fs::remove_dir_all(&dir);
}
