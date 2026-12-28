//! The Patches and Pads services over a real socket.

mod common;

use std::time::Duration;

use common::Emulator;
use ps2_debug_server::proto::{
    self, AddressSpace, Empty, PadButton, execution_client::ExecutionClient,
    memory_client::MemoryClient, pads_client::PadsClient, patches_client::PatchesClient,
    session_client::SessionClient,
};
use tonic::Code;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

async fn word(memory: &mut MemoryClient<tonic::transport::Channel>, at: u64) -> u32 {
    let request = proto::ReadRequest { space: AddressSpace::EeRam.into(), offset: at, length: 4 };
    let data = memory.read(request).await.unwrap().into_inner().data;
    u32::from_le_bytes(data.try_into().unwrap())
}

/// Waits until `fields` more fields have run.
async fn wait_fields(channel: &tonic::transport::Channel, fields: u64) {
    let session = SessionClient::new(channel.clone());
    let now = || {
        let mut session = session.clone();
        async move { session.status(proto::StatusRequest {}).await.unwrap().into_inner().fields }
    };
    let until = now().await + fields;
    while now().await < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn patches_hold_values_against_the_game() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut patches = PatchesClient::new(channel.clone());
        let mut memory = MemoryClient::new(channel.clone());

        let set = proto::SetPatchRequest {
            name: "Infinite health".into(),
            codes: "Infinite health\n20030000 000003E7\nF21F0000 DEADBEEF\n80000000 00000000\n"
                .into(),
            enabled: true,
        };
        let info = patches.set(set).await.unwrap().into_inner();
        assert_eq!((info.rows, info.errors.len()), (2, 1), "{info:?}");
        wait_fields(&channel, 2).await;
        assert_eq!(word(&mut memory, 0x30000).await, 999);
        let iop =
            proto::ReadRequest { space: AddressSpace::IopRam.into(), offset: 0x1f_0000, length: 4 };
        let data = memory.read(iop).await.unwrap().into_inner().data;
        assert_eq!(data, 0xdead_beef_u32.to_le_bytes(), "F2 writes IOP RAM");

        // The "game" writes; the patch writes back the next field.
        let write = proto::WriteRequest {
            space: AddressSpace::EeRam.into(),
            offset: 0x30000,
            data: 5u32.to_le_bytes().to_vec(),
        };
        memory.write(write.clone()).await.unwrap();
        wait_fields(&channel, 2).await;
        assert_eq!(word(&mut memory, 0x30000).await, 999);

        let off = proto::EnablePatchRequest { name: "Infinite health".into(), enabled: false };
        assert!(!patches.enable(off).await.unwrap().into_inner().enabled);
        memory.write(write).await.unwrap();
        wait_fields(&channel, 2).await;
        assert_eq!(word(&mut memory, 0x30000).await, 5, "disabled");

        let list = patches.list(Empty {}).await.unwrap().into_inner().patches;
        assert!(list[0].applied > 0);
        patches.remove(proto::PatchRef { name: "Infinite health".into() }).await.unwrap();
        let gone = patches.remove(proto::PatchRef { name: "Infinite health".into() }).await;
        assert_eq!(gone.unwrap_err().code(), Code::NotFound);
    });
}

#[test]
fn pads_hold_and_press() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut pads = PadsClient::new(channel.clone());
        let hold = proto::PadInputRequest {
            port: 0,
            buttons: vec![PadButton::PadCross.into(), PadButton::PadStart.into()],
            sticks: None,
        };
        let state = pads.hold(hold).await.unwrap().into_inner();
        assert_eq!(state.held, [PadButton::PadCross as i32, PadButton::PadStart as i32]);
        assert!(state.connected);

        let press = proto::PressRequest {
            port: 0,
            buttons: vec![PadButton::PadCircle.into()],
            sticks: None,
            fields: 2,
        };
        // Paused, so that no field ends before the answer is made.
        let mut execution = ExecutionClient::new(channel.clone());
        execution.pause(proto::PauseRequest { client: 0 }).await.unwrap();
        assert_eq!(pads.press(press).await.unwrap().into_inner().fields_left, 2);
        execution.resume(Empty {}).await.unwrap();
        wait_fields(&channel, 4).await;
        let after = pads.get(proto::PadPort { port: 0 }).await.unwrap().into_inner();
        assert!(after.held.is_empty(), "the press ended: {after:?}");

        let bad = proto::PadInputRequest { port: 2, ..Default::default() };
        assert_eq!(pads.hold(bad).await.unwrap_err().code(), Code::InvalidArgument);
    });
}
