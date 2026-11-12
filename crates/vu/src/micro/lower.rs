//! Lower operations: integer, load/store, flags, branches, FDIV, random
//! numbers, EFU and `XGKICK`.

use super::{Vu, f, field_mask, write_masked};
use crate::{VuMemory, float};

/// Instruction fields.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fields {
    op: u32,
    /// `it`/`ft` (bits 16..21).
    t: usize,
    /// `is`/`fs` (bits 11..16).
    s: usize,
    /// `id` (bits 6..11).
    d: usize,
    /// Field selectors for FDIV, `MTIR`, `RINIT`, EFU (`fsf`, `ftf`).
    fsf: usize,
    ftf: usize,
    /// Destination field mask (x = bit 3).
    mask: u8,
}

impl Fields {
    pub(super) fn decode(op: u32) -> Self {
        Self {
            op,
            t: ((op >> 16) & 0x1f) as usize,
            s: ((op >> 11) & 0x1f) as usize,
            d: ((op >> 6) & 0x1f) as usize,
            fsf: ((op >> 21) & 3) as usize,
            ftf: ((op >> 23) & 3) as usize,
            mask: field_mask(op),
        }
    }

    /// Special function index (opcode 0x40 with bits 2..6 all set).
    fn function(self) -> u32 {
        ((self.op >> 4) & 0x7c) | (self.op & 3)
    }

    /// Signed 11-bit offset.
    fn imm11(self) -> i32 {
        ((self.op & 0x7ff) as i32) << 21 >> 21
    }

    /// Signed 5-bit immediate (`IADDI`).
    fn imm5(self) -> i32 {
        (((self.op >> 6) & 0x1f) as i32) << 27 >> 27
    }

    /// Unsigned 15-bit immediate (`IADDIU`/`ISUBIU`).
    fn imm15(self) -> u16 {
        ((self.op & 0x7ff) | ((self.op >> 10) & 0x7800)) as u16
    }

    /// 12-bit status mask (`FS*`).
    fn imm12(self) -> u16 {
        (((self.op >> 10) & 0x800) | (self.op & 0x7ff)) as u16
    }

    fn imm24(self) -> u32 {
        self.op & 0xff_ffff
    }
}

/// Special lower function index (opcode 0x40 with bits 2..6 all set).
fn special(op: u32) -> Option<u32> {
    (op >> 25 == 0x40 && op & 0x3c == 0x3c).then_some(((op >> 4) & 0x7c) | (op & 3))
}

/// The VF register a lower operation writes, for the pair conflict check.
pub(super) fn vf_destination(op: u32) -> Option<usize> {
    let fields = Fields::decode(op);
    let t = match op >> 25 {
        0x00 => Some(fields.t), // LQ
        0x40 => match special(op)? {
            // MOVE, MR32, LQI, LQD, MFIR, RNEXT, RGET, MFP
            0x30 | 0x31 | 0x34 | 0x36 | 0x3d | 0x40 | 0x41 | 0x64 => Some(fields.t),
            _ => None,
        },
        _ => None,
    };
    t.filter(|&t| t != 0)
}

/// Whether a lower operation writes the clip flags (`FCSET`).
pub(super) fn writes_clip(op: u32) -> bool {
    op >> 25 == 0x11
}

/// Executes one decoded lower operation: the unit, the operation's fields,
/// its byte address (for branches) and the unit's memory.
pub(super) type Handler = fn(&mut Vu, &Fields, u32, &mut VuMemory);

/// Data memory quadword `base + offset` (wrapped by the memory).
fn address(base: u16, offset: i32) -> usize {
    (i32::from(base) + offset) as u32 as usize
}

/// Takes the branch at `pc` to its offset target if `taken`.
fn branch(vu: &mut Vu, x: &Fields, pc: u32, taken: bool) {
    if taken {
        vu.delayed_branch = Some((pc as i32 + 8 + x.imm11() * 8) as u32);
    }
}

