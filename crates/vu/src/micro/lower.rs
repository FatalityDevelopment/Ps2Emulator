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
        }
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

impl Vu {
    /// Executes a lower operation at `pc`.
    pub(super) fn lower(&mut self, op: u32, pc: u32, memory: &mut VuMemory) {
        let x = Fields::decode(op);
        let mask = field_mask(op);
        let vi = |vu: &Self, r: usize| vu.vi[r & 0xf];
        let branch_offset = |vu: &mut Self, taken: bool| {
            if taken {
                vu.delayed_branch = Some((pc as i32 + 8 + x.imm11() * 8) as u32);
            }
        };
        let address = |base: u16, offset: i32| (i32::from(base) + offset) as u32 as usize;
        match op >> 25 {
            0x00 => {
                let value = memory.read_qword(address(vi(self, x.s), x.imm11()));
                write_masked(&mut self.vf[x.t], mask, value);
            }
            0x01 => {
                let at = address(vi(self, x.t), x.imm11());
                store(memory, at, mask, self.vf[x.s]);
            }
            0x04 => {
                let word = memory.read_qword(address(vi(self, x.s), x.imm11()));
                self.set_vi(x.t, first_field(word, mask) as u16);
            }
            0x05 => {
                let at = address(vi(self, x.s), x.imm11());
                store(memory, at, mask, [u32::from(vi(self, x.t)); 4]);
            }
            0x08 => self.set_vi_late(x.t, vi(self, x.s).wrapping_add(x.imm15())),
            0x09 => self.set_vi_late(x.t, vi(self, x.s).wrapping_sub(x.imm15())),
            0x10 => self.set_vi(1, u16::from(self.clip & 0xff_ffff == x.imm24())),
            0x11 => self.pipeline.pending.clip = x.imm24(),
            0x12 => self.set_vi(1, u16::from(self.clip & x.imm24() != 0)),
            0x13 => self.set_vi(1, u16::from((self.clip | x.imm24()) & 0xff_ffff == 0xff_ffff)),
            0x14 => self.set_vi(x.t, u16::from(self.status & 0xfff == x.imm12())),
            0x15 => {
                let pending = &mut self.pipeline.pending;
                pending.status = (pending.status & 0x3f) | (x.imm12() & 0xfc0);
            }
            0x16 => self.set_vi(x.t, self.status & x.imm12()),
            0x17 => self.set_vi(x.t, (self.status | x.imm12()) & 0xfff),
            0x18 => self.set_vi(x.t, u16::from(self.mac == vi(self, x.s))),
            0x1a => self.set_vi(x.t, self.mac & vi(self, x.s)),
            0x1b => self.set_vi(x.t, self.mac | vi(self, x.s)),
            0x1c => self.set_vi(x.t, (self.clip & 0xfff) as u16),
            0x20 => branch_offset(self, true),
            0x21 => {
                self.set_vi(x.t, ((pc + 16) / 8) as u16);
                branch_offset(self, true);
            }
            0x24 => self.delayed_branch = Some(u32::from(vi(self, x.s)) * 8),
            0x25 => {
                let target = u32::from(vi(self, x.s)) * 8;
                self.set_vi(x.t, ((pc + 16) / 8) as u16);
                self.delayed_branch = Some(target);
            }
            0x28 => branch_offset(self, self.branch_vi(x.t) == self.branch_vi(x.s)),
            0x29 => branch_offset(self, self.branch_vi(x.t) != self.branch_vi(x.s)),
            0x2c => branch_offset(self, (self.branch_vi(x.s) as i16) < 0),
            0x2d => branch_offset(self, (self.branch_vi(x.s) as i16) > 0),
            0x2e => branch_offset(self, (self.branch_vi(x.s) as i16) <= 0),
            0x2f => branch_offset(self, (self.branch_vi(x.s) as i16) >= 0),
            0x40 => match special(op) {
                Some(function) => self.lower_special(function, x, mask, memory),
                None => self.integer_arithmetic(x),
            },
            // Undefined: nothing.
            _ => {}
        }
    }

