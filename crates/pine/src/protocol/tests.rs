use ps2_system::{BIOS_SIZE, Bios};

use super::*;

/// A system with a two-instruction spin loop at `0x8000_1000`.
fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let ee = &mut system.ee;
    ee.debug_write32(&mut system.bus, 0x8000_1000, 0x1000_ffff); // b .
    ee.debug_write32(&mut system.bus, 0x8000_1004, 0); // nop
    ee.set_pc(0x8000_1000);
    system
}

/// Builds a packet body from commands.
fn body(commands: &[&[u8]]) -> Vec<u8> {
    commands.concat()
}

fn cmd(opcode: u8, args: &[&[u8]]) -> Vec<u8> {
    let mut command = vec![opcode];
    for arg in args {
        command.extend_from_slice(arg);
    }
    command
}

/// Runs a packet; returns the results after the five-byte header, after
/// checking the header says OK and the size matches.
fn ok(system: &mut System, debugger: &mut Debugger, commands: &[&[u8]]) -> Vec<u8> {
    let (reply, failure) = handle(&body(commands), system, debugger);
    assert_eq!(failure, None);
    assert_eq!(reply[4], IPC_OK);
    assert_eq!(u32::from_le_bytes(reply[..4].try_into().unwrap()) as usize, reply.len());
    reply[5..].to_vec()
}

fn fails(system: &mut System, debugger: &mut Debugger, commands: &[&[u8]]) -> Failure {
    let (reply, failure) = handle(&body(commands), system, debugger);
    assert_eq!(reply, [5, 0, 0, 0, IPC_FAIL]);
    failure.expect("a failure")
}

fn u32s(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

#[test]
fn memory_commands_share_a_packet() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let addr = 0x0010_0000u32.to_le_bytes();
    let results = ok(
        &mut system,
        &mut debugger,
        &[
            &cmd(op::WRITE32, &[&addr, &0x1122_3344u32.to_le_bytes()]),
            &cmd(op::READ32, &[&addr]),
            &cmd(op::READ8, &[&addr]),
            &cmd(op::READ16, &[&0x8010_0002u32.to_le_bytes()]),
            &cmd(op::WRITE64, &[&0x0010_0008u32.to_le_bytes(), &u64::MAX.to_le_bytes()]),
            &cmd(op::READ64, &[&0xa010_0008u32.to_le_bytes()]),
        ],
    );
    assert_eq!(&results[..4], &0x1122_3344u32.to_le_bytes());
    assert_eq!(results[4], 0x44);
    assert_eq!(&results[5..7], &0x1122u16.to_le_bytes(), "KSEG0 alias");
    assert_eq!(&results[7..], &u64::MAX.to_le_bytes(), "KSEG1 alias");
}

#[test]
fn any_failed_command_fails_the_whole_packet() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let read = cmd(op::READ32, &[&0u32.to_le_bytes()]);
    let failure = fails(&mut system, &mut debugger, &[&read, &[0x09, 0]]);
    assert_eq!(failure, Failure::Unsupported(0x09), "save states");
    assert_eq!(fails(&mut system, &mut debugger, &[&[op::READ32, 0, 0]]), Failure::Truncated);
    assert_eq!(
        fails(&mut system, &mut debugger, &[&[op::STEP]]),
        Failure::Rejected(op::STEP),
        "running"
    );
}

#[test]
fn info_strings_and_status() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    debugger.game.serial = "SLUS-21234".into();
    let results = ok(&mut system, &mut debugger, &[&[op::ID], &[op::TITLE], &[op::STATUS]]);
    assert_eq!(&results[..4], &11u32.to_le_bytes());
    assert_eq!(&results[4..15], b"SLUS-21234\0");
    assert_eq!(&results[15..20], &[1, 0, 0, 0, 0], "empty title: just the NUL");
    assert_eq!(&results[20..], &STATUS_RUNNING.to_le_bytes());
    let version = ok(&mut system, &mut debugger, &[&[op::VERSION]]);
    assert!(version[4..].starts_with(b"Ps2Emulator "));
}

