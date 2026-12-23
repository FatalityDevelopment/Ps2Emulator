//! The debugger engine driving a small program in main RAM.

use ps2_debug::{
    AccessKind, AccessRange, Action, AddressSpace, BreakpointSpec, ClientId, Compare, Condition,
    Debugger, EeRegisters, Event, MemoryError, Operand, Record, Register, StopReason, TraceSpec,
    WatchSpec, registers, space,
};
use ps2_system::{BIOS_SIZE, Bios, System};

const T0: u32 = 8;
const T1: u32 = 9;
const A0: u32 = 4;
const V0: u32 = 2;
const RA: u32 = 31;

const fn addiu(rt: u32, rs: u32, imm: u16) -> u32 {
    (0x09 << 26) | (rs << 21) | (rt << 16) | imm as u32
}
const fn sw(rt: u32, base: u32) -> u32 {
    (0x2b << 26) | (base << 21) | (rt << 16)
}
const fn lw(rt: u32, base: u32) -> u32 {
    (0x23 << 26) | (base << 21) | (rt << 16)
}
const fn jal(target: u32) -> u32 {
    (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
}
const JR_RA: u32 = (RA << 21) | 0x08;
const NOP: u32 = 0;
/// `B .` (a branch to itself).
const SPIN: u32 = 0x1000_ffff;

const MAIN: u32 = 0x8001_0000;
const FUNC: u32 = 0x8001_0100;
const DATA: u32 = 0x8002_0000;
const CLIENT: ClientId = ClientId(1);

/// Main program: counts `t0` to 2 around a call, stores and reloads it,
/// then spins.
const PROGRAM: [u32; 8] = [
    addiu(T0, 0, 1),  // 0x00
    jal(FUNC),        // 0x04
    NOP,              // 0x08
    addiu(T0, T0, 1), // 0x0c
    sw(T0, A0),       // 0x10
    lw(T1, A0),       // 0x14
    SPIN,             // 0x18
    NOP,              // 0x1c
];
/// Called function: `v0 = 7`.
const FUNCTION: [u32; 3] = [addiu(V0, 0, 7), JR_RA, NOP];

fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).expect("blank BIOS"));
    for (base, words) in [(MAIN, &PROGRAM[..]), (FUNC, &FUNCTION[..])] {
        for (k, word) in words.iter().enumerate() {
            let at = (base & 0x1fff_ffff) as usize + 4 * k;
            system.bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    system.ee.cop0_mut().write(12, 0x7000_0000);
    system.ee.set_gpr(A0 as usize, u128::from(DATA));
    system.ee.set_pc(MAIN);
    system
}

fn paused_reason(debugger: &mut Debugger) -> Option<StopReason> {
    debugger
        .events()
        .drain()
        .filter_map(|e| match e.event {
            Event::Paused { reason, .. } => Some(reason),
            _ => None,
        })
        .last()
}

#[test]
fn nothing_armed_runs_freely() {
    let mut system = system();
    let mut debugger = Debugger::new();
    assert!(!debugger.armed());
    debugger.run(&mut system, 1000).unwrap();
    assert!(!debugger.paused());
    assert_eq!(system.ee.gpr(T1 as usize), 2, "the program ran to its spin");
}

#[test]
fn breakpoints_stop_before_their_instruction_through_any_alias() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let id = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::at(0xa001_0010));
    debugger.run(&mut system, 1000).unwrap();
    assert!(debugger.paused());
    assert_eq!(system.ee.pc(), MAIN + 0x10, "KSEG1 breakpoint hit at the KSEG0 PC");
    assert_eq!(paused_reason(&mut debugger), Some(StopReason::Breakpoint(id)));
    assert_eq!(system.bus.ram.as_slice()[0x2_0000], 0, "the store has not run");

    debugger.resume(&system);
    debugger.run(&mut system, 1000).unwrap();
    assert!(!debugger.paused(), "resuming does not hit the same breakpoint again");
    assert_eq!(system.ee.gpr(T1 as usize), 2);
}