    /// `IADD`, `ISUB`, `IADDI`, `IAND`, `IOR`.
    pub(super) fn integer_arithmetic(&mut self, x: Fields) {
        let (s, t) = (self.vi[x.s & 0xf], self.vi[x.t & 0xf]);
        match x.op & 0x3f {
            0x30 => self.set_vi_late(x.d, s.wrapping_add(t)),
            0x31 => self.set_vi_late(x.d, s.wrapping_sub(t)),
            0x32 => self.set_vi_late(x.t, s.wrapping_add(x.imm5() as u16)),
            0x34 => self.set_vi_late(x.d, s & t),
            0x35 => self.set_vi_late(x.d, s | t),
            _ => {}
        }
    }

    pub(super) fn lower_special(
        &mut self,
        function: u32,
        x: Fields,
        mask: u8,
        memory: &mut VuMemory,
    ) {
        let fs = self.vf[x.s];
        let (is, it) = (x.s & 0xf, x.t & 0xf);
        match function {
            0x30 => write_masked(&mut self.vf[x.t], mask, fs),
            0x31 => write_masked(&mut self.vf[x.t], mask, [fs[1], fs[2], fs[3], fs[0]]),
            0x34 => {
                let value = memory.read_qword(usize::from(self.vi[is]));
                write_masked(&mut self.vf[x.t], mask, value);
                self.set_vi_late(is, self.vi[is].wrapping_add(1));
            }
            0x35 => {
                store(memory, usize::from(self.vi[it]), mask, fs);
                self.set_vi_late(it, self.vi[it].wrapping_add(1));
            }
            0x36 => {
                self.set_vi_late(is, self.vi[is].wrapping_sub(1));
                let value = memory.read_qword(usize::from(self.vi[is]));
                write_masked(&mut self.vf[x.t], mask, value);
            }
            0x37 => {
                self.set_vi_late(it, self.vi[it].wrapping_sub(1));
                store(memory, usize::from(self.vi[it]), mask, fs);
            }
            0x38 => self.divide(fs[x.fsf], self.vf[x.t][x.ftf], false),
            0x39 => {
                let t = self.vf[x.t][x.ftf];
                self.set_fdiv_flags(f(t) < 0.0, false);
                self.pipeline.pending.q = float::clamp(f(t).abs().sqrt());
            }
            0x3a => self.divide(fs[x.fsf], self.vf[x.t][x.ftf], true),
            // WAITQ only stalls (see `pipeline`).
            0x3b => {}
            0x3c => self.set_vi_late(it, fs[x.fsf] as u16),
            0x3d => {
                write_masked(&mut self.vf[x.t], mask, [i32::from(self.vi[is] as i16) as u32; 4]);
            }
            0x3e => {
                let word = memory.read_qword(usize::from(self.vi[is]));
                self.set_vi(it, first_field(word, mask) as u16);
            }
            0x3f => store(memory, usize::from(self.vi[is]), mask, [u32::from(self.vi[it]); 4]),
            0x40 => {
                self.advance_random();
                write_masked(&mut self.vf[x.t], mask, [self.r; 4]);
            }
            0x41 => write_masked(&mut self.vf[x.t], mask, [self.r; 4]),
            0x42 => self.r = 0x3f80_0000 | (fs[x.fsf] & 0x7f_ffff),
            0x43 => self.r = 0x3f80_0000 | ((self.r ^ fs[x.fsf]) & 0x7f_ffff),
            0x64 => write_masked(&mut self.vf[x.t], mask, [self.p; 4]),
            0x68 => self.set_vi(it, (self.top & 0x3ff) as u16),
            0x69 => self.set_vi(it, (self.itop & 0x3ff) as u16),
            // Delivered after the next pair (see `Vu::step`).
            0x6c => self.kick = Some(u32::from(self.vi[is])),
            0x70..=0x7e => self.efu(function, fs, x.fsf),
            _ => {}
        }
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
