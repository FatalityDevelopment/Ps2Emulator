//! A PINE client over a real socket against a served system.

use std::{
    io::{Read, Write},
    time::Duration,
};

use ps2_pine::{Debugger, Endpoint, Server, protocol::op};
use ps2_system::{BIOS_SIZE, Bios, System};

#[cfg(unix)]
fn endpoint() -> Endpoint {
    let path = std::env::temp_dir().join(format!("ps2-pine-test-{}.sock", std::process::id()));
    Endpoint::Unix(path)
}

#[cfg(not(unix))]
fn endpoint() -> Endpoint {
    Endpoint::Tcp(28_000 + (std::process::id() % 1000) as u16)
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

fn connect(endpoint: &Endpoint) -> Box<dyn Stream> {
    match endpoint {
        Endpoint::Tcp(port) => {
            Box::new(std::net::TcpStream::connect(("127.0.0.1", *port)).unwrap())
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => Box::new(std::os::unix::net::UnixStream::connect(path).unwrap()),
    }
}

#[test]
fn a_client_reads_memory_and_pauses_the_emulator() {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    system.ee.debug_write32(&mut system.bus, 0x0010_0000, 0xcafe_f00d);
    let server = Server::start(endpoint()).unwrap();
    let mut debugger = Debugger::default();

    let target = server.endpoint().clone();
    let client = std::thread::spawn(move || {
        let mut stream = connect(&target);
        // Read32 0x00100000, then Pause, then Status: one packet.
        let mut packet = vec![0, 0, 0, 0, op::READ32];
        packet.extend_from_slice(&0x0010_0000u32.to_le_bytes());
        packet.extend_from_slice(&[op::PAUSE, op::STATUS]);
        let size = packet.len() as u32;
        packet[..4].copy_from_slice(&size.to_le_bytes());
        stream.write_all(&packet).unwrap();
        let mut reply = [0u8; 13];
        stream.read_exact(&mut reply).unwrap();
        reply
    });
    while !client.is_finished() {
        debugger.serve(&mut system, &server, Duration::from_millis(10));
    }
    let reply = client.join().unwrap();
    assert_eq!(&reply[..5], &[13, 0, 0, 0, 0], "size and IPC_OK");
    assert_eq!(&reply[5..9], &0xcafe_f00du32.to_le_bytes());
    assert_eq!(&reply[9..], &1u32.to_le_bytes(), "paused");
    assert!(debugger.paused());
}

#[test]
fn a_second_server_on_the_same_endpoint_is_refused() {
    let endpoint = match endpoint() {
        Endpoint::Tcp(port) => Endpoint::Tcp(port + 1),
        #[cfg(unix)]
        Endpoint::Unix(path) => Endpoint::Unix(path.with_extension("second")),
    };
    let _first = Server::start(endpoint.clone()).unwrap();
    assert!(Server::start(endpoint).is_err());
}
