//! Differential tests: compiled blocks must leave exactly the state the
//! interpreter does.

use ps2_vu::{Vu, VuMemory};

use super::*;
use crate::cop0::reg;

/// Main RAM of the test bus.
const RAM: usize = 1 << 20;
/// Where programs are loaded (KSEG0 address, physical `0x10000`).
const CODE: u32 = 0x8001_0000;
/// Data area base (KSEG0, physical `0x20000`).
const DATA: u32 = 0x8002_0000;
/// Kernel mode, COP0/1/2 usable, normal exception vectors.
const STATUS_KERNEL: u32 = 0x7000_0000;
/// `mfc0 zero, Status`, which ends a run of blocks.
const END_RUN: u32 = (0x10 << 26) | (12 << 11);

/// RAM reporting writes to code, and a VU0; everything above RAM reads as
/// zero.
#[derive(Clone)]
struct CountingBus {
    ram: Vec<u8>,
    watched: Vec<bool>,
    written: Vec<usize>,
    vu: Vu,
    vu_memory: VuMemory,
}

impl CountingBus {
    fn new() -> Self {
        Self {
            ram: vec![0; RAM],
            watched: vec![false; RAM / CODE_LINE_SIZE],
            written: Vec::new(),
            vu: Vu::default(),
            vu_memory: VuMemory::vu0(),
        }
    }

    fn put(&mut self, vaddr: u32, words: &[u32]) {
        for (n, &word) in words.iter().enumerate() {
            self.write32((vaddr & 0x1fff_ffff) + 4 * n as u32, word);
        }
    }
}

macro_rules! access {
    ($read:ident, $write:ident, $ty:ty) => {
        fn $read(&mut self, addr: u32) -> $ty {
            let at = addr as usize;
            self.ram
                .get(at..at + size_of::<$ty>())
                .map_or(0, |bytes| <$ty>::from_le_bytes(bytes.try_into().unwrap()))
        }

        fn $write(&mut self, addr: u32, value: $ty) {
            let at = addr as usize;
            if let Some(bytes) = self.ram.get_mut(at..at + size_of::<$ty>()) {
                bytes.copy_from_slice(&value.to_le_bytes());
                if std::mem::take(&mut self.watched[at / CODE_LINE_SIZE]) {
                    self.written.push(at / CODE_LINE_SIZE);
                }
            }
        }
    };
}

impl Bus for CountingBus {
    access!(read8, write8, u8);
    access!(read16, write16, u16);
    access!(read32, write32, u32);
    access!(read64, write64, u64);
    access!(read128, write128, u128);

    fn vu0(&mut self) -> Option<(&mut Vu, &mut VuMemory)> {
        Some((&mut self.vu, &mut self.vu_memory))
    }

    fn ram(&mut self) -> Option<&mut [u8]> {
        Some(&mut self.ram)
    }

    fn code_page(&self, addr: u32) -> Option<usize> {
        ((addr as usize) < RAM).then_some(addr as usize / CODE_PAGE_SIZE)
    }

    fn watch_code_line(&mut self, line: usize) {
        self.watched[line] = true;
    }

    fn take_written_code_line(&mut self) -> Option<usize> {
        self.written.pop()
    }
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

const fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
}

const fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff)
}

/// Base registers loads and stores address through: data, scratchpad and
/// the program itself (stores there modify code).
const BASES: [u32; 3] = [20, 21, 22];

/// A random MMI instruction, defined or not: `sa` picks the operation of
/// the four big groups, and is the count of the shifts.
fn random_mmi(rng: &mut Rng, rs: u32, rt: u32, rd: u32) -> u32 {
    let funct = rng.pick(&[
        0x08, 0x09, 0x28, 0x29, 0x08, 0x09, 0x28, 0x29, 0x04, 0x1a, 0x1b, 0x30, 0x34, 0x36, 0x37,
        0x3c, 0x3e, 0x3f,
    ]);
    // (0x05 of PMFHL and up are reserved.)
    let sa = if funct == 0x30 { rng.below(5) } else { rng.below(32) };
    (0x1c << 26) | r(rs, rt, rd, sa, funct)
}