#[test]
fn pause_step_and_program_counter() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let results =
        ok(&mut system, &mut debugger, &[&[op::PAUSE], &[op::GET_PROGRAM_COUNTER], &[op::STATUS]]);
    assert_eq!(&results[..4], &0x8000_1000u32.to_le_bytes());
    assert_eq!(results[4], 1, "paused");
    assert_eq!(&results[5..], &STATUS_PAUSED.to_le_bytes());
    // The branch, then its delay slot: back at the loop head.
    assert_eq!(ok(&mut system, &mut debugger, &[&[op::STEP]]), 0x8000_1004u32.to_le_bytes());
    assert_eq!(ok(&mut system, &mut debugger, &[&[op::STEP]]), 0x8000_1000u32.to_le_bytes());
    // Step into takes a branch with its delay slot.
    ok(&mut system, &mut debugger, &[&[op::STEP_INTO]]);
    assert_eq!(system.ee.pc(), 0x8000_1000);
    ok(&mut system, &mut debugger, &[&[op::RESUME]]);
    debugger.run(&mut system, 100).unwrap();
    assert!(!debugger.paused() && system.ee.cycles() >= 100);
}

#[test]
fn breakpoints_pause_the_run_loop() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let bp = 0xa000_1004u32.to_le_bytes(); // KSEG1 form of the delay slot
    ok(&mut system, &mut debugger, &[&cmd(op::SET_BREAKPOINT, &[&bp])]);
    debugger.run(&mut system, 1000).unwrap();
    assert!(debugger.paused());
    assert_eq!(system.ee.pc(), 0x8000_1004);
    let listed = ok(&mut system, &mut debugger, &[&[op::LIST_BREAKPOINTS, 0xff]]);
    assert_eq!(listed, [&1u32.to_le_bytes()[..], &0x8000_1004u32.to_le_bytes(), &[1, 0]].concat());
    // Resuming does not stop again at the same PC straight away.
    ok(&mut system, &mut debugger, &[&[op::RESUME]]);
    debugger.run(&mut system, 1).unwrap();
    assert!(!debugger.paused());
    debugger.run(&mut system, 1000).unwrap();
    assert!(debugger.paused(), "hit again a loop later");
    ok(&mut system, &mut debugger, &[&cmd(op::CLEAR_BREAKPOINT, &[&bp])]);
    let failure = fails(&mut system, &mut debugger, &[&cmd(op::CLEAR_BREAKPOINT, &[&bp])]);
    assert_eq!(failure, Failure::Rejected(op::CLEAR_BREAKPOINT));
}

#[test]
fn step_over_runs_calls_to_their_return() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let ee = &mut system.ee;
    // 0x2000: jal 0x3000; nop; then spin. 0x3000: jr ra; addiu v0, zero, 7.
    ee.debug_write32(&mut system.bus, 0x8000_2000, 0x0c00_0c00);
    ee.debug_write32(&mut system.bus, 0x8000_2004, 0);
    ee.debug_write32(&mut system.bus, 0x8000_2008, 0x1000_ffff);
    ee.debug_write32(&mut system.bus, 0x8000_3000, 0x03e0_0008);
    ee.debug_write32(&mut system.bus, 0x8000_3004, 0x2402_0007);
    ee.set_pc(0x8000_2000);
    ok(&mut system, &mut debugger, &[&[op::PAUSE], &[op::STEP_OVER]]);
    debugger.run(&mut system, 1000).unwrap();
    assert!(debugger.paused());
    assert_eq!((system.ee.pc(), system.ee.gpr(2)), (0x8000_2008, 7), "after the call");
}