/// The handler for lower operation `op` (not used with the I bit, where
/// the lower word is an immediate). Operations are decoded once per micro
/// address, like the upper ones (see `upper`).
pub(super) fn handler(op: u32) -> Handler {
    match op >> 25 {
        0x00 => |vu, x, _, memory| {
            let value = memory.read_qword(address(vu.vi[x.s & 0xf], x.imm11()));
            write_masked(&mut vu.vf[x.t], x.mask, value);
        },
        0x01 => |vu, x, _, memory| {
            let at = address(vu.vi[x.t & 0xf], x.imm11());
            store(memory, at, x.mask, vu.vf[x.s]);
        },
        0x04 => |vu, x, _, memory| {
            let word = memory.read_qword(address(vu.vi[x.s & 0xf], x.imm11()));
            vu.set_vi(x.t, first_field(word, x.mask) as u16);
        },
        0x05 => |vu, x, _, memory| {
            let at = address(vu.vi[x.s & 0xf], x.imm11());
            store(memory, at, x.mask, [u32::from(vu.vi[x.t & 0xf]); 4]);
        },
        0x08 => |vu, x, _, _| vu.set_vi_late(x.t, vu.vi[x.s & 0xf].wrapping_add(x.imm15())),
        0x09 => |vu, x, _, _| vu.set_vi_late(x.t, vu.vi[x.s & 0xf].wrapping_sub(x.imm15())),
        0x10 => |vu, x, _, _| vu.set_vi(1, u16::from(vu.clip & 0xff_ffff == x.imm24())),
        0x11 => |vu, x, _, _| vu.pipeline.pending.clip = x.imm24(),
        0x12 => |vu, x, _, _| vu.set_vi(1, u16::from(vu.clip & x.imm24() != 0)),
        0x13 => |vu, x, _, _| {
            vu.set_vi(1, u16::from((vu.clip | x.imm24()) & 0xff_ffff == 0xff_ffff));
        },
        0x14 => |vu, x, _, _| vu.set_vi(x.t, u16::from(vu.status & 0xfff == x.imm12())),
        0x15 => |vu, x, _, _| {
            let pending = &mut vu.pipeline.pending;
            pending.status = (pending.status & 0x3f) | (x.imm12() & 0xfc0);
        },
        0x16 => |vu, x, _, _| vu.set_vi(x.t, vu.status & x.imm12()),
        0x17 => |vu, x, _, _| vu.set_vi(x.t, (vu.status | x.imm12()) & 0xfff),
        0x18 => |vu, x, _, _| vu.set_vi(x.t, u16::from(vu.mac == vu.vi[x.s & 0xf])),
        0x1a => |vu, x, _, _| vu.set_vi(x.t, vu.mac & vu.vi[x.s & 0xf]),
        0x1b => |vu, x, _, _| vu.set_vi(x.t, vu.mac | vu.vi[x.s & 0xf]),
        0x1c => |vu, x, _, _| vu.set_vi(x.t, (vu.clip & 0xfff) as u16),
        0x20 => |vu, x, pc, _| branch(vu, x, pc, true),
        0x21 => |vu, x, pc, _| {
            vu.set_vi(x.t, ((pc + 16) / 8) as u16);
            branch(vu, x, pc, true);
        },
        0x24 => |vu, x, _, _| vu.delayed_branch = Some(u32::from(vu.vi[x.s & 0xf]) * 8),
        0x25 => |vu, x, pc, _| {
            let target = u32::from(vu.vi[x.s & 0xf]) * 8;
            vu.set_vi(x.t, ((pc + 16) / 8) as u16);
            vu.delayed_branch = Some(target);
        },
        0x28 => |vu, x, pc, _| branch(vu, x, pc, vu.branch_vi(x.t) == vu.branch_vi(x.s)),
        0x29 => |vu, x, pc, _| branch(vu, x, pc, vu.branch_vi(x.t) != vu.branch_vi(x.s)),
        0x2c => |vu, x, pc, _| branch(vu, x, pc, (vu.branch_vi(x.s) as i16) < 0),
        0x2d => |vu, x, pc, _| branch(vu, x, pc, (vu.branch_vi(x.s) as i16) > 0),
        0x2e => |vu, x, pc, _| branch(vu, x, pc, (vu.branch_vi(x.s) as i16) <= 0),
        0x2f => |vu, x, pc, _| branch(vu, x, pc, (vu.branch_vi(x.s) as i16) >= 0),
        0x40 => match special(op) {
            Some(function) => special_handler(function),
            None => integer_handler(op),
        },
        // Undefined: nothing.
        _ => nop,
    }
}

fn nop(_: &mut Vu, _: &Fields, _: u32, _: &mut VuMemory) {}

