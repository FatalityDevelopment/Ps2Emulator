//! The protocol over a real socket, with the generated clients.

mod common;

use std::time::Duration;

use common::{Emulator, MAIN};
use ps2_debug_server::proto::{
    self, AddressSpace, Empty, breakpoints_client::BreakpointsClient, code_client::CodeClient,
    event, execution_client::ExecutionClient, memory_client::MemoryClient, paused::Reason,
    registers_client::RegistersClient, session_client::SessionClient, set_register_request::File,
    step_request::Kind,
};
use tokio_stream::StreamExt;
use tonic::{Code, Streaming};

const T0: u32 = 8;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// The next `Paused` event, skipping others.
async fn next_pause(events: &mut Streaming<proto::Event>) -> proto::Paused {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("an event within 10 s")
            .expect("the stream stays open")
            .unwrap();
        if let Some(event::Kind::Paused(paused)) = event.kind {
            return paused;
        }
    }
}

#[test]
fn hello_describes_the_server() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut session = SessionClient::connect(emulator.url()).await.unwrap();
        let hello = session
            .hello(proto::HelloRequest { client_name: "test".into() })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(hello.protocol_version, ps2_debug_server::PROTOCOL_VERSION);
        assert!(hello.services.iter().any(|s| s == "ps2debug.v1.Memory"));
        let ram = hello.spaces.iter().find(|s| s.space == AddressSpace::EeRam as i32).unwrap();
        assert_eq!(ram.size, 32 << 20);
        let second = session.hello(proto::HelloRequest::default()).await.unwrap().into_inner();
        assert_ne!(hello.client_id, second.client_id, "each hello gets its own client id");
        let status = session.status(proto::StatusRequest {}).await.unwrap().into_inner();
        assert!(!status.paused && !status.armed);
    });
}

#[test]
fn pausing_stepping_and_registers() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut session = SessionClient::new(channel.clone());
        let mut execution = ExecutionClient::new(channel.clone());
        let mut registers = RegistersClient::new(channel.clone());
        let mut events = session.events(proto::EventsRequest {}).await.unwrap().into_inner();

        let refused = execution.step(proto::StepRequest { kind: Kind::Into.into() }).await;
        assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition, "stepping needs a pause");

        execution.pause(proto::PauseRequest { client: 7 }).await.unwrap();
        let paused = next_pause(&mut events).await;
        assert_eq!((paused.reason, paused.client), (Reason::Requested as i32, 7));

        let set = |file: File, index, value| proto::SetRegisterRequest {
            file: file.into(),
            index,
            value: Some(proto::U128 { lo: value, hi: 0 }),
        };
        registers.set(set(File::EePc, 0, u64::from(MAIN))).await.unwrap();
        registers.set(set(File::EeGpr, T0, 41)).await.unwrap();
        execution.step(proto::StepRequest { kind: Kind::Into.into() }).await.unwrap();
        assert_eq!(next_pause(&mut events).await.reason, Reason::Step as i32);
        let ee = registers.ee(Empty {}).await.unwrap().into_inner();
        assert_eq!((ee.pc, ee.gpr[T0 as usize].lo), (MAIN + 4, 42));
        assert_eq!(ee.gpr.len(), 32);
        let bad = registers.set(set(File::EeGpr, 32, 0)).await;
        assert_eq!(bad.unwrap_err().code(), Code::InvalidArgument);

        execution.resume(Empty {}).await.unwrap();
        let status = session.status(proto::StatusRequest {}).await.unwrap().into_inner();
        assert!(!status.paused);
    });
}

#[test]
fn memory_by_space_with_partial_reads() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut memory = MemoryClient::connect(emulator.url())
            .await
            .unwrap()
            .max_decoding_message_size(ps2_debug_server::MAX_MESSAGE_BYTES);
        let write = proto::WriteRequest {
            space: AddressSpace::EeVirtual.into(),
            offset: 0xa003_0000,
            data: vec![1, 2, 3, 4],
        };
        assert_eq!(memory.write(write).await.unwrap().into_inner().written, 4);
        let read = |space: AddressSpace, offset, length| proto::ReadRequest {
            space: space.into(),
            offset,
            length,
        };
        let reply = memory.read(read(AddressSpace::EeRam, 0x3_0000, 4)).await.unwrap().into_inner();
        assert_eq!((reply.data, reply.unmapped_at), (vec![1, 2, 3, 4], None));

        let edge =
            memory.read(read(AddressSpace::EeRam, (32 << 20) - 2, 8)).await.unwrap().into_inner();
        assert_eq!((edge.data.len(), edge.unmapped_at), (2, Some(32 << 20)), "partial read");

        let whole = memory.read(read(AddressSpace::EeRam, 0, 32 << 20)).await.unwrap().into_inner();
        assert_eq!(whole.data.len(), 32 << 20, "all of main RAM in one reply");

        let rom =
            proto::WriteRequest { space: AddressSpace::Bios.into(), offset: 0, data: vec![0] };
        assert_eq!(memory.write(rom).await.unwrap_err().code(), Code::InvalidArgument);
        let unknown = memory.read(read(AddressSpace::Unspecified, 0, 4)).await;
        assert_eq!(unknown.unwrap_err().code(), Code::InvalidArgument);
    });
}