#[test]
fn conditions_and_hit_counts_filter_hits() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let never = Condition {
        left: Operand::Gpr(T0 as u8),
        compare: Compare::Equal,
        right: Operand::Const(5),
    };
    debugger.set_breakpoint(
        &system,
        CLIENT,
        BreakpointSpec { condition: Some(never), ..BreakpointSpec::at(MAIN + 0x10) },
    );
    let spin = BreakpointSpec { hit_count: 3, ..BreakpointSpec::at(MAIN + 0x18) };
    let id = debugger.set_breakpoint(&system, CLIENT, spin);
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(paused_reason(&mut debugger), Some(StopReason::Breakpoint(id)));
    assert_eq!(
        debugger.breakpoints().find(|b| b.id == id).unwrap().hits,
        3,
        "third visit of the spin"
    );
}

/// The messages of what was logged, with what paused last, if anything.
fn messages(debugger: &mut Debugger) -> (Vec<String>, Option<String>) {
    let (mut said, mut paused) = (Vec::new(), None);
    for event in debugger.events().drain() {
        match event.event {
            Event::BreakpointLogged { message, .. } | Event::WatchLogged { message, .. } => {
                said.push(message);
            }
            Event::Paused { message, .. } => paused = Some(message),
            Event::Resumed => {}
        }
    }
    (said, paused)
}

#[test]
fn rules_filter_breakpoints_and_write_their_messages() {
    use ps2_debug::{Processor, Rule};
    let mut system = system();
    let mut debugger = Debugger::new();
    let mut at = |address, action, condition: &str, message: &str| {
        let spec = BreakpointSpec { action, ..BreakpointSpec::at(address) };
        let id = debugger.set_breakpoint(&system, CLIENT, spec);
        debugger
            .set_rule(id, Rule::new(Processor::Ee, false, condition, message).unwrap())
            .unwrap();
        id
    };
    let never = at(MAIN + 0x10, Action::Break, "t0 == 5", "");
    at(FUNC, Action::Log, "ra == 0x8001000c", "t0 is {t0} from {ra}");
    // Reads the word the store before it wrote.
    let once = at(MAIN + 0x14, Action::Break, "u32[a0] == 2 && t0 == 2", "");
    debugger.run(&mut system, 1000).unwrap();
    assert!(debugger.paused());
    assert_eq!(system.ee.pc(), MAIN + 0x14);
    let hits = |d: &Debugger, id| d.breakpoints().find(|b| b.id == id).unwrap().hits;
    assert_eq!((hits(&debugger, never), hits(&debugger, once)), (0, 1));
    assert_eq!(
        messages(&mut debugger),
        (vec!["t0 is 00000001 from 8001000C".into()], Some(String::new()))
    );

    // Without its rule it hits always; a condition that cannot be evaluated
    // stops, and says why.
    debugger.set_rule(once, Rule::default()).unwrap();
    assert!(debugger.rule(once).is_none());
    debugger.remove(&system, never).unwrap();
    assert!(debugger.rule(never).is_none(), "a removed point's rule goes");
    assert!(debugger.set_rule(never, Rule::default()).is_err());
    let failing = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::at(MAIN + 0x18));
    let rule = Rule::new(Processor::Ee, false, "1 / (t0 - 2)", "").unwrap();
    debugger.set_rule(failing, rule).unwrap();
    debugger.resume(&system);
    debugger.run(&mut system, 1000).unwrap();
    let (_, note) = messages(&mut debugger);
    assert_eq!(note.as_deref(), Some("its condition failed: division by zero"));
}

#[test]
fn watch_rules_see_the_access_and_count_only_what_holds() {
    use ps2_debug::{Processor, Rule};
    let mut system = system();
    let mut debugger = Debugger::new();
    let spec = WatchSpec {
        space: AddressSpace::EeVirtual,
        offset: DATA.into(),
        len: 4,
        kind: AccessKind::ReadWrite,
        value: None,
        action: Action::Log,
    };
    let mut watch = |condition: &str, hit_count| {
        let id = debugger.set_watchpoint(&system, CLIENT, spec).unwrap();
        let mut rule =
            Rule::new(Processor::Ee, true, condition, "{address}={value} by {pc}").unwrap();
        rule.hit_count = hit_count;
        debugger.set_rule(id, rule).unwrap();
        id
    };
    // The store and the load of the program both move 2.
    let both = watch("value == 2", 2);
    let other = watch("value == 3 || size != 4", 0);
    debugger.run(&mut system, 1000).unwrap();
    let hits = |id| debugger.watchpoints().find(|w| w.id == id).unwrap().hits;
    assert_eq!((hits(both), hits(other)), (2, 0));
    let (said, _) = messages(&mut debugger);
    assert_eq!(said, ["00020000=00000002 by 80010014"], "from the second hit on");
}