/// A random COP2 instruction: transfers and macro operations.
fn random_cop2(rng: &mut Rng, rt: u32) -> u32 {
    let cop2 = 0x12 << 26;
    let fields = rng.below(1 << 25) & !0x3f;
    match rng.below(8) {
        // QMFC2, CFC2, QMTC2, CTC2
        0..=2 => cop2 | r(rng.pick(&[1, 2, 5, 6]), rt, rng.below(32), 0, 0),
        // Upper operations, and the lower ones on integers.
        3..=5 => cop2 | (1 << 25) | fields | rng.below(0x36),
        // Those with an extended code, but not the undefined ones.
        _ => {
            let index = rng.pick(&[0x10, 0x14, 0x15, 0x1d, 0x1f, 0x30, 0x31, 0x38, 0x39, 0x3a]);
            let index = if rng.below(2) == 0 { rng.below(0x30) } else { index };
            cop2 | (1 << 25) | (fields & !0x7ff) | ((index >> 2) << 6) | 0x3c | (index & 3)
        }
    }
}

/// A random instruction of a program of `len` words, at word `at`.
fn random_instruction(rng: &mut Rng, at: u32, len: u32) -> u32 {
    // Destinations avoid the base registers; sources may be anything.
    let dest = |rng: &mut Rng| rng.below(10);
    let src = |rng: &mut Rng| rng.pick(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 20, 31]);
    match rng.below(112) {
        // Register-register ALU and shifts.
        0..=34 => {
            let funct = rng.pick(&[
                0x00, 0x02, 0x03, 0x04, 0x06, 0x07, 0x0a, 0x0b, 0x0f, 0x14, 0x16, 0x17, 0x21, 0x23,
                0x20, 0x22, 0x24, 0x25, 0x26, 0x27, 0x2a, 0x2b, 0x2d, 0x2f, 0x38, 0x3a, 0x3b, 0x3c,
                0x3e, 0x3f,
            ]);
            r(src(rng), src(rng), dest(rng), rng.below(32), funct)
        }
        // Immediates.
        35..=54 => {
            let op = rng.pick(&[0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x19]);
            i(op, src(rng), dest(rng), rng.next() as u32)
        }
        // Loads and stores, mostly aligned.
        55..=79 => {
            let op = rng.pick(&[
                0x1e, 0x1f, 0x20, 0x21, 0x23, 0x24, 0x25, 0x27, 0x28, 0x29, 0x2b, 0x37, 0x3f, 0x1a,
                0x1b, 0x22, 0x26, 0x2a, 0x2c, 0x2d, 0x2e, 0x36, 0x3e,
            ]);
            let base = rng.pick(&BASES);
            let width = match op {
                0x20 | 0x24 | 0x28 | 0x1a | 0x1b | 0x22 | 0x26 | 0x2a | 0x2c..=0x2e => 1,
                0x21 | 0x25 | 0x29 => 2,
                0x23 | 0x27 | 0x2b => 4,
                _ => 8,
            };
            let mut offset = rng.below(64) * width;
            if rng.below(16) == 0 {
                offset += 1;
            }
            let rt = if op == 0x1f || (0x28..0x36).contains(&op) || op >= 0x3e {
                src(rng)
            } else {
                dest(rng)
            };
            i(op, base, rt, offset)
        }
        // Multiplies, HI/LO and the FPU's moves, loads, stores and compares.
        80..=87 => {
            let (fs, ft, fd) = (rng.below(32), rng.below(32), rng.below(32));
            let cop1 = |rs: u32, rt: u32, fs: u32, fd: u32, funct: u32| {
                (0x11 << 26) | r(rs, rt, fs, fd, funct)
            };
            match rng.below(4) {
                0 => {
                    let funct = rng.pick(&[0x10, 0x11, 0x12, 0x13, 0x18, 0x19]);
                    r(src(rng), src(rng), dest(rng), 0, funct)
                }
                1 => {
                    let funct =
                        rng.pick(&[0x00, 0x01, 0x10, 0x11, 0x12, 0x13, 0x18, 0x19, 0x20, 0x21]);
                    (0x1c << 26) | r(src(rng), src(rng), dest(rng), 0, funct)
                }
                2 => match rng.below(5) {
                    0 => cop1(0x00, dest(rng), fs, 0, 0),
                    1 => cop1(0x04, src(rng), fs, 0, 0),
                    2 => cop1(0x02, dest(rng), rng.pick(&[0, 31, 5]), 0, 0),
                    3 => cop1(0x06, src(rng), 31, 0, 0),
                    _ => {
                        let op = rng.pick(&[0x31, 0x39]);
                        let mut offset = rng.below(64) * 4;
                        if rng.below(16) == 0 {
                            offset += 2;
                        }
                        i(op, rng.pick(&BASES), ft, offset)
                    }
                },
                _ => {
                    let funct = rng.pick(&[
                        0x00, 0x01, 0x02, 0x05, 0x06, 0x07, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e,
                        0x1f, 0x24, 0x28, 0x29, 0x30, 0x32, 0x34, 0x36,
                    ]);
                    // Now and then CVT.S.W instead.
                    if rng.below(8) == 0 {
                        cop1(0x14, 0, fs, fd, 0x20)
                    } else {
                        cop1(0x10, ft, fs, fd, funct)
                    }
                }
            }
        }
        // Branches and jumps inside the program.
        88..=95 => {
            let target = rng.below(u64::from(len));
            let offset = target.wrapping_sub(at + 1);
            match rng.below(10) {
                9 => r(31, 0, dest(rng), 0, 0x09),
                8 => (0x11 << 26) | (0x08 << 21) | (rng.below(4) << 16) | (offset & 0xffff),
                0 => (0x02 << 26) | (((CODE & 0x0fff_ffff) >> 2) + target),
                1 => (0x03 << 26) | (((CODE & 0x0fff_ffff) >> 2) + target),
                2 => r(31, 0, 0, 0, 0x08),
                3 => {
                    let rt = rng.pick(&[0x00, 0x01, 0x02, 0x03, 0x10, 0x11, 0x12, 0x13]);
                    i(0x01, src(rng), rt, offset)
                }
                _ => {
                    let op = rng.pick(&[0x04, 0x05, 0x06, 0x07, 0x14, 0x15, 0x16, 0x17]);
                    i(op, src(rng), src(rng), offset)
                }
            }
        }
        // Packed arithmetic, divides, and instructions left to the
        // interpreter: COP2, RSQRT.S, MTSA, MFSA, MTSAH, MFC0.
        96..=103 => {
            let (rs, rt, rd) = (src(rng), src(rng), dest(rng));
            random_mmi(rng, rs, rt, rd)
        }
        104..=107 => {
            let rt = dest(rng);
            random_cop2(rng, rt)
        }
        _ => {
            let (fs, ft, fd) = (rng.below(32), rng.below(32), rng.below(32));
            let funct = rng.pick(&[0x03, 0x04, 0x16]);
            let (rs, rt, rd) = (src(rng), src(rng), dest(rng));
            let (divide, imm) = (rng.pick(&[0x1a, 0x1b]), rng.next() as u32);
            rng.pick(&[
                r(rs, rt, 0, 0, divide),
                (0x11 << 26) | r(0x10, ft, fs, fd, funct),
                (0x11 << 26) | r(0x10, ft, fs, fd, funct),
                r(rs, 0, 0, 0, 0x29),
                r(0, 0, rd, 0, 0x28),
                i(0x01, rs, 0x19, imm),
                END_RUN,
            ])
        }
    }
}

