//! Random microprograms against a pinned result.
//!
//! Thousands of random instruction pairs (biased toward defined operations,
//! small registers and short branches) run on VU1 with random budgets, so
//! programs stop and resume at every kind of pair, and with micro memory
//! rewritten between runs. A hash of everything they leave behind is
//! pinned: any change to what the interpreter computes, including its
//! pipeline timing, moves it. Faster implementations (decode caches,
//! blocks, native code) must keep it; a deliberate change in behaviour
//! re-pins it and says why in the commit.
//!
//! The hash covers only operations that are exact in IEEE arithmetic: the
//! EFU's transcendental functions (`ESIN`, `EATAN*`, `EEXP`) use the host's
//! maths library, which may round differently between systems.

use ps2_vu::{Vu, VuMemory, VuOutput};

/// Pairs of micro memory the programs occupy.
const PAIRS: usize = 64;

/// xorshift64: small, deterministic and good enough for test inputs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

/// FNV-1a over the bytes of `value`.
fn mix(hash: &mut u64, value: u64) {
    for byte in value.to_le_bytes() {
        *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
}

/// A random upper word: rarely the E bit, sometimes the I bit, half the
/// time a defined-looking FMAC operation on low registers.
fn upper(rng: &mut Rng) -> u32 {
    let mut word = rng.next();
    if rng.below(5) != 0 {
        word &= !(1 << 31);
    }
    if rng.below(40) != 0 {
        word &= !(1 << 30);
    }
    if rng.below(2) == 0 {
        let registers = (rng.below(8) << 16) | (rng.below(8) << 11) | (rng.below(8) << 6);
        word = (word & 0xffe0_0000) | registers | rng.below(0x40);
    }
    // The D and T bits (debug break, trap) are not emulated.
    word & !(3 << 27)
}

/// A random lower word: a defined opcode, low registers, short branches.
fn lower(rng: &mut Rng) -> u32 {
    const OPCODES: [u32; 34] = [
        0x00, 0x01, 0x04, 0x05, 0x08, 0x09, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18,
        0x1a, 0x1b, 0x1c, 0x20, 0x21, 0x24, 0x25, 0x28, 0x29, 0x2c, 0x2d, 0x2e, 0x2f, 0x40, 0x40,
        0x40, 0x40, 0x40, 0x40,
    ];
    let opcode = OPCODES[rng.below(OPCODES.len() as u32) as usize];
    let mut word = (opcode << 25) | (rng.next() & 0x01ff_ffff);
    if opcode == 0x40 && rng.below(3) != 0 {
        // A special function.
        let index = 0x30 + rng.below(0x50);
        word = (word & !0x7ff) | ((rng.below(32) << 6) & 0x7c0) | ((index >> 2) << 6) | 0x3c;
        word |= index & 3;
    }
    // Random words can decode as specials too: none may be an inexact EFU
    // function, or the hash would depend on the host's maths library.
    if opcode == 0x40 && word & 0x3c == 0x3c {
        let index = ((word >> 4) & 0x7c) | (word & 3);
        if is_inexact_efu(index) {
            word = (word & !0x7c3) | ((0x76 >> 2) << 6) | 0x3c | (0x76 & 3);
        }
    }
    if (0x20..=0x2f).contains(&opcode) {
        let offset = (rng.below(16) as i32 - 8) as u32 & 0x7ff;
        word = (word & !0x7ff) | offset;
    }
    let (t, s) = (rng.below(8), rng.below(8));
    (word & !(0x1f << 16) & !(0x1f << 11)) | (t << 16) | (s << 11)
}

/// EFU functions computed with the host's maths library (`EATANxy`,
/// `EATANxz`, `ESIN`, `EATAN`, `EEXP`), whose rounding varies by system.
fn is_inexact_efu(index: u32) -> bool {
    matches!(index, 0x74 | 0x75 | 0x7c..=0x7e)
}

/// Runs the programs of one seed and hashes what they leave.
fn run_seed(seed: u64) -> u64 {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let (mut vu, mut memory) = (Vu::default(), VuMemory::vu1());
    for register in &mut vu.vf[1..] {
        *register = std::array::from_fn(|_| {
            if rng.below(4) == 0 { rng.next() } else { (rng.below(200) as f32 - 100.0).to_bits() }
        });
    }
    for register in &mut vu.vi[1..] {
        *register = rng.below(64) as u16;
    }
    for quadword in 0..64 {
        memory.write_qword(quadword, std::array::from_fn(|_| rng.below(1000)));
    }
    let write_pair = |memory: &mut VuMemory, rng: &mut Rng, n: usize| {
        memory.write_micro_word(n * 8, lower(rng));
        memory.write_micro_word(n * 8 + 4, upper(rng));
    };
    for n in 0..PAIRS {
        write_pair(&mut memory, &mut rng, n);
    }

    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut out = Vec::new();
    for _ in 0..4 {
        vu.start(Some(rng.below(PAIRS as u32 / 2)));
        for _ in 0..400 {
            if !vu.running() {
                break;
            }
            let executed = vu.run(&mut memory, u64::from(1 + rng.below(40)), &mut out);
            mix(&mut hash, executed);
            for VuOutput::Kick(address) in out.drain(..) {
                mix(&mut hash, u64::from(address));
            }
            // As `MPG` would, while the program is stopped.
            if rng.below(8) == 0 {
                let pair = rng.below(PAIRS as u32) as usize;
                write_pair(&mut memory, &mut rng, pair);
            }
        }
        for &word in vu.vf.iter().chain([&vu.acc]).flatten() {
            mix(&mut hash, u64::from(word));
        }
        for &register in &vu.vi {
            mix(&mut hash, u64::from(register));
        }
        let (mac, status) = (u32::from(vu.mac), u32::from(vu.status));
        for word in [vu.q, vu.p, vu.i, vu.r, mac, status, vu.clip, vu.pc, u32::from(vu.running())] {
            mix(&mut hash, u64::from(word));
        }
    }
    for word in (0..memory.data_qwords()).flat_map(|quadword| memory.read_qword(quadword)) {
        mix(&mut hash, u64::from(word));
    }
    hash
}

#[test]
fn random_programs_leave_the_pinned_state() {
    let mut total = 0xcbf2_9ce4_8422_2325;
    for seed in 1..=200u64 {
        mix(&mut total, run_seed(seed));
    }
    assert_eq!(total, 0x32a7_065f_1e60_b658, "VU results changed: see the module documentation");
}

/// The interpreter's registers and outputs, to compare two units.
fn snapshot(vu: &Vu) -> String {
    format!(
        "vf {:x?}
acc {:x?} vi {:x?}
q {:x} p {:x} i {:x} r {:x} mac {:x} status {:x} clip {:x} pc {:x} running {}",
        vu.vf,
        vu.acc,
        vu.vi,
        vu.q,
        vu.p,
        vu.i,
        vu.r,
        vu.mac,
        vu.status,
        vu.clip,
        vu.pc,
        vu.running()
    )
}

#[test]
fn native_code_matches_the_interpreter() {
    compare_native(200, lower);
}

/// A random lower word without the operations native code leaves to the
/// interpreter (EFU, random numbers), so most blocks run natively and
/// link to each other.
fn native_lower(rng: &mut Rng) -> u32 {
    loop {
        let word = lower(rng);
        let function = ((word >> 4) & 0x7c) | (word & 3);
        let special = word >> 25 == 0x40 && word & 0x3c == 0x3c;
        if !(special && matches!(function, 0x40..=0x43 | 0x70..=0x7a | 0x7c..=0x7e)) {
            return word;
        }
    }
}

#[test]
fn native_blocks_linked_together_match_the_interpreter() {
    compare_native(200, native_lower);
}

fn compare_native(seeds: u64, lower: fn(&mut Rng) -> u32) {
    for seed in 1..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let (mut vu, mut memory) = (Vu::default(), VuMemory::vu1());
        for register in &mut vu.vf[1..] {
            *register = std::array::from_fn(|_| {
                if rng.below(4) == 0 {
                    rng.next()
                } else {
                    (rng.below(200) as f32 - 100.0).to_bits()
                }
            });
        }
        for register in &mut vu.vi[1..] {
            *register = rng.below(64) as u16;
        }
        for quadword in 0..64 {
            memory.write_qword(quadword, std::array::from_fn(|_| rng.below(1000)));
        }
        let write_pair = |memory: &mut VuMemory, rng: &mut Rng, n: usize| {
            memory.write_micro_word(n * 8, lower(rng));
            memory.write_micro_word(n * 8 + 4, upper(rng));
        };
        for n in 0..PAIRS {
            write_pair(&mut memory, &mut rng, n);
        }
        let (mut reference, mut reference_memory) = (vu.clone(), memory.clone());
        reference.set_native(false);
        for program in 0..4 {
            let start = rng.below(PAIRS as u32 / 2);
            vu.start(Some(start));
            reference.start(Some(start));
            for step in 0..400 {
                if !vu.running() {
                    break;
                }
                let budget = u64::from(1 + rng.below(40));
                let pc = vu.pc;
                let (mut out, mut reference_out) = (Vec::new(), Vec::new());
                let executed = vu.run(&mut memory, budget, &mut out);
                let expected = reference.run(&mut reference_memory, budget, &mut reference_out);
                let what = format!("seed {seed} program {program} step {step} from pc {pc:#x}");
                assert_eq!((executed, &out), (expected, &reference_out), "{what}");
                assert_eq!(snapshot(&vu), snapshot(&reference), "{what}");
                assert!(memory.data == reference_memory.data, "{what}: data memory");
                if rng.below(8) == 0 {
                    let pair = rng.below(PAIRS as u32) as usize;
                    let (lower, upper) = (lower(&mut rng), upper(&mut rng));
                    for m in [&mut memory, &mut reference_memory] {
                        m.write_micro_word(pair * 8, lower);
                        m.write_micro_word(pair * 8 + 4, upper);
                    }
                }
            }
        }
    }
}