#[test]
fn registers_read_and_write() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    system.ee.set_gpr(5, 0xdead_beef);
    let all = u32s(&ok(&mut system, &mut debugger, &[&[op::GET_REGISTERS]]));
    assert_eq!(all.len(), 35);
    assert_eq!((all[5], all[32]), (0xdead_beef, 0x8000_1000));

    let set = |cat: u8, index: u8, value: u128| {
        cmd(op::SET_REGISTER, &[&[0, cat, index], &value.to_le_bytes()])
    };
    let failure = fails(&mut system, &mut debugger, &[&set(0, 5, 1)]);
    assert_eq!(failure, Failure::Rejected(op::SET_REGISTER), "only while paused");
    ok(&mut system, &mut debugger, &[&[op::PAUSE], &set(0, 6, u128::MAX), &set(4, 3, 0x1234)]);
    let get = |cat: u8, index: u8| cmd(op::GET_REGISTER, &[&[0, cat, index]]);
    let values =
        ok(&mut system, &mut debugger, &[&get(0, 6), &get(4, 3), &get(0, 32), &get(6, 15)]);
    assert_eq!(&values[..16], &u128::MAX.to_le_bytes());
    assert_eq!(&values[16..32], &0x1234u128.to_le_bytes(), "VU0 VF3");
    assert_eq!(&values[32..36], &0x8000_1000u32.to_le_bytes(), "PC");
    assert_ne!(u128::from_le_bytes(values[48..].try_into().unwrap()), 0, "GS CSR has its ID");
}

#[test]
fn batches_read_and_write_slices() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let item = |addr: u32| addr.to_le_bytes();
    let write = cmd(
        op::WRITE_MEM_BATCH,
        &[
            &[0],
            &2u16.to_le_bytes(),
            &2u16.to_le_bytes(),
            &item(0x0020_0000),
            &[1, 2],
            &item(0x0020_0010),
            &[3, 4],
        ],
    );
    let written = ok(&mut system, &mut debugger, &[&write]);
    assert_eq!(&written[..3], &[0, 2, 0], "success, 2 items");
    let read = cmd(
        op::READ_MEM_BATCH,
        &[&[0], &2u16.to_le_bytes(), &1u16.to_le_bytes(), &item(0x8020_0010)],
    );
    let results = ok(&mut system, &mut debugger, &[&read]);
    assert_eq!(
        &results[3..],
        &[&item(0x8020_0010)[..], &[0], &2u16.to_le_bytes(), &[3, 4]].concat()
    );
    // IOP RAM through the IOP view.
    system.bus.iop_ram.write(0x100, [0xab]);
    let iop =
        cmd(op::READ_MEM_BATCH, &[&[1], &1u16.to_le_bytes(), &1u16.to_le_bytes(), &item(0x100)]);
    assert_eq!(ok(&mut system, &mut debugger, &[&iop]).last(), Some(&0xab));
}

#[test]
fn pads_follow_pcsx2_inputs() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    system.bus.sio2.connect_pad(0);
    // PAD_CROSS (6) fully pressed, left stick full right (PAD_L_RIGHT, 19).
    let cross = cmd(op::PAD_SET_BUTTON, &[&[0, 6], &1.0f32.to_le_bytes()]);
    let right = cmd(op::PAD_SET_BUTTON, &[&[0, 19], &1.0f32.to_le_bytes()]);
    let state = ok(&mut system, &mut debugger, &[&cross, &right, &[op::PAD_GET_STATE, 0]]);
    let buttons = u32::from_le_bytes(state[..4].try_into().unwrap());
    assert_eq!(buttons & (1 << Button::Cross as u32), 0, "active low");
    assert_eq!(buttons | (1 << Button::Cross as u32), u32::MAX);
    assert_eq!(&state[4..8], &[0xff, STICK_CENTER, STICK_CENTER, STICK_CENTER]);
    assert_eq!(state[8 + 6], 0xff, "cross pressure in PCSX2 order");
    // Releasing through PINE releases, whatever the host holds.
    let release = cmd(op::PAD_SET_BUTTON, &[&[0, 6], &0.0f32.to_le_bytes()]);
    let state = ok(&mut system, &mut debugger, &[&release, &[op::PAD_GET_STATE, 0]]);
    assert_eq!(
        u32::from_le_bytes(state[..4].try_into().unwrap()) & (1 << Button::Cross as u32),
        1 << 6
    );
    assert_eq!(
        ok(&mut system, &mut debugger, &[&[op::PAD_GET_TYPE, 0], &[op::PAD_GET_TYPE, 1]]),
        [1, 0]
    );
}