/// A core and bus with `program` loaded at [`CODE`] and registers seeded.
fn machine(program: &[u32], rng: &mut Rng) -> (Ee, CountingBus) {
    let mut bus = CountingBus::new();
    bus.put(CODE, program);
    let mut ee = Ee::new();
    ee.cop0.write(reg::STATUS, STATUS_KERNEL);
    ee.set_pc(CODE);
    for n in 1..32 {
        ee.set_gpr(n, u128::from(rng.next()) | (u128::from(rng.next()) << 64));
    }
    ee.set_gpr(20, u128::from(DATA));
    ee.set_gpr(21, 0x7000_0000);
    ee.set_gpr(22, u128::from(CODE));
    ee.set_gpr(31, u128::from(CODE));
    // FPRs with the values PS2 floats treat specially; now and then COP1
    // unusable.
    let specials =
        [0, 0x8000_0000, 1, 0x8000_0001, 0x7f80_0000, 0xff80_0001, 0x3f80_0000, 0xbf80_0000];
    for n in 0..32 {
        let value = if rng.below(2) == 0 { rng.pick(&specials) } else { rng.next() as u32 };
        ee.fpu_mut().set_reg(n, value);
    }
    ee.fpu_mut().set_acc(rng.next() as u32);
    ee.fpu_mut().set_control(31, rng.next() as u32);
    for register in &mut bus.vu.vf[1..] {
        *register = std::array::from_fn(|_| rng.next() as u32);
    }
    if rng.below(8) == 0 {
        // (COP1 or COP2 unusable.)
        ee.cop0.write(reg::STATUS, STATUS_KERNEL & !(1 << (29 + rng.below(2))));
    }
    // Settle COP0's event time, which starts out due.
    ee.cop0.service();
    (ee, bus)
}

