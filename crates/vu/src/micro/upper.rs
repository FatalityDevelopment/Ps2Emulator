//! Upper (FMAC) operations.

use super::{UpperResult, Vu, f, field_mask};
use crate::float::{self, FieldFlags};

/// The arithmetic of an FMAC operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arith {
    Add,
    Sub,
    Mul,
    /// `ACC + fs × ft`.
    Madd,
    /// `ACC - fs × ft`.
    Msub,
    Max,
    Min,
}

/// The second operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operand {
    Vector,
    /// One field of `ft` broadcast.
    Broadcast(usize),
    Q,
    I,
}

impl Vu {
    /// Executes an upper operation, returning its uncommitted result.
    pub(super) fn upper(&self, op: u32) -> UpperResult {
        let function = op & 0x3f;
        let bc = Operand::Broadcast((op & 3) as usize);
        let fd = ((op >> 6) & 0x1f) as usize;
        let ft = ((op >> 16) & 0x1f) as usize;
        let to_fd = |arith, operand| self.arith(op, arith, operand, Some(fd));
        if function < 0x3c {
            return match function {
                0x00..=0x03 => to_fd(Arith::Add, bc),
                0x04..=0x07 => to_fd(Arith::Sub, bc),
                0x08..=0x0b => to_fd(Arith::Madd, bc),
                0x0c..=0x0f => to_fd(Arith::Msub, bc),
                0x10..=0x13 => to_fd(Arith::Max, bc),
                0x14..=0x17 => to_fd(Arith::Min, bc),
                0x18..=0x1b => to_fd(Arith::Mul, bc),
                0x1c => to_fd(Arith::Mul, Operand::Q),
                0x1d => to_fd(Arith::Max, Operand::I),
                0x1e => to_fd(Arith::Mul, Operand::I),
                0x1f => to_fd(Arith::Min, Operand::I),
                0x20 => to_fd(Arith::Add, Operand::Q),
                0x21 => to_fd(Arith::Madd, Operand::Q),
                0x22 => to_fd(Arith::Add, Operand::I),
                0x23 => to_fd(Arith::Madd, Operand::I),
                0x24 => to_fd(Arith::Sub, Operand::Q),
                0x25 => to_fd(Arith::Msub, Operand::Q),
                0x26 => to_fd(Arith::Sub, Operand::I),
                0x27 => to_fd(Arith::Msub, Operand::I),
                0x28 => to_fd(Arith::Add, Operand::Vector),
                0x29 => to_fd(Arith::Madd, Operand::Vector),
                0x2a => to_fd(Arith::Mul, Operand::Vector),
                0x2b => to_fd(Arith::Max, Operand::Vector),
                0x2c => to_fd(Arith::Sub, Operand::Vector),
                0x2d => to_fd(Arith::Msub, Operand::Vector),
                0x2e => self.outer_product(op, Some(fd)),
                0x2f => to_fd(Arith::Min, Operand::Vector),
                _ => UpperResult::default(),
            };
        }
        let to_acc = |arith, operand| self.arith(op, arith, operand, None);
        let convert = |convert: fn(u32, u32) -> u32, fraction: u32| {
            let fs = self.vf[((op >> 11) & 0x1f) as usize];
            UpperResult {
                vf: Some((ft, field_mask(op), fs.map(|bits| convert(bits, fraction)))),
                ..UpperResult::default()
            }
        };
        match ((op >> 4) & 0x7c) | (op & 3) {
            0x00..=0x03 => to_acc(Arith::Add, bc),
            0x04..=0x07 => to_acc(Arith::Sub, bc),
            0x08..=0x0b => to_acc(Arith::Madd, bc),
            0x0c..=0x0f => to_acc(Arith::Msub, bc),
            0x10 => convert(float::from_fixed, 0),
            0x11 => convert(float::from_fixed, 4),
            0x12 => convert(float::from_fixed, 12),
            0x13 => convert(float::from_fixed, 15),
            0x14 => convert(float::to_fixed, 0),
            0x15 => convert(float::to_fixed, 4),
            0x16 => convert(float::to_fixed, 12),
            0x17 => convert(float::to_fixed, 15),
            0x18..=0x1b => to_acc(Arith::Mul, bc),
            0x1c => to_acc(Arith::Mul, Operand::Q),
            0x1d => convert(|bits, _| bits & 0x7fff_ffff, 0),
            0x1e => to_acc(Arith::Mul, Operand::I),
            0x1f => self.clip(op),
            0x20 => to_acc(Arith::Add, Operand::Q),
            0x21 => to_acc(Arith::Madd, Operand::Q),
            0x22 => to_acc(Arith::Add, Operand::I),
            0x23 => to_acc(Arith::Madd, Operand::I),
            0x24 => to_acc(Arith::Sub, Operand::Q),
            0x25 => to_acc(Arith::Msub, Operand::Q),
            0x26 => to_acc(Arith::Sub, Operand::I),
            0x27 => to_acc(Arith::Msub, Operand::I),
            0x28 => to_acc(Arith::Add, Operand::Vector),
            0x29 => to_acc(Arith::Madd, Operand::Vector),
            0x2a => to_acc(Arith::Mul, Operand::Vector),
            0x2c => to_acc(Arith::Sub, Operand::Vector),
            0x2d => to_acc(Arith::Msub, Operand::Vector),
            0x2e => self.outer_product(op, None),
            // 0x2f is NOP; the rest are undefined and do nothing.
            _ => UpperResult::default(),
        }
    }