#[test]
fn disassembly_and_frame_advance() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let lines = ok(
        &mut system,
        &mut debugger,
        &[&cmd(op::DISASSEMBLE, &[&[0], &0x8000_1000u32.to_le_bytes(), &2u16.to_le_bytes()])],
    );
    assert_eq!(&lines[..2], &2u16.to_le_bytes());
    assert_eq!(&lines[2..6], &0x8000_1000u32.to_le_bytes());
    let text = &lines[7..7 + usize::from(lines[6])];
    assert!(std::str::from_utf8(text).unwrap().starts_with('b'), "{text:?}");
    ok(&mut system, &mut debugger, &[&[op::PAUSE], &[op::FRAME_ADVANCE, 2]]);
    assert!(!debugger.paused());
    debugger.field_done();
    debugger.field_done();
    assert!(debugger.paused());
}

#[test]
fn gs_stream_messages_report_the_server() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let inactive =
        ok(&mut system, &mut debugger, &[&[op::GS_STREAM_GET_PORT], &[op::GS_STREAM_GET_STATUS]]);
    assert_eq!(inactive, [0; 2 + 15]);
    debugger.gs_stream = Some(GsStream::start(0).unwrap());
    let port = debugger.gs_stream.as_ref().unwrap().port();
    let active = ok(
        &mut system,
        &mut debugger,
        &[&[op::GS_STREAM_GET_PORT], &[op::GS_STREAM_GET_STATUS], &[op::GS_STREAM_PING]],
    );
    assert_eq!(&active[..2], &port.to_le_bytes());
    assert_eq!(active[2], 1, "active");
    assert_eq!(&active[3..5], &port.to_le_bytes());
    assert_eq!(&active[5..], &[0; 12], "no subscribers or frames yet");
}

/// A network backend that keeps what the PS2 sends.
#[derive(Clone, Default)]
struct Wire(std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

impl ps2_dev9::NetBackend for Wire {
    fn send(&mut self, frame: &[u8]) {
        self.0.lock().unwrap().push(frame.to_vec());
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        None
    }

    fn api(&self) -> u8 {
        4
    }
}

/// An Ethernet frame carrying UDP from 10.0.0.2:1234 to 8.8.8.8:53.
fn dns_frame() -> Vec<u8> {
    let mut frame = [[0xff; 6], ps2_dev9::DEFAULT_MAC].concat();
    frame.extend_from_slice(&[0x08, 0x00]);
    frame.extend_from_slice(&[0x45, 0, 0, 28, 0, 0, 0, 0, 64, 17, 0, 0, 10, 0, 0, 2, 8, 8, 8, 8]);
    frame.extend_from_slice(&[0x04, 0xd2, 0, 53, 0, 8, 0, 0]);
    frame
}

fn framed(frame: &[u8]) -> Vec<u8> {
    [&(frame.len() as u16).to_le_bytes()[..], frame].concat()
}

#[test]
fn network_status_and_injection() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let absent = ok(&mut system, &mut debugger, &[&[op::NET_GET_STATUS]]);
    assert_eq!(absent, [&[0, 0][..], &ps2_dev9::DEFAULT_MAC, &[0; 4]].concat());
    let frame = dns_frame();
    let refused = ok(&mut system, &mut debugger, &[&cmd(op::NET_INJECT_TX, &[&framed(&frame)])]);
    assert_eq!(refused, [0], "no adapter");

    let wire = Wire::default();
    system.bus.dev9.attach(Box::new(wire.clone()));
    let results = ok(
        &mut system,
        &mut debugger,
        &[
            &cmd(op::NET_INJECT_TX, &[&framed(&frame)]),
            &cmd(op::NET_INJECT, &[&framed(&frame)]),
            &[op::NET_GET_STATUS],
        ],
    );
    assert_eq!(&results[..2], &[1, 1]);
    assert_eq!(results[2..], [&[1, 4][..], &ps2_dev9::DEFAULT_MAC, &[10, 0, 0, 2]].concat());
    assert_eq!(*wire.0.lock().unwrap(), [frame]);
    assert!(matches!(
        fails(&mut system, &mut debugger, &[&cmd(op::NET_INJECT, &[&[10, 0], &[0; 4]])]),
        Failure::Truncated
    ));
}

