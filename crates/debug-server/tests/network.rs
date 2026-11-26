//! The Network service over a real socket.

mod common;

use std::sync::{Arc, Mutex};

use common::Emulator;
use ps2_debug_server::proto::{
    self, CaptureFilter, Empty, NetDirection, NetProtocol, capture_filter::By,
    network_client::NetworkClient,
};
use ps2_dev9::NetBackend;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// Keeps what the PS2 sends.
struct Sink(Arc<Mutex<Vec<Vec<u8>>>>);

impl NetBackend for Sink {
    fn send(&mut self, frame: &[u8]) {
        self.0.lock().unwrap().push(frame.to_vec());
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        None
    }
}

/// A UDP frame from the PS2 (192.0.2.100:1234) to a DNS server.
fn dns_frame() -> Vec<u8> {
    let mut f = vec![0xff; 6];
    f.extend([0x00, 0x04, 0x1f, 0x82, 0x30, 0x31, 0x08, 0x00]);
    let mut ip = vec![0x45, 0, 0, 28, 0, 0, 0, 0, 64, 17, 0, 0, 192, 0, 2, 100, 192, 0, 2, 1];
    ip.extend([0x04, 0xd2, 0x00, 0x35, 0x00, 0x08, 0x00, 0x00]);
    f.extend(ip);
    f
}

#[test]
fn without_an_adapter_nothing_is_attached() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut network = NetworkClient::connect(emulator.url()).await.unwrap();
        let status = network.status(Empty {}).await.unwrap().into_inner();
        assert!(!status.attached);
        let inject =
            proto::InjectRequest { direction: NetDirection::NetTx.into(), frame: dns_frame() };
        assert!(!network.inject(inject).await.unwrap().into_inner().accepted);
    });
}

#[test]
fn frames_are_captured_filtered_and_sent() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sink = Sink(Arc::clone(&sent));
    let emulator =
        Emulator::start_with(false, move |system| system.bus.dev9.attach(Box::new(sink)));
    runtime().block_on(async {
        let mut network = NetworkClient::connect(emulator.url()).await.unwrap();
        let status = network.status(Empty {}).await.unwrap().into_inner();
        assert!(status.attached && status.mac == "00:04:1f:82:30:31", "{status:?}");

        let capture = proto::SetCaptureRequest {
            enable: true,
            direction: NetDirection::NetBoth.into(),
            max_queue: 0,
        };
        assert!(network.set_capture(capture).await.unwrap().into_inner().capturing);
        let only_tcp = CaptureFilter { by: Some(By::Protocol(NetProtocol::NetTcp.into())) };
        network.set_filter(only_tcp).await.unwrap();
        let inject =
            proto::InjectRequest { direction: NetDirection::NetTx.into(), frame: dns_frame() };
        assert!(network.inject(inject.clone()).await.unwrap().into_inner().accepted);
        let take = proto::TakeCapturedRequest { max: 0 };
        assert!(
            network.take_captured(take).await.unwrap().into_inner().frames.is_empty(),
            "not TCP"
        );

        let only_dns = CaptureFilter { by: Some(By::Protocol(NetProtocol::NetDns.into())) };
        network.set_filter(only_dns).await.unwrap();
        network.inject(inject).await.unwrap();
        let frames = network.take_captured(take).await.unwrap().into_inner().frames;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].direction, NetDirection::NetTx as i32);
        assert_eq!(frames[0].data, dns_frame());
        assert!(
            frames[0].summary.contains("UDP") && frames[0].summary.contains("192.0.2.100"),
            "{}",
            frames[0].summary
        );

        let status = network.status(Empty {}).await.unwrap().into_inner();
        assert_eq!((status.tx_packets, status.ip.as_str()), (2, "192.0.2.100"));
        assert_eq!(sent.lock().unwrap().len(), 2, "both went out to the backend");
        let bad = CaptureFilter { by: Some(By::Ip("nowhere".into())) };
        assert_eq!(network.set_filter(bad).await.unwrap_err().code(), tonic::Code::InvalidArgument);
    });
}