#[test]
fn iop_rules_read_the_iop() {
    use ps2_debug::{Processor, Rule};
    let mut system = iop_system();
    let mut debugger = Debugger::new();
    let id = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::iop_at(0x8000_1008));
    let rule = |text| Rule::new(Processor::Iop, false, text, "").unwrap();
    debugger.set_rule(id, rule("u32[0x1000] == 0")).unwrap();
    debugger.run(&mut system, 100_000).unwrap();
    assert!(!debugger.paused(), "the program is not zeros");

    let mut system = iop_system();
    let mut debugger = Debugger::new();
    let id = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::iop_at(0x8000_1008));
    debugger.set_rule(id, rule("u32[0x1000] == u32[iop-ram:0x1000] && pc != 0")).unwrap();
    debugger.run(&mut system, 100_000).unwrap();
    assert!(debugger.paused());
}

#[test]
fn log_breakpoints_record_and_continue() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let id = debugger.set_breakpoint(
        &system,
        CLIENT,
        BreakpointSpec { action: Action::Log, ..BreakpointSpec::at(FUNC) },
    );
    debugger.run(&mut system, 1000).unwrap();
    assert!(!debugger.paused());
    let logged: Vec<_> = debugger.events().drain().map(|e| e.event).collect();
    assert_eq!(
        logged,
        [Event::BreakpointLogged {
            id,
            pc: FUNC,
            cpu: ps2_debug::Processor::Ee,
            message: String::new()
        }]
    );
}

#[test]
fn write_watchpoints_stop_after_the_store() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let spec = WatchSpec {
        space: AddressSpace::EeRam,
        offset: 0x2_0000,
        len: 4,
        kind: AccessKind::Write,
        value: None,
        action: Action::Break,
    };
    let id = debugger.set_watchpoint(&system, CLIENT, spec).unwrap();
    debugger.run(&mut system, 1000).unwrap();
    let Some(StopReason::Watchpoint(hit)) = paused_reason(&mut debugger) else {
        panic!("expected a watchpoint stop");
    };
    assert_eq!(
        (hit.id, hit.pc, hit.address, hit.size, hit.write, hit.value),
        (id, MAIN + 0x10, 0x2_0000, 4, true, 2)
    );
    assert_eq!(system.ee.pc(), MAIN + 0x14, "stopped after the store");
}

#[test]
fn read_watchpoints_can_log_with_a_value_filter() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let spec = WatchSpec {
        space: AddressSpace::EeVirtual,
        offset: u64::from(DATA | 0x2000_0000),
        len: 4,
        kind: AccessKind::Read,
        value: Some(2),
        action: Action::Log,
    };
    let id = debugger.set_watchpoint(&system, CLIENT, spec).unwrap();
    debugger.run(&mut system, 1000).unwrap();
    assert!(!debugger.paused());
    let hits: Vec<_> = debugger
        .events()
        .drain()
        .filter_map(|e| if let Event::WatchLogged { hit, .. } = e.event { Some(hit) } else { None })
        .collect();
    assert_eq!(hits.len(), 1, "one load of the value, via an uncached alias of the range");
    assert_eq!((hits[0].id, hits[0].pc, hits[0].write), (id, MAIN + 0x14, false));

    let mut debugger = Debugger::new();
    let other = WatchSpec { value: Some(3), ..spec };
    debugger.set_watchpoint(&system, CLIENT, other).unwrap();
    let mut system = self::system();
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(debugger.events().drain().count(), 0, "the filter rejects other values");
}

#[test]
fn unwatchable_ranges_are_refused() {
    let system = system();
    let mut debugger = Debugger::new();
    let spec = WatchSpec {
        space: AddressSpace::Scratchpad,
        offset: 0,
        len: 4,
        kind: AccessKind::Write,
        value: None,
        action: Action::Break,
    };
    assert!(debugger.set_watchpoint(&system, CLIENT, spec).is_err());
    let empty = WatchSpec { space: AddressSpace::EeRam, len: 0, ..spec };
    assert!(debugger.set_watchpoint(&system, CLIENT, empty).is_err());
}