/// Asserts that the two machines are in the same state.
fn assert_same(interpreted: &(Ee, CountingBus), compiled: &(Ee, CountingBus), what: &str) {
    assert_eq!(format!("{:?}", interpreted.0), format!("{:?}", compiled.0), "{what}: CPU state");
    assert_eq!(interpreted.0.scratchpad, compiled.0.scratchpad, "{what}: scratchpad");
    assert!(interpreted.1.ram == compiled.1.ram, "{what}: RAM differs");
    let vu = |machine: &(Ee, CountingBus)| format!("{:?}", machine.1.vu);
    assert_eq!(vu(interpreted), vu(compiled), "{what}: VU0");
    assert_eq!(interpreted.1.vu_memory.data, compiled.1.vu_memory.data, "{what}: VU0 memory");
}

/// Runs `cycles` cycles with the interpreter on one copy and with blocks
/// on the other, deadlines falling every few cycles (from `rng`).
/// Returns both machines and the instructions blocks executed.
fn run_both(
    machine: (Ee, CountingBus),
    cycles: u64,
    rng: &mut Rng,
) -> ([(Ee, CountingBus); 2], u64) {
    let (mut ee, mut bus) = machine.clone();
    ee.run(&mut bus, cycles).unwrap();
    let interpreted = (ee, bus);

    let (mut ee, mut bus) = machine;
    // Small enough to fill up now and then.
    let mut recompiler = Recompiler::with_capacity(16 << 10);
    let end = ee.cycles() + cycles;
    while ee.cycles() < end {
        let stop = end.min(ee.cycles() + 1 + u64::from(rng.below(80)));
        while ee.cycles() < stop {
            ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
        }
    }
    ([interpreted, (ee, bus)], recompiler.executed())
}

#[test]
fn float_arithmetic_matches_the_interpreter_on_edge_values() {
    if !Recompiler::new().is_enabled() {
        return;
    }
    // Zeros, denormals, all-ones exponents (read as ±max), values whose
    // sums and products overflow or underflow, ones a sum rounds, and,
    // for the conversions, floats around ±2^31 and 2^23 and integers that
    // round or have the largest magnitudes.
    let values: [u32; 24] = [
        0,
        0x8000_0000,
        1,
        0x8000_0001,
        0x7f80_0000,
        0xff80_0001,
        0x7f7f_ffff,
        0x0080_0000,
        0x8080_0001,
        0x3f80_0000,
        0xbf80_0001,
        0x4b00_0001,
        0x3380_0000,
        0x1f00_0000,
        0x4f00_0000,
        0xcf00_0000,
        0x4eff_ffff,
        0xceff_ffff,
        0x4b7f_ffff,
        0xbf00_0000,
        0x7fff_ffff,
        0x0100_0001,
        0xffff_ffff,
        0xfeff_ffff,
    ];
    let mut rng = Rng(11);
    for funct in [0x00, 0x01, 0x02, 0x18, 0x19, 0x1a, 0x1c, 0x1d, 0x1e, 0x1f, 0x24, 0x120] {
        for (n, &s) in values.iter().enumerate() {
            for &t in &values {
                // The instruction, then ones that leave its result alone.
                // 0x120: CVT.S.W (format W, function 0x20).
                let format = if funct == 0x120 { 0x14 } else { 0x10 };
                let program = [
                    (0x11 << 26) | r(format, 2, 1, 3, funct & 0x3f),
                    i(0x09, 0, 9, 1),
                    i(0x09, 0, 9, 2),
                ];
                let (mut ee, bus) = machine(&program, &mut rng);
                // COP1 usable, and the event time that write makes due settled.
                ee.cop0.write(reg::STATUS, STATUS_KERNEL);
                ee.cop0.service();
                ee.fpu_mut().set_reg(1, s);
                ee.fpu_mut().set_reg(2, t);
                ee.fpu_mut().set_acc(values[(n * 5 + 3) % values.len()]);
                // One block: these three and the zeroed words (NOPs) after
                // them, up to MAX_BLOCK.
                let (mut reference, mut reference_bus) = (ee.clone(), bus.clone());
                reference.run(&mut reference_bus, 64).unwrap();
                let (mut ee, mut bus) = (ee, bus);
                let mut recompiler = Recompiler::new();
                ee.step_compiled(&mut bus, &mut recompiler, 64).unwrap();
                let what = format!("funct {funct:#x} of {s:#010x} and {t:#010x}");
                assert_same(&(reference, reference_bus), &(ee, bus), &what);
                assert_eq!(recompiler.executed(), 64, "{what}: compiled");
            }
        }
    }
}