#[test]
fn breakpoints_watchpoints_and_disassembly() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let channel =
            tonic::transport::Endpoint::new(emulator.url()).unwrap().connect().await.unwrap();
        let mut session = SessionClient::new(channel.clone());
        let mut points = BreakpointsClient::new(channel.clone());
        let mut execution = ExecutionClient::new(channel.clone());
        let mut code = CodeClient::new(channel.clone());
        let mut events = session.events(proto::EventsRequest {}).await.unwrap().into_inner();

        let breakpoint = proto::SetBreakpointRequest {
            client: 1,
            address: MAIN | 0x2000_0000,
            ..Default::default()
        };
        let id = points.set_breakpoint(breakpoint).await.unwrap().into_inner().id;
        let paused = next_pause(&mut events).await;
        assert_eq!(
            (paused.reason, paused.breakpoint, paused.pc),
            (Reason::Breakpoint as i32, id, MAIN)
        );
        assert!(session.status(proto::StatusRequest {}).await.unwrap().into_inner().armed);

        let list = points.list(Empty {}).await.unwrap().into_inner();
        assert_eq!(list.breakpoints.len(), 1);
        assert!(list.breakpoints[0].hits >= 1);
        points.remove(proto::PointRequest { id }).await.unwrap();
        let gone = points.remove(proto::PointRequest { id }).await;
        assert_eq!(gone.unwrap_err().code(), Code::NotFound);

        let scratchpad = proto::SetWatchpointRequest {
            space: AddressSpace::Scratchpad.into(),
            length: 4,
            ..Default::default()
        };
        assert_eq!(
            points.set_watchpoint(scratchpad).await.unwrap_err().code(),
            Code::InvalidArgument
        );

        let lines = code
            .disassemble(proto::DisassembleRequest {
                address: MAIN,
                count: 3,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
            .lines;
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].address, lines[0].word), (MAIN, common::PROGRAM[0]));
        assert!(lines[0].text.starts_with("addiu"), "{}", lines[0].text);
        let device = code
            .disassemble(proto::DisassembleRequest {
                address: 0xb000_0000,
                count: 4,
                ..Default::default()
            })
            .await;
        assert!(device.unwrap().into_inner().lines.is_empty(), "stops at unmapped memory");
        // Given words are disassembled where they would be, not read: a
        // branch's target follows the address, unmapped memory or not.
        let given = proto::DisassembleRequest {
            address: 0xb000_0000,
            count: 0,
            words: vec![common::PROGRAM[0], common::PROGRAM[1]],
            ..Default::default()
        };
        let lines = code.disassemble(given).await.unwrap().into_inner().lines;
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[1].address, lines[1].word), (0xb000_0004, common::PROGRAM[1]));
        assert!(lines[0].text.starts_with("addiu"), "{}", lines[0].text);
        assert!(lines[1].text.contains("b0000000"), "{}", lines[1].text);

        execution.resume(Empty {}).await.unwrap();
        assert!(!session.status(proto::StatusRequest {}).await.unwrap().into_inner().armed);
    });
}

#[test]
fn read_many_batches_reads_in_order() {
    let emulator = Emulator::start(false);
    runtime().block_on(async {
        let mut memory = MemoryClient::connect(emulator.url()).await.unwrap();
        let read = |space: AddressSpace, offset, length| proto::ReadRequest {
            space: space.into(),
            offset,
            length,
        };
        let write = proto::WriteRequest {
            space: AddressSpace::IopRam.into(),
            offset: 0x200,
            data: vec![9, 8, 7],
        };
        memory.write(write).await.unwrap();
        let reads = vec![
            read(AddressSpace::EeVirtual, u64::from(MAIN), 4),
            read(AddressSpace::IopRam, 0x200, 3),
            read(AddressSpace::EeRam, (32 << 20) - 1, 4),
        ];
        let replies =
            memory.read_many(proto::ReadManyRequest { reads }).await.unwrap().into_inner().replies;
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0].data, common::PROGRAM[0].to_le_bytes());
        assert_eq!(replies[1].data, [9, 8, 7]);
        assert_eq!((replies[2].data.len(), replies[2].unmapped_at), (1, Some(32 << 20)));

        let bad = vec![read(AddressSpace::EeRam, 0, 4), read(AddressSpace::Unspecified, 0, 4)];
        let refused = memory.read_many(proto::ReadManyRequest { reads: bad }).await;
        assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
        let huge = vec![read(AddressSpace::EeRam, 0, 32 << 20); 3];
        let refused = memory.read_many(proto::ReadManyRequest { reads: huge }).await;
        assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument, "over the message limit");
    });
}