#[test]
fn stepping_into_over_and_out() {
    let mut system = system();
    let mut debugger = Debugger::new();
    debugger.pause(&system, CLIENT);
    assert!(debugger.step_into(&mut system).is_ok());
    assert_eq!(system.ee.pc(), MAIN + 4);

    debugger.step_into(&mut system).unwrap();
    assert_eq!(system.ee.pc(), FUNC, "into the call, its delay slot included");
    debugger.step_out(&mut system).unwrap();
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(paused_reason(&mut debugger), Some(StopReason::RunTo));
    assert_eq!(system.ee.pc(), MAIN + 0xc, "back at the return address, after the delay slot");

    let mut system = self::system();
    let mut debugger = Debugger::new();
    debugger.pause(&system, CLIENT);
    debugger.step_into(&mut system).unwrap();
    debugger.step_over(&mut system).unwrap();
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(system.ee.pc(), MAIN + 0xc, "over the call and its delay slot");
    assert_eq!(system.ee.gpr(V0 as usize), 7, "the call ran");
    assert!(!debugger.armed(), "the run-to address is gone");
}

#[test]
fn stepping_needs_a_pause() {
    let mut system = system();
    let mut debugger = Debugger::new();
    assert!(debugger.step_into(&mut system).is_err());
}

#[test]
fn frame_advance_pauses_after_its_fields() {
    let system = system();
    let mut debugger = Debugger::new();
    debugger.pause(&system, CLIENT);
    debugger.frame_advance(&system, 2);
    debugger.field_done(&system);
    assert!(!debugger.paused());
    debugger.field_done(&system);
    assert_eq!(paused_reason(&mut debugger), Some(StopReason::FrameAdvance));
}

#[test]
fn removing_points_returns_to_full_speed() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let other = ClientId(2);
    let breakpoint = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::at(MAIN));
    let spec = WatchSpec {
        space: AddressSpace::EeRam,
        offset: 0,
        len: 4,
        kind: AccessKind::ReadWrite,
        value: None,
        action: Action::Log,
    };
    debugger.set_watchpoint(&system, other, spec).unwrap();
    debugger.remove_owned(&system, other);
    assert!(debugger.armed());
    debugger.remove(&system, breakpoint).unwrap();
    assert!(!debugger.armed());
    assert!(debugger.remove(&system, breakpoint).is_err());
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(system.ee.gpr(T1 as usize), 2);
}

#[test]
fn memory_is_reached_by_address_space() {
    let mut system = system();
    space::write(&mut system, AddressSpace::EeVirtual, 0xa003_0000, &[1, 2, 3, 4]).unwrap();
    let mut ram = [0; 4];
    space::read(&mut system, AddressSpace::EeRam, 0x3_0000, &mut ram).unwrap();
    assert_eq!(ram, [1, 2, 3, 4], "KSEG1 write, physical read");

    space::write(&mut system, AddressSpace::EeVirtual, 0x7000_0010, &[9]).unwrap();
    assert_eq!(system.ee.scratchpad()[0x10], 9);

    let mut bytes = [0; 8];
    let err = space::read(&mut system, AddressSpace::EeRam, 0x1ff_fffc, &mut bytes).unwrap_err();
    assert_eq!(err, MemoryError::Unmapped { offset: 0x200_0000 });
    let device = space::read(&mut system, AddressSpace::EeVirtual, 0xb000_0000, &mut bytes);
    assert_eq!(
        device,
        Err(MemoryError::Unmapped { offset: 0xb000_0000 }),
        "device registers are not memory"
    );
    assert_eq!(space::write(&mut system, AddressSpace::Bios, 0, &[0]), Err(MemoryError::ReadOnly));

    space::write(&mut system, AddressSpace::IopRam, 0x100, &[0xaa]).unwrap();
    let mut iop = [0; 1];
    space::read(&mut system, AddressSpace::EeVirtual, 0xbc00_0100, &mut iop).unwrap();
    assert_eq!(iop, [0xaa], "IOP RAM through the EE's window");
    for space in AddressSpace::ALL {
        assert!(space.size(&system) > 0);
    }
}