    /// FMAC arithmetic into `fd` (or the accumulator when `None`).
    fn arith(&self, op: u32, arith: Arith, operand: Operand, fd: Option<usize>) -> UpperResult {
        let mask = field_mask(op);
        let fs = self.vf[((op >> 11) & 0x1f) as usize];
        let ft = self.vf[((op >> 16) & 0x1f) as usize];
        let second = match operand {
            Operand::Vector => ft,
            Operand::Broadcast(field) => [ft[field]; 4],
            Operand::Q => [self.q; 4],
            Operand::I => [self.i; 4],
        };
        let mut value = [0; 4];
        let mut mac = 0;
        for (k, slot) in value.iter_mut().enumerate() {
            if mask & (8 >> k) == 0 {
                continue;
            }
            let (a, b) = (fs[k], second[k]);
            let exact = match arith {
                Arith::Max | Arith::Min => {
                    let a_wins =
                        (float::as_ordered(a) > float::as_ordered(b)) == (arith == Arith::Max);
                    *slot = if a_wins { a } else { b };
                    continue;
                }
                Arith::Add => f(a) + f(b),
                Arith::Sub => f(a) - f(b),
                Arith::Mul => f(a) * f(b),
                Arith::Madd => f(self.acc[k]) + f(a) * f(b),
                Arith::Msub => f(self.acc[k]) - f(a) * f(b),
            };
            let (bits, flags) = float::result(exact);
            *slot = bits;
            mac |= mac_bits(flags, k);
        }
        let flags = !matches!(arith, Arith::Max | Arith::Min);
        let mac = flags.then_some(mac);
        match fd {
            Some(fd) => UpperResult { vf: Some((fd, mask, value)), mac, ..UpperResult::default() },
            None => UpperResult { acc: Some((mask, value)), mac, ..UpperResult::default() },
        }
    }

    /// `OPMULA` (`ACC.xyz = fs.yzx × ft.zxy`) and `OPMSUB`
    /// (`fd.xyz = ACC.xyz - fs.yzx × ft.zxy`): the cross product pair.
    fn outer_product(&self, op: u32, fd: Option<usize>) -> UpperResult {
        let fs = self.vf[((op >> 11) & 0x1f) as usize];
        let ft = self.vf[((op >> 16) & 0x1f) as usize];
        let (a, b) = ([1, 2, 0], [2, 0, 1]);
        let mut value = [0; 4];
        let mut mac = 0;
        for k in 0..3 {
            let product = f(fs[a[k]]) * f(ft[b[k]]);
            let exact = if fd.is_some() { f(self.acc[k]) - product } else { product };
            let (bits, flags) = float::result(exact);
            value[k] = bits;
            mac |= mac_bits(flags, k);
        }
        let mask = 0b1110;
        match fd {
            Some(fd) => UpperResult {
                vf: Some((fd, mask, value)),
                mac: Some(mac),
                ..UpperResult::default()
            },
            None => {
                UpperResult { acc: Some((mask, value)), mac: Some(mac), ..UpperResult::default() }
            }
        }
    }

    /// `CLIP`: judges fs.xyz against ±|ft.w|, shifting six new bits into
    /// the clip flags (+x, -x, +y, -y, +z, -z). The new judgement joins
    /// the latest ones, including those still in the pipeline.
    ///
    /// Like PCSX2 this compares the bit patterns as sign-magnitude
    /// integers, with a denormal `w` counting as the largest denormal.
    fn clip(&self, op: u32) -> UpperResult {
        let fs = self.vf[((op >> 11) & 0x1f) as usize];
        let w = self.vf[((op >> 16) & 0x1f) as usize][3];
        let limit = if w & 0x7f80_0000 != 0 { (w & 0x7fff_ffff) as i32 } else { 0x007f_ffff };
        let mut judgement = 0;
        for (k, &bits) in fs.iter().take(3).enumerate() {
            let above = bits as i32 > limit;
            let below = (bits ^ 0x8000_0000) as i32 > limit;
            judgement |= (u32::from(above) | (u32::from(below) << 1)) << (2 * k);
        }
        let clip = ((self.pipeline.pending.clip << 6) | judgement) & 0xff_ffff;
        UpperResult { clip: Some(clip), ..UpperResult::default() }
    }
}

/// MAC flag bits for field `k` (x = 0 maps to bit 3 of each group).
fn mac_bits(flags: FieldFlags, k: usize) -> u16 {
    let bit = 3 - k;
    (u16::from(flags.zero) << bit)
        | (u16::from(flags.sign) << (4 + bit))
        | (u16::from(flags.underflow) << (8 + bit))
        | (u16::from(flags.overflow) << (12 + bit))
}