#[test]
fn packed_arithmetic_and_divides_match_the_interpreter() {
    if !Recompiler::new().is_enabled() {
        return;
    }
    let mut rng = Rng(17);
    // Words whose lanes saturate, compare equal and differ in sign.
    let words =
        [0, 1, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0x7fff_8000, 0x80ff_7f01, 0x0001_fffe, 7];
    let groups = [0x08, 0x09, 0x28, 0x29].into_iter().flat_map(|f| (0..32).map(move |sa| (f, sa)));
    let shifts = [0x34, 0x36, 0x37, 0x3c, 0x3e, 0x3f];
    let shifts = shifts.into_iter().flat_map(|f| (0..32).map(move |sa| (f, sa)));
    let mmi: Vec<(u32, u32, u32)> =
        groups.chain(shifts).map(|(f, sa)| (0x1c << 26, sa, f)).collect();
    let divides = [(0, 0, 0x1a), (0, 0, 0x1b), (0x1c << 26, 0, 0x1a), (0x1c << 26, 0, 0x1b)];
    let mut compiled = 0;
    for (op, sa, funct) in mmi.into_iter().chain(divides) {
        // The destination may be a source, or `$zero`.
        let divides = matches!(funct, 0x1a | 0x1b);
        for rd in [3, 1, 2, 0].into_iter().take(if divides { 1 } else { 4 }) {
            // The result is used at once, low half and all.
            let program = [
                op | r(1, 2, if divides { 0 } else { rd }, sa, funct),
                r(rd, 3, 4, 0, 0x2d), // daddu a0, rd, v1
                r(0, 0, 5, 0, 0x10),  // mfhi  a1
                r(0, 0, 6, 0, 0x12),  // mflo  a2
            ];
            let (mut ee, mut bus) = machine(&program, &mut rng);
            ee.cop0.write(reg::STATUS, STATUS_KERNEL);
            ee.cop0.service();
            let mut recompiler = Recompiler::with_capacity(16 << 10);
            for (n, &s) in words.iter().enumerate() {
                for &t in &words {
                    let mut quad = |low: u32| {
                        (1..4).fold(u128::from(low), |quad, k| {
                            quad | u128::from(rng.pick(&words)) << (32 * k)
                        })
                    };
                    ee.set_gpr(1, quad(s));
                    ee.set_gpr(2, quad(t));
                    ee.set_hi(quad(n as u32));
                    ee.set_lo(quad(6));
                    ee.set_pc(CODE);
                    ee.cop0.set_status(STATUS_KERNEL);
                    ee.cop0.service();
                    let mut reference = ee.clone();
                    // Two blocks: these four and the NOPs after them.
                    reference.run(&mut bus, 128).unwrap();
                    let stop = ee.cycles() + 128;
                    while ee.cycles() < stop {
                        ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
                    }
                    let what = format!("{:#010x} of {s:#x} and {t:#x}", program[0]);
                    assert_eq!(reference.pc(), ee.pc(), "{what}: pc");
                    assert_eq!(reference.registers(), ee.registers(), "{what}");
                }
            }
            let all = 128 * (words.len() * words.len()) as u64;
            compiled += usize::from(recompiler.executed() == all);
        }
    }
    // 52 operations and 6 shifts by 32 counts, with four destinations, and the divides.
    assert_eq!(compiled, 4 * (52 + 6 * 32) + 4);
}