/// `IADD`, `ISUB`, `IADDI`, `IAND`, `IOR`.
fn integer_handler(op: u32) -> Handler {
    match op & 0x3f {
        0x30 => |vu, x, _, _| {
            vu.set_vi_late(x.d, vu.vi[x.s & 0xf].wrapping_add(vu.vi[x.t & 0xf]));
        },
        0x31 => |vu, x, _, _| {
            vu.set_vi_late(x.d, vu.vi[x.s & 0xf].wrapping_sub(vu.vi[x.t & 0xf]));
        },
        0x32 => |vu, x, _, _| {
            vu.set_vi_late(x.t, vu.vi[x.s & 0xf].wrapping_add(x.imm5() as u16));
        },
        0x34 => |vu, x, _, _| vu.set_vi_late(x.d, vu.vi[x.s & 0xf] & vu.vi[x.t & 0xf]),
        0x35 => |vu, x, _, _| vu.set_vi_late(x.d, vu.vi[x.s & 0xf] | vu.vi[x.t & 0xf]),
        _ => nop,
    }
}

/// The special lower operations (opcode 0x40, by function index).
fn special_handler(function: u32) -> Handler {
    match function {
        0x30 => |vu, x, _, _| {
            let fs = vu.vf[x.s];
            write_masked(&mut vu.vf[x.t], x.mask, fs);
        },
        0x31 => |vu, x, _, _| {
            let fs = vu.vf[x.s];
            write_masked(&mut vu.vf[x.t], x.mask, [fs[1], fs[2], fs[3], fs[0]]);
        },
        0x34 => |vu, x, _, memory| {
            let is = x.s & 0xf;
            let value = memory.read_qword(usize::from(vu.vi[is]));
            write_masked(&mut vu.vf[x.t], x.mask, value);
            vu.set_vi_late(is, vu.vi[is].wrapping_add(1));
        },
        0x35 => |vu, x, _, memory| {
            let it = x.t & 0xf;
            store(memory, usize::from(vu.vi[it]), x.mask, vu.vf[x.s]);
            vu.set_vi_late(it, vu.vi[it].wrapping_add(1));
        },
        0x36 => |vu, x, _, memory| {
            let is = x.s & 0xf;
            vu.set_vi_late(is, vu.vi[is].wrapping_sub(1));
            let value = memory.read_qword(usize::from(vu.vi[is]));
            write_masked(&mut vu.vf[x.t], x.mask, value);
        },
        0x37 => |vu, x, _, memory| {
            let it = x.t & 0xf;
            vu.set_vi_late(it, vu.vi[it].wrapping_sub(1));
            store(memory, usize::from(vu.vi[it]), x.mask, vu.vf[x.s]);
        },
        0x38 => |vu, x, _, _| vu.divide(vu.vf[x.s][x.fsf], vu.vf[x.t][x.ftf], false),
        0x39 => |vu, x, _, _| {
            let t = vu.vf[x.t][x.ftf];
            vu.set_fdiv_flags(f(t) < 0.0, false);
            vu.pipeline.pending.q = float::clamp(f(t).abs().sqrt());
        },
        0x3a => |vu, x, _, _| vu.divide(vu.vf[x.s][x.fsf], vu.vf[x.t][x.ftf], true),
        // WAITQ only stalls (see `pipeline`).
        0x3b => nop,
        0x3c => |vu, x, _, _| vu.set_vi_late(x.t & 0xf, vu.vf[x.s][x.fsf] as u16),
        0x3d => |vu, x, _, _| {
            let value = i32::from(vu.vi[x.s & 0xf] as i16) as u32;
            write_masked(&mut vu.vf[x.t], x.mask, [value; 4]);
        },
        0x3e => |vu, x, _, memory| {
            let word = memory.read_qword(usize::from(vu.vi[x.s & 0xf]));
            vu.set_vi(x.t & 0xf, first_field(word, x.mask) as u16);
        },
        0x3f => |vu, x, _, memory| {
            let value = [u32::from(vu.vi[x.t & 0xf]); 4];
            store(memory, usize::from(vu.vi[x.s & 0xf]), x.mask, value);
        },
        0x40 => |vu, x, _, _| {
            vu.advance_random();
            write_masked(&mut vu.vf[x.t], x.mask, [vu.r; 4]);
        },
        0x41 => |vu, x, _, _| write_masked(&mut vu.vf[x.t], x.mask, [vu.r; 4]),
        0x42 => |vu, x, _, _| vu.r = 0x3f80_0000 | (vu.vf[x.s][x.fsf] & 0x7f_ffff),
        0x43 => |vu, x, _, _| vu.r = 0x3f80_0000 | ((vu.r ^ vu.vf[x.s][x.fsf]) & 0x7f_ffff),
        0x64 => |vu, x, _, _| write_masked(&mut vu.vf[x.t], x.mask, [vu.p; 4]),
        0x68 => |vu, x, _, _| vu.set_vi(x.t & 0xf, (vu.top & 0x3ff) as u16),
        0x69 => |vu, x, _, _| vu.set_vi(x.t & 0xf, (vu.itop & 0x3ff) as u16),
        // Delivered after the next pair (see `Vu::step`).
        0x6c => |vu, x, _, _| vu.kick = Some(u32::from(vu.vi[x.s & 0xf])),
        0x70..=0x7e => |vu, x, _, _| vu.efu(x.function(), vu.vf[x.s], x.fsf),
        _ => nop,
    }
}

