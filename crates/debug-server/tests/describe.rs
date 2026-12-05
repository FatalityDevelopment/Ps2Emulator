//! `Target.Describe` over a real socket: what the frontend tells the server
//! about the machine reaches clients.

mod common;

use common::Emulator;
use ps2_debug_server::cdp_proto::{DescribeRequest, target_client::TargetClient};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

async fn renderer(emulator: &Emulator) -> String {
    let mut target = TargetClient::connect(emulator.url()).await.unwrap();
    target.describe(DescribeRequest::default()).await.unwrap().into_inner().renderer
}

#[test]
fn describe_says_how_the_gs_draws() {
    let emulator = Emulator::start_full(
        false,
        |_| {},
        |session| session.server.set_renderer("GPU · Test Device".into()),
    );
    assert_eq!(runtime().block_on(renderer(&emulator)), "GPU · Test Device");
    // Unset: empty, as an emulator that does not say.
    let quiet = Emulator::start(false);
    assert_eq!(runtime().block_on(renderer(&quiet)), "");
}