#[test]
fn self_contained_instructions_do_not_end_a_run() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    let program = [
        i(0x09, 0, 1, 1),  // addiu at, zero, 1
        i(0x36, 20, 1, 0), // lqc2  vf1, 0(s4)
        (0x12 << 26) | (0x1f << 21) | (1 << 16) | (1 << 11) | (2 << 6) | 0x28, // vadd vf2, vf1, vf1
        i(0x05, 1, 0, 2),  // bnez  at, +2
        i(0x3e, 20, 2, 16), // sqc2  vf2, 16(s4)  (delay slot)
        0,                 // nop   (skipped)
        i(0x2b, 22, 1, 0), // sw    at, 0(s6)    (over code)
        i(0x09, 0, 2, 2),  // addiu v0, zero, 2
        END_RUN,
    ];
    let mut rng = Rng(9);
    let (mut ee, mut bus) = machine(&program, &mut rng);
    ee.cop0.write(reg::STATUS, STATUS_KERNEL);
    ee.cop0.service();
    bus.put(DATA, &[1f32, 2.0, 3.0, 4.0].map(f32::to_bits));
    let mut reference = (ee.clone(), bus.clone());
    ee.step_compiled(&mut bus, &mut recompiler, 1000).unwrap();
    assert_eq!((ee.pc(), ee.cycles()), (CODE + 32, 7), "one run up to the COP0 instruction");
    assert_eq!(recompiler.executed(), 2, "the two addiu");
    assert_eq!(bus.read32(0x2_001c), 8f32.to_bits());
    assert_eq!(bus.read32(0x1_0000), 1, "stored over the first instruction");
    reference.0.run(&mut reference.1, 7).unwrap();
    assert_same(&reference, &(ee, bus), "the run");
}

#[test]
fn random_programs_match_the_interpreter() {
    if !Recompiler::new().is_enabled() {
        return;
    }
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (programs, cycles) = (200, 1000);
    let mut compiled_instructions = 0;
    for program in 0..programs {
        let len = 16 + rng.below(48);
        let words: Vec<u32> = (0..len).map(|at| random_instruction(&mut rng, at, len)).collect();
        let start = machine(&words, &mut rng);
        let ([interpreted, compiled], executed) = run_both(start, cycles, &mut rng);
        assert_same(&interpreted, &compiled, &format!("program {program}"));
        compiled_instructions += executed;
    }
    // A good part of the time goes to blocks. The rest goes to
    // instructions they leave to the interpreter and to deadlines: with
    // one every 40 cycles on average (real ones are far apart), the
    // interpreter often finishes a block a deadline cut short, up to its
    // branch.
    let share = compiled_instructions as f64 / (programs * cycles) as f64;
    assert!(share > 0.2, "only {:.0}% ran in blocks", share * 100.0);
    eprintln!("{:.0}% ran in blocks", share * 100.0);
}

#[test]
fn blocks_run_and_side_exits_resume_in_the_interpreter() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    let program = [
        i(0x09, 0, 1, 5),      // addiu at, zero, 5
        i(0x2b, 20, 1, 0),     // sw    at, 0(s4)       (RAM)
        i(0x2b, 23, 1, 0),     // sw    at, 0(s7)       (past RAM: side exit)
        i(0x23, 20, 2, 0),     // lw    v0, 0(s4)
        i(0x05, 2, 0, 0xffff), // bnez  v0, -1 (to itself)
        i(0x09, 2, 2, 0xffff), // addiu v0, v0, -1      (delay slot)
    ];
    let mut rng = Rng(1);
    let (mut ee, mut bus) = machine(&program, &mut rng);
    ee.set_gpr(23, 0x1000_0000);
    ee.step_compiled(&mut bus, &mut recompiler, u64::MAX).unwrap();
    assert_eq!((ee.pc(), ee.cycles()), (CODE + 8, 2), "left before the store past RAM");
    ee.step_compiled(&mut bus, &mut recompiler, u64::MAX).unwrap();
    assert_eq!(ee.cycles(), 3, "the store was interpreted");
    ee.step_compiled(&mut bus, &mut recompiler, 5).unwrap();
    assert_eq!(ee.cycles(), 4, "the block does not fit before cycle 5: one step");
    let blocks = recompiler.blocks();
    while ee.cycles() < 6 {
        ee.step_compiled(&mut bus, &mut recompiler, 6).unwrap();
    }
    assert_eq!((ee.pc(), ee.cycles()), (CODE + 16, 6), "the rest of the block interpreted");
    assert_eq!(ee.gpr(2) as u64, 4);
    assert_eq!(recompiler.blocks(), blocks, "nothing compiled in the middle of the block");
    // The branch target compiles: control flow left the straight run.
    ee.step_compiled(&mut bus, &mut recompiler, 11).unwrap();
    assert_eq!((ee.pc(), ee.cycles()), (CODE + 16, 10), "blocks back to back up to the deadline");
    assert_eq!(ee.gpr(2) as u64, 2);
    assert!(recompiler.blocks() >= 2);
}