impl Vu {
    /// Executes lower operation `op` at `pc`, decoding it first (macro
    /// mode; microprograms call the handler they cached).
    pub(super) fn lower(&mut self, op: u32, pc: u32, memory: &mut VuMemory) {
        handler(op)(self, &Fields::decode(op), pc, memory);
    }

    /// `DIV` (`Q = fs / ft`) and `RSQRT` (`Q = fs / sqrt(|ft|)`).
    fn divide(&mut self, s: u32, t: u32, root: bool) {
        let (fs, ft) = (f(s), f(t));
        let negative_root = root && ft < 0.0;
        if ft == 0.0 {
            self.set_fdiv_flags(fs == 0.0, fs != 0.0);
            let sign = (s ^ t) & 0x8000_0000;
            self.pipeline.pending.q = sign | float::MAX;
            return;
        }
        self.set_fdiv_flags(negative_root, false);
        let divisor = if root { ft.abs().sqrt() } else { ft };
        self.pipeline.pending.q = float::clamp(fs / divisor);
    }

    /// The EFU (elementary function unit) operations writing `P`.
    fn efu(&mut self, function: u32, fs: [u32; 4], fsf: usize) {
        let [x, y, z, w] = fs.map(f);
        let sum_squares = x * x + y * y + z * z;
        let s = f(fs[fsf]);
        let p = match function {
            0x70 => sum_squares,
            0x71 => 1.0 / sum_squares,
            0x72 => sum_squares.sqrt(),
            0x73 => 1.0 / sum_squares.sqrt(),
            0x74 => {
                if x == 0.0 {
                    0.0
                } else {
                    y.atan2(x)
                }
            }
            0x75 => {
                if x == 0.0 {
                    0.0
                } else {
                    z.atan2(x)
                }
            }
            0x76 => x + y + z + w,
            0x78 => s.abs().sqrt(),
            0x79 => 1.0 / s.abs().sqrt(),
            0x7a => 1.0 / s,
            0x7c => s.sin(),
            0x7d => s.atan(),
            0x7e => (-s).exp(),
            // WAITP and undefined codes.
            _ => return,
        };
        self.pipeline.pending.p = float::clamp(p);
    }

    /// Steps the random number generator (PCSX2's 23-bit LFSR).
    fn advance_random(&mut self) {
        let feedback = ((self.r >> 4) & 1) ^ ((self.r >> 22) & 1);
        self.r = (((self.r << 1) ^ feedback) & 0x7f_ffff) | 0x3f80_0000;
    }

    fn set_vi(&mut self, reg: usize, value: u16) {
        if reg & 0xf != 0 {
            self.vi[reg & 0xf] = value;
        }
    }
}

/// Stores the fields of `value` selected by `mask` at quadword `at`.
fn store(memory: &mut VuMemory, at: usize, mask: u8, value: [u32; 4]) {
    let mut qword = memory.read_qword(at);
    write_masked(&mut qword, mask, value);
    memory.write_qword(at, qword);
}

/// The first field selected by `mask` (x first), for `ILW`/`ILWR`.
fn first_field(word: [u32; 4], mask: u8) -> u32 {
    (0..4).find(|&k| mask & (8 >> k) != 0).map_or(word[0], |k| word[k])
}