/// What one data memory holds, to tell when a kick saw it.
fn memory_hash(memory: &VuMemory) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for word in (0..memory.data_qwords()).flat_map(|quadword| memory.read_qword(quadword)) {
        mix(&mut hash, u64::from(word));
    }
    hash
}

/// `Vu::run_kicking` hands over the kicks `Vu::run` stops at, with data
/// memory as it was then, and leaves the same unit.
#[test]
fn kicks_handed_over_while_running_match_stopping_at_each() {
    let mut kicked = 0;
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
        let (mut vu, mut memory) = (Vu::default(), VuMemory::vu1());
        for register in &mut vu.vf[1..] {
            *register = std::array::from_fn(|_| (rng.below(200) as f32 - 100.0).to_bits());
        }
        for register in &mut vu.vi[1..] {
            *register = rng.below(64) as u16;
        }
        for n in 0..PAIRS {
            memory.write_micro_word(n * 8, native_lower(&mut rng));
            memory.write_micro_word(n * 8 + 4, upper(&mut rng));
        }
        let (mut stopping, mut stopping_memory) = (vu.clone(), memory.clone());
        for program in 0..4 {
            let start = rng.below(PAIRS as u32 / 2);
            vu.start(Some(start));
            stopping.start(Some(start));
            let budget = u64::from(1 + rng.below(2000));
            let mut out = Vec::new();
            let (mut kicks, mut expected) = (Vec::new(), Vec::new());
            let mut left = budget;
            while vu.running() && left > 0 {
                left -= vu.run_kicking(&mut memory, left, &mut out, |memory, address| {
                    kicks.push((address, memory_hash(memory)));
                });
                assert!(out.is_empty());
            }
            let mut left = budget;
            while stopping.running() && left > 0 {
                left -= stopping.run(&mut stopping_memory, left, &mut out);
                for VuOutput::Kick(address) in out.drain(..) {
                    expected.push((address, memory_hash(&stopping_memory)));
                }
            }
            let what = format!("seed {seed} program {program}");
            assert_eq!(kicks, expected, "{what}");
            assert_eq!(snapshot(&vu), snapshot(&stopping), "{what}");
            assert!(memory.data == stopping_memory.data, "{what}: data memory");
            kicked += kicks.len();
        }
    }
    assert!(kicked > 100, "the programs kick ({kicked} times)");
}