#[test]
fn scratchpad_accesses_run_in_blocks() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    // Stores and loads of every width through the scratchpad (s5), one
    // through a mirror of it, then a misaligned one, which leaves.
    let program = [
        i(0x09, 0, 1, 0x1234),  // addiu at, zero, 0x1234
        i(0x2b, 21, 1, 8),      // sw    at, 8(s5)
        i(0x29, 21, 1, 0x3ffe), // sh   at, 0x3ffe(s5)
        i(0x28, 21, 1, 3),      // sb    at, 3(s5)
        i(0x3f, 21, 1, 16),     // sd    at, 16(s5)
        i(0x1f, 21, 1, 32),     // sq    at, 32(s5)
        i(0x23, 24, 2, 8),      // lw    v0, 8(t8)       (t8 = a mirror)
        i(0x25, 21, 3, 0x3ffe), // lhu  v1, 0x3ffe(s5)
        i(0x1e, 21, 4, 32),     // lq    a0, 32(s5)
        i(0x2b, 21, 1, 2),      // sw    at, 2(s5)       (misaligned: side exit)
    ];
    let mut rng = Rng(3);
    let (mut ee, mut bus) = machine(&program, &mut rng);
    ee.set_gpr(24, 0x7123_4000);
    ee.step_compiled(&mut bus, &mut recompiler, u64::MAX).unwrap();
    assert_eq!((ee.pc(), ee.cycles()), (CODE + 36, 9), "all but the misaligned store ran");
    assert_eq!(ee.scratchpad()[8..12], 0x1234u32.to_le_bytes());
    assert_eq!(ee.scratchpad()[0x3ffe..], 0x1234u16.to_le_bytes());
    assert_eq!(ee.scratchpad()[3], 0x34);
    assert_eq!(ee.scratchpad()[16..24], 0x1234u64.to_le_bytes());
    assert_eq!((ee.gpr(2) as u64, ee.gpr(3) as u64), (0x1234, 0x1234));
    assert_eq!(ee.gpr(4), ee.gpr(1), "the quadword came back");
}

#[test]
fn linked_blocks_run_without_returning() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    // A loop of one block, linked to itself.
    let program = [
        i(0x09, 0, 2, 100),    // addiu v0, zero, 100
        i(0x09, 2, 2, 0xffff), // addiu v0, v0, -1        <- loop
        i(0x09, 3, 3, 1),      // addiu v1, v1, 1
        0,                     // nop
        i(0x05, 2, 0, 0xfffc), // bnez  v0, loop
        0,                     // nop
        END_RUN,               // mfc0  zero, Status
    ];
    let mut rng = Rng(3);
    let (mut ee, mut bus) = machine(&program, &mut rng);
    ee.set_gpr(3, 0);
    while ee.pc() != CODE + 24 {
        let stop = ee.cycles() + 1000;
        ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
    }
    assert_eq!((ee.gpr(2) as u64, ee.gpr(3) as u64), (0, 100));
    assert!(
        recompiler.entries < 10,
        "100 trips round the loop took {} calls into native code",
        recompiler.entries
    );
}

#[test]
fn idle_loops_are_skipped_to_the_deadline() {
    if !Recompiler::new().is_enabled() {
        return;
    }
    // The kernel's idle thread: six NOPs, `B` back to the first, NOP.
    let kernel = [0, 0, 0, 0, 0, 0, BRANCH_ALWAYS | 0xfff9, 0];
    let mut rng = Rng(5);
    for _ in 0..20 {
        let ([interpreted, compiled], executed) =
            run_both(machine(&kernel, &mut rng), 5000, &mut rng);
        assert_same(&interpreted, &compiled, "idle loop");
        assert!(executed > 4000, "only {executed} cycles skipped");
    }
    let mut recompiler = Recompiler::new();
    let (mut ee, mut bus) = machine(&kernel, &mut rng);
    ee.step_compiled(&mut bus, &mut recompiler, ee.cycles() + 1_000_003).unwrap();
    assert_eq!(ee.cycles(), 1_000_003, "one call reaches the deadline");
    assert_eq!(recompiler.entries, 0, "no native code ran");
    assert_eq!(ee.pc(), CODE + 4 * (1_000_003 % 8));
}