#[test]
fn network_capture_filters_queues_and_counts() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    system.bus.dev9.attach(Box::new(Wire::default()));
    let frame = dns_frame();
    let arp = [[0xff; 6], [2; 6]]
        .concat()
        .into_iter()
        .chain([0x08, 0x06])
        .chain([0; 28])
        .collect::<Vec<u8>>();
    let both = [0u8, 0, 0];
    ok(
        &mut system,
        &mut debugger,
        &[
            &cmd(op::NET_CAPTURE, &[&[1], &both[..1], &3u16.to_le_bytes()]),
            &cmd(op::NET_SET_FILTER, &[&[1, 5]]), // DNS only
            &cmd(op::NET_INJECT_TX, &[&framed(&frame)]),
            &cmd(op::NET_INJECT, &[&framed(&arp)]),
        ],
    );
    let drained =
        ok(&mut system, &mut debugger, &[&cmd(op::NET_RECV_CAPTURE, &[&10u16.to_le_bytes()])]);
    assert_eq!(&drained[..2], &1u16.to_le_bytes(), "the ARP frame is filtered out");
    assert_eq!(drained[2], 0, "TX");
    assert_eq!(&drained[11..13], &(frame.len() as u16).to_le_bytes());
    assert_eq!(&drained[13..], &frame[..]);

    let stats = ok(&mut system, &mut debugger, &[&[op::NET_GET_STATS]]);
    assert_eq!(stats.len(), 30);
    assert_eq!(&stats[..8], &[1, 0, 0, 0, 1, 0, 0, 0], "one each way");
    assert_eq!(&stats[8..16], &(frame.len() as u64).to_le_bytes());
    assert_eq!(&stats[16..24], &(arp.len() as u64).to_le_bytes());
    assert_eq!(&stats[24..30], &[0, 0, 0, 0, 0, 0], "queue empty, none dropped");

    // Filters by port and address, and clearing.
    for filter in [&[2u8, 53, 0][..], &[3, 8, 8, 8, 8], &[0]] {
        ok(&mut system, &mut debugger, &[&cmd(op::NET_SET_FILTER, &[filter])]);
        ok(&mut system, &mut debugger, &[&cmd(op::NET_INJECT_TX, &[&framed(&frame)])]);
    }
    let drained =
        ok(&mut system, &mut debugger, &[&cmd(op::NET_RECV_CAPTURE, &[&2u16.to_le_bytes()])]);
    assert_eq!(&drained[..2], &2u16.to_le_bytes(), "at most max");
    ok(&mut system, &mut debugger, &[&cmd(op::NET_CAPTURE, &[&[0, 0], &0u16.to_le_bytes()])]);
    let stats = ok(&mut system, &mut debugger, &[&[op::NET_GET_STATS]]);
    assert_eq!(&stats[24..26], &[0, 0], "disabling empties the queue");
}

#[test]
fn network_disassembly() {
    let (mut system, mut debugger) = (system(), Debugger::default());
    let text =
        ok(&mut system, &mut debugger, &[&cmd(op::NET_DISASSEMBLE, &[&framed(&dns_frame())])]);
    let length = usize::from(u16::from_le_bytes([text[0], text[1]]));
    let text = std::str::from_utf8(&text[2..]).unwrap();
    assert_eq!(text.len(), length);
    assert!(
        text.starts_with("[Ethernet] dst=FF:FF:FF:FF:FF:FF src=00:04:1F:82:30:31 type=0x0800\n")
    );
    assert!(text.ends_with("[UDP] src=1234 dst=53 payload=0B\n"), "{text}");
}