#[test]
fn patched_code_runs_patched() {
    let mut system = system();
    let mut debugger = Debugger::new();
    debugger.run(&mut system, 1000).unwrap();
    // Recompiled by now; patch `v0 = 7` to `v0 = 9` and call again.
    space::write(
        &mut system,
        AddressSpace::EeVirtual,
        u64::from(FUNC),
        &addiu(V0, 0, 9).to_le_bytes(),
    )
    .unwrap();
    system.ee.set_pc(MAIN + 4);
    debugger.run(&mut system, 1000).unwrap();
    assert_eq!(system.ee.gpr(V0 as usize), 9);
}

#[test]
fn registers_are_captured_and_edited() {
    let mut system = system();
    registers::set_register(&mut system, Register::EeGpr(T0 as u8), 0x1234).unwrap();
    registers::set_register(&mut system, Register::Vu0Vf(3), 0x4_0000_0003_0000_0002_0000_0001)
        .unwrap();
    registers::set_register(&mut system, Register::IopGpr(4), 0x55).unwrap();
    assert!(registers::set_register(&mut system, Register::EeGpr(32), 0).is_err());
    let ee = EeRegisters::capture(&system);
    assert_eq!(ee.gpr[T0 as usize], 0x1234);
    assert_eq!(ee.pc, MAIN);
    assert_eq!(ee.vu0_vf[3], [1, 2, 3, 4]);
    assert_eq!(ps2_debug::IopRegisters::capture(&system).gpr[4], 0x55);
}

#[test]
fn traces_record_calls_returns_accesses_and_coverage() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let spec = TraceSpec {
        coverage: true,
        calls: true,
        accesses: vec![AccessRange { range: 0x2_0000..0x2_0004, reads: true, writes: true }],
        ..TraceSpec::default()
    };
    let id = debugger.start_trace(spec, CLIENT);
    assert!(debugger.armed());
    debugger.run(&mut system, 40).unwrap();
    let trace = debugger.stop_trace(&mut system, id).unwrap();
    assert!(!debugger.armed(), "back to full speed");
    let sp = system.ee.gpr(29) as u32;
    assert_eq!(
        trace.records(),
        [
            Record::Call { from: MAIN + 4, to: FUNC, sp, args: [DATA, 0, 0, 0], indirect: false },
            Record::Return { from: FUNC + 4, to: MAIN + 0xc },
            Record::Access { pc: MAIN + 0x10, address: 0x2_0000, size: 4, write: true, value: 2 },
            Record::Access { pc: MAIN + 0x14, address: 0x2_0000, size: 4, write: false, value: 2 },
        ],
        "no fetches, no branches (not asked for)"
    );
    let coverage = trace.coverage();
    assert_eq!(
        coverage.ranges(None),
        [(0x1_0000, 0x20), (0x1_0100, 0xc)],
        "the spin's delay slot too"
    );
    assert!(trace.instructions() >= 40);
}

#[test]
fn traces_follow_branches_and_stop_with_their_client() {
    let mut system = system();
    let mut debugger = Debugger::new();
    let spec = TraceSpec { branches: true, limit: 3, ..TraceSpec::default() };
    let id = debugger.start_trace(spec, CLIENT);
    debugger.run(&mut system, 100).unwrap();
    let spin = Record::Branch { from: MAIN + 0x18, to: MAIN + 0x18, indirect: false };
    let trace = debugger.trace(id).unwrap();
    assert_eq!(trace.records(), [spin; 3], "the jal and jr are calls, not branches");
    assert!(trace.dropped() > 0);
    debugger.remove_owned(&system, CLIENT);
    assert!(debugger.trace(id).is_none() && !debugger.armed());
}

