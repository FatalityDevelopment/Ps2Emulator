//! CDP's State service over a real socket: slots, files and inline states
//! put the whole machine back.

mod common;

use common::Emulator;
use ps2_debug_server::cdp_proto::{
    self as cdp, Address, AddressRange, delete_state_request, load_state_request,
    memory_client::MemoryClient, save_state_request, session_client::SessionClient,
    state_client::StateClient,
};
use std::time::{Duration, Instant};
use tonic::{Code, transport::Channel};

/// A word of EE RAM the test program never touches.
const MARK: u64 = 0x0010_0000;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

async fn mark(memory: &mut MemoryClient<Channel>) -> u32 {
    let range = Some(AddressRange { space: "ee-ram".into(), address: MARK, length: 4 });
    let data = memory.read(cdp::ReadMemoryRequest { range, peek: true }).await.unwrap();
    u32::from_le_bytes(data.into_inner().data.try_into().unwrap())
}

async fn set_mark(memory: &mut MemoryClient<Channel>, value: u32) {
    let address = Some(Address { space: "ee-ram".into(), address: MARK });
    let request = cdp::WriteMemoryRequest { address, data: value.to_le_bytes().to_vec() };
    memory.write(request).await.unwrap();
}

fn save(target: save_state_request::Target) -> cdp::SaveStateRequest {
    cdp::SaveStateRequest { target: Some(target), with_screenshot: false }
}

fn load(source: load_state_request::Source) -> cdp::LoadStateRequest {
    cdp::LoadStateRequest { source: Some(source) }
}

#[test]
fn slots_files_and_inline_states_put_the_machine_back() {
    let emulator = Emulator::start(false);
    let dir = std::env::temp_dir().join(format!("ps2-states-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    runtime().block_on(async {
        let channel = tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await;
        let channel = channel.unwrap();
        // A state is ~40 MiB: more than tonic's default message limit.
        let mut states = StateClient::new(channel.clone())
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        let mut memory = MemoryClient::new(channel);
        use load_state_request::Source;
        use save_state_request::Target;

        set_mark(&mut memory, 1).await;
        let saved = states.save(save(Target::Slot(3))).await.unwrap().into_inner();
        let entry = saved.state.unwrap();
        assert_eq!(entry.slot, Some(3));
        assert!(entry.size > 32 << 20, "the whole machine, not only EE RAM");
        let listed = states.list(cdp::ListStatesRequest {}).await.unwrap().into_inner();
        assert_eq!(listed.states.iter().map(|s| s.slot).collect::<Vec<_>>(), [Some(3)]);
        set_mark(&mut memory, 2).await;
        states.load(load(Source::Slot(3))).await.unwrap();
        assert_eq!(mark(&mut memory).await, 1, "the slot put RAM back");

        let file = dir.join("one.state");
        states.save(save(Target::Path(file.display().to_string()))).await.unwrap();
        set_mark(&mut memory, 3).await;
        states.load(load(Source::Path(file.display().to_string()))).await.unwrap();
        assert_eq!(mark(&mut memory).await, 1, "the file put RAM back");

        let inline = states.save(save(Target::Inline(true))).await.unwrap().into_inner();
        assert_eq!(inline.data.len() as u64, inline.state.unwrap().size);
        set_mark(&mut memory, 4).await;
        states.load(load(Source::Data(inline.data))).await.unwrap();
        assert_eq!(mark(&mut memory).await, 1, "the inline bytes put RAM back");

        // Refusals change nothing.
        set_mark(&mut memory, 5).await;
        let bad = states.load(load(Source::Data(b"junk".to_vec()))).await.unwrap_err();
        assert_eq!(bad.code(), Code::FailedPrecondition);
        assert_eq!(mark(&mut memory).await, 5);
        assert_eq!(states.load(load(Source::Slot(4))).await.unwrap_err().code(), Code::NotFound);
        let far = states.save(save(Target::Slot(99))).await.unwrap_err();
        assert_eq!(far.code(), Code::OutOfRange);

        // Deleting: slots, state files, and nothing else.
        use delete_state_request::Target as Delete;
        let delete = |target| cdp::DeleteStateRequest { target: Some(target) };
        states.delete(delete(Delete::Slot(3))).await.unwrap();
        assert!(
            states.list(cdp::ListStatesRequest {}).await.unwrap().into_inner().states.is_empty()
        );
        states.delete(delete(Delete::Path(file.display().to_string()))).await.unwrap();
        assert!(!file.exists());
        let other = dir.join("notes.txt");
        std::fs::write(&other, "not a state").unwrap();
        let kept = states.delete(delete(Delete::Path(other.display().to_string()))).await;
        assert_eq!(kept.unwrap_err().code(), Code::FailedPrecondition);
        assert!(other.exists(), "a file that is not a state is left alone");
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The emulator's field count, from `Session.Status`.
async fn frame(session: &mut SessionClient<Channel>) -> u64 {
    session.status(cdp::StatusRequest {}).await.unwrap().into_inner().frame
}

/// Waits until the field count passes `after` and says how long that took.
async fn field_after(session: &mut SessionClient<Channel>, after: u64) -> Duration {
    let started = Instant::now();
    while frame(session).await <= after {
        assert!(started.elapsed() < Duration::from_secs(60), "no field after {after}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    started.elapsed()
}

#[test]
fn a_running_machine_goes_on_from_a_loaded_state_at_once() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel = tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await;
        let channel = channel.unwrap();
        let mut states = StateClient::new(channel.clone())
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        let mut session = SessionClient::new(channel);

        states.save(save(save_state_request::Target::Slot(0))).await.unwrap();
        // Many fields on, so going back to the state undoes a long stretch.
        let saved_at = frame(&mut session).await;
        let stretch = field_after(&mut session, saved_at + 20).await;
        states.load(load(load_state_request::Source::Slot(0))).await.unwrap();
        // The loaded machine's clock is the saved one's; fields go on being
        // counted as they run, not after that stretch is run again.
        let loaded_at = frame(&mut session).await;
        let next = field_after(&mut session, loaded_at + 1).await;
        assert!(next < stretch / 4, "next fields took {next:?}; the stretch took {stretch:?}");
    });
}