#[test]
fn only_nop_loops_closed_by_a_branch_to_their_start_are_idle() {
    assert!(is_idle_loop(&[0, 0, BRANCH_ALWAYS | 0xfffd, 0]));
    assert!(is_idle_loop(&[BRANCH_ALWAYS | 0xffff, 0]), "B to itself");
    assert!(!is_idle_loop(&[0, i(0x09, 2, 2, 1), BRANCH_ALWAYS | 0xfffd, 0]), "work in the body");
    assert!(!is_idle_loop(&[0, 0, BRANCH_ALWAYS | 0xfffe, 0]), "back into the body");
    assert!(!is_idle_loop(&[0, 0, BRANCH_ALWAYS | 0xfffd, i(0x09, 2, 2, 1)]), "work in the slot");
    assert!(!is_idle_loop(&[0, 0, i(0x05, 2, 0, 0xfffd), 0]), "conditional");
}

#[test]
fn register_jumps_run_on_in_native_code() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    // A loop calling a function: the returns (`jr ra`) find the block
    // after the call in the dispatch table.
    let call = (0x03 << 26) | (((CODE & 0x0fff_ffff) >> 2) + 6);
    let program = [
        i(0x09, 0, 2, 100),    // addiu v0, zero, 100
        call,                  // jal   function          <- loop
        0,                     // nop
        i(0x05, 2, 0, 0xfffd), // bnez  v0, loop
        0,                     // nop
        END_RUN,               // mfc0  zero, Status
        i(0x09, 2, 2, 0xffff), // addiu v0, v0, -1        <- function
        r(31, 0, 0, 0, 0x08),  // jr    ra
        i(0x09, 3, 3, 1),      // addiu v1, v1, 1
    ];
    let mut rng = Rng(5);
    let (mut ee, mut bus) = machine(&program, &mut rng);
    ee.set_gpr(3, 0);
    let mut reference = (ee.clone(), bus.clone());
    while ee.pc() != CODE + 20 {
        let stop = ee.cycles() + 1000;
        ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
    }
    assert_eq!((ee.gpr(2) as u64, ee.gpr(3) as u64), (0, 100));
    assert!(
        recompiler.entries < 10,
        "100 calls took {} calls into native code",
        recompiler.entries
    );
    let cycles = ee.cycles();
    reference.0.run(&mut reference.1, cycles).unwrap();
    assert_same(&reference, &(ee, bus), "calls and returns");
}

#[test]
fn code_written_after_compiling_is_recompiled() {
    let mut recompiler = Recompiler::new();
    if !recompiler.is_enabled() {
        return;
    }
    let addiu = |value| i(0x09, 0, 1, value);
    let jump_back = (0x02 << 26) | ((CODE & 0x0fff_ffff) >> 2);
    // The block stores over its own first instruction, which takes effect
    // the next time round.
    let program = [addiu(1), i(0x2b, 22, 3, 0), jump_back, 0];
    let mut rng = Rng(2);
    let (mut ee, bus) = machine(&program, &mut rng);
    ee.set_gpr(3, u128::from(addiu(2)));
    let start = (ee.clone(), bus.clone());
    let ([interpreted, compiled], _) = run_both(start, 40, &mut rng);
    assert_same(&interpreted, &compiled, "self-modifying");
    assert_eq!(compiled.0.gpr(1) as u64, 2);

    // A write from outside (as by DMA) is noticed too. Each call has a
    // deadline: blocks run back to back until one, and this loop never
    // ends.
    let (mut ee, mut bus) = machine(&[addiu(7), jump_back, 0], &mut rng);
    for _ in 0..4 {
        let stop = ee.cycles() + 4;
        ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
    }
    assert_eq!(ee.gpr(1) as u64, 7);
    bus.put(CODE, &[addiu(9)]);
    for _ in 0..4 {
        let stop = ee.cycles() + 4;
        ee.step_compiled(&mut bus, &mut recompiler, stop).unwrap();
    }
    assert_eq!(ee.gpr(1) as u64, 9);
}

#[test]
fn a_disabled_recompiler_only_steps() {
    let mut recompiler = Recompiler::disabled();
    let mut rng = Rng(3);
    let (mut ee, mut bus) = machine(&[0, 0, 0], &mut rng);
    ee.step_compiled(&mut bus, &mut recompiler, u64::MAX).unwrap();
    assert_eq!(ee.cycles(), 1);
    assert_eq!(recompiler.blocks(), 0);
}