#[test]
fn traces_record_iop_device_accesses_at_full_speed() {
    const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | imm as u32
    }
    // t0 = 0xbf402016 (CDVD S-command, through KSEG1); store 3 there, then spin.
    const IOP_PROGRAM: [u32; 6] = [
        i(0x0f, 0, T0, 0xbf40),  // lui t0, 0xbf40
        i(0x0d, T0, T0, 0x2016), // ori t0, t0, 0x2016
        i(0x09, 0, T1, 3),       // addiu t1, zero, 3
        i(0x28, T0, T1, 0),      // sb t1, 0(t0)
        SPIN,
        NOP,
    ];
    let mut system = system();
    for (k, word) in IOP_PROGRAM.iter().enumerate() {
        let at = 0x1000 + 4 * k;
        system.bus.iop_ram.as_mut_slice()[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    system.iop.set_pc(0x1000);
    let mut debugger = Debugger::new();
    let spec = TraceSpec {
        iop_accesses: vec![AccessRange {
            range: 0x1f40_2016..0x1f40_2019,
            reads: true,
            writes: true,
        }],
        ..TraceSpec::default()
    };
    let id = debugger.start_trace(spec, CLIENT);
    assert!(!debugger.armed(), "an IOP access trace leaves the EE at full speed");
    debugger.run(&mut system, 20_000).unwrap();
    assert!(system.bus.iop_access_log.is_some(), "armed while the trace runs");
    let trace = debugger.stop_trace(&mut system, id).unwrap();
    assert_eq!(
        trace.records(),
        [Record::IopAccess {
            pc: 0x100c,
            address: 0x1f40_2016,
            size: 1,
            write: true,
            value: 3,
            code: IOP_PROGRAM[3],
            module: None
        }],
        "no kernel, so no module"
    );
    debugger.run(&mut system, 100).unwrap();
    assert!(system.bus.iop_access_log.is_none(), "disarmed with the last trace");
}

/// An IOP program at IOP 0x1000: stores `t0` (5) at 0x2000, then spins.
fn iop_system() -> System {
    let mut system = system();
    let iop_program = [addiu(T0, 0, 5), addiu(A0, 0, 0x2000), sw(T0, A0), SPIN, NOP];
    for (k, word) in iop_program.iter().enumerate() {
        system.bus.iop_ram.write(0x1000 + 4 * k as u32, word.to_le_bytes());
    }
    system.iop.set_pc(0x8000_1000);
    system
}

fn paused_cpu(debugger: &mut Debugger) -> Option<(StopReason, u32, ps2_debug::Processor)> {
    debugger
        .events()
        .drain()
        .filter_map(|e| match e.event {
            Event::Paused { reason, pc, cpu, .. } => Some((reason, pc, cpu)),
            _ => None,
        })
        .last()
}

#[test]
fn iop_breakpoints_stop_the_iop_before_its_instruction_and_pause() {
    let mut system = iop_system();
    let mut debugger = Debugger::new();
    // Through RAM's KSEG1 alias: the store's address.
    let id = debugger.set_breakpoint(&system, CLIENT, BreakpointSpec::iop_at(0xa000_1008));
    assert!(debugger.armed());
    debugger.run(&mut system, 100_000).unwrap();
    assert!(debugger.paused());
    let (reason, pc, cpu) = paused_cpu(&mut debugger).expect("paused");
    assert_eq!(
        (reason, pc, cpu),
        (StopReason::Breakpoint(id), 0x8000_1008, ps2_debug::Processor::Iop)
    );
    assert_eq!(system.iop.pc(), 0x8000_1008);
    assert_eq!(system.bus.iop_ram.read::<4>(0x2000), [0; 4], "the store has not run");

    debugger.remove(&system, id).unwrap();
    debugger.resume(&system);
    debugger.run(&mut system, 100_000).unwrap();
    assert!(!debugger.paused());
    assert_eq!(system.bus.iop_ram.read::<4>(0x2000), [5, 0, 0, 0], "the IOP went on");
}

#[test]
fn iop_ram_watches_stop_after_the_store_with_what_it_wrote() {
    let mut system = iop_system();
    let mut debugger = Debugger::new();
    let spec = WatchSpec {
        space: AddressSpace::IopRam,
        offset: 0x2000,
        len: 4,
        kind: AccessKind::Write,
        value: None,
        action: Action::Break,
    };
    let id = debugger.set_watchpoint(&system, CLIENT, spec).unwrap();
    debugger.run(&mut system, 100_000).unwrap();
    let (reason, pc, cpu) = paused_cpu(&mut debugger).expect("paused");
    assert_eq!((pc, cpu), (0x8000_1008, ps2_debug::Processor::Iop));
    let StopReason::Watchpoint(hit) = reason else { panic!("a watch stopped it: {reason:?}") };
    assert_eq!((hit.id, hit.address, hit.size, hit.write, hit.value), (id, 0x2000, 4, true, 5));
    assert_eq!(system.bus.iop_ram.read::<4>(0x2000), [5, 0, 0, 0], "the store ran");
    assert!(debugger.watchpoints().any(|w| w.id == id && w.hits == 1));
}
