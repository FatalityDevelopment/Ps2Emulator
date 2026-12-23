//! A core's reverb: echoes and all-pass filters over a ring in sound RAM,
//! run at half the output rate, left and right in turn.
//!
//! The formula and the filter between the two rates are the ones nocash
//! documents for the PlayStation's SPU, which the SPU2 kept.

use crate::{ADDRESS_MASK, Watch, clamp16, core_base, pair, register};

/// Registers, from a core's base.
mod reg {
    /// The ring's first word.
    pub(crate) const START: u16 = 0x2e0;
    /// The high half of the ring's last word; the low one is all ones.
    pub(crate) const END: u16 = 0x33c;
    /// Distances the all-pass filters look back.
    pub(crate) const APF_BACK: [u16; 2] = [0x2e4, 0x2e8];
    // Left, then right four bytes on.
    pub(crate) const SAME_TO: u16 = 0x2ec;
    pub(crate) const COMB: [u16; 4] = [0x2f4, 0x2fc, 0x314, 0x31c];
    pub(crate) const SAME_FROM: u16 = 0x304;
    pub(crate) const CROSS_TO: u16 = 0x30c;
    pub(crate) const CROSS_FROM: u16 = 0x324;
    pub(crate) const APF_TO: [u16; 2] = [0x32c, 0x334];
}

/// Volumes, from the core's shared registers.
mod vol {
    pub(crate) const REFLECT: u16 = 0x774;
    pub(crate) const COMB: [u16; 4] = [0x776, 0x778, 0x77a, 0x77c];
    pub(crate) const WALL: u16 = 0x77e;
    pub(crate) const APF: [u16; 2] = [0x780, 0x782];
    pub(crate) const INPUT: [u16; 2] = [0x784, 0x786];
}

/// The half-rate filter: the weights beside its middle one, nearest first,
/// two samples apart (those between are zero).
const TAPS: [i32; 10] = [0x2806, -0xb90, 0x534, -0x268, 0x10a, -0x67, 0x23, -0xa, 2, -1];
const MIDDLE: i32 = 0x4000;
/// Samples the filter looks back.
const REACH: usize = 39;

/// The last samples of one side, kept twice so that any [`REACH`] of them
/// are in one piece.
type History = [i16; 128];

fn store(history: &mut History, at: usize, value: i32) {
    history[at] = value as i16;
    history[at + 64] = value as i16;
}

/// The filter over the last [`REACH`] samples, the newest at `newest`
/// (below 64).
fn filter(history: &History, newest: usize) -> i32 {
    let window = &history[newest + 65 - REACH..][..REACH];
    let centre = REACH / 2;
    let beside: i32 = TAPS
        .iter()
        .enumerate()
        .map(|(k, tap)| {
            let pair = [window[centre - 1 - 2 * k], window[centre + 1 + 2 * k]];
            tap * (i32::from(pair[0]) + i32::from(pair[1]))
        })
        .sum();
    beside + MIDDLE * i32::from(window[centre])
}

/// A core's reverb state besides its ring.
#[derive(Debug, Clone)]
pub(crate) struct Reverb {
    /// Samples since power on; the ring moves every other one.
    clock: u32,
    input: [History; 2],
    output: [History; 2],
}

ps2_state::fields!(Reverb { clock, input, output });

impl Reverb {
    pub(crate) fn new() -> Self {
        Self { clock: 0, input: [[0; 128]; 2], output: [[0; 128]; 2] }
    }

    /// Sends `input` through `core`'s reverb and returns the echo. Without
    /// `writes` (effects off) the ring is read but left as it is. `heard`
    /// is false when nobody listens and nothing is written, which skips it.
    pub(crate) fn sample(
        &mut self,
        regs: &[u16; 0x400],
        ram: &mut [u16],
        core: usize,
        input: [i32; 2],
        (writes, heard): (bool, bool),
        watch: &mut Watch,
    ) -> [i32; 2] {
        let clock = self.clock;
        self.clock = clock.wrapping_add(1);
        let newest = clock as usize % 64;
        for (history, value) in self.input.iter_mut().zip(input) {
            store(history, newest, clamp16(value));
        }
        self.output.iter_mut().for_each(|history| store(history, newest, 0));
        let base = core_base(core);
        let start = pair(regs, base + reg::START);
        let end = (u32::from(register(regs, base + reg::END)) << 16 | 0xffff) & ADDRESS_MASK;
        if start >= end || !(writes || heard) {
            return [0; 2];
        }

        let side = clock as usize & 1;
        let length = end - start + 1;
        let turn = (clock >> 1) % length;
        let at = |offset: u32| {
            // Offsets before the ring's start wrap round to its end.
            let back = offset & 0x8000_0000 != 0;
            let offset = if back { length - offset.wrapping_neg() % length } else { offset };
            let within = turn + offset;
            // Settings that fit the ring need no division.
            let within = if within >= length { within - length } else { within };
            (start + if within >= length { within % length } else { within }) & ADDRESS_MASK
        };
        let address = |offset: u16, side: usize| pair(regs, base + offset + 4 * side as u16);
        let volume = |offset: u16| {
            i32::from(register(regs, offset + if core == 0 { 0 } else { crate::reg::SHARED_CORE1 })
                as i16)
        };
        let times = |a: i32, b: i32| ((i64::from(a) * i64::from(b)) >> 15) as i32;
        let mut read = |at: u32| {
            if writes {
                watch.touch(at);
            }
            i32::from(ram[at as usize] as i16)
        };

        let dry = clamp16(filter(&self.input[side], newest) >> 15);
        let dry = times(volume(vol::INPUT[side]), dry);
        // A reflection off the same wall and one off the wall across.
        let (reflect, wall) = (volume(vol::REFLECT), volume(vol::WALL));
        let mut reflection = |to: u32, from: u32| {
            let before = read(at(to.wrapping_sub(1)));
            let heard = dry + times(wall, read(at(from))) - before;
            (at(to), before + times(reflect, heard))
        };
        let same = reflection(address(reg::SAME_TO, side), address(reg::SAME_FROM, side));
        let cross = reflection(address(reg::CROSS_TO, side), address(reg::CROSS_FROM, side ^ 1));
        let mut out: i32 = reg::COMB
            .iter()
            .zip(vol::COMB)
            .map(|(&from, level)| times(volume(level), read(at(address(from, side)))))
            .sum();
        let mut writes_to = [same, cross, (0, 0), (0, 0)];
        for k in 0..2 {
            let to = address(reg::APF_TO[k], side);
            let from = pair(regs, base + reg::APF_BACK[k]);
            let level = volume(vol::APF[k]);
            let old = read(at(to.wrapping_sub(from)));
            let new = out - times(level, old);
            out = old + times(level, new);
            writes_to[2 + k] = (at(to), new);
        }
        if writes {
            for (at, value) in writes_to {
                watch.touch(at);
                ram[at as usize] = clamp16(value) as u16;
            }
        }
        store(&mut self.output[side], newest, clamp16(out));
        // Each side has a sample every other time: twice the level.
        [0, 1].map(|side: usize| clamp16(filter(&self.output[side], newest) >> 14))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_keeps_low_notes_and_drops_the_highest() {
        assert!((filter(&[0x4000; 128], 5) >> 15) >= 0x3f00);
        let mut highest = [0; 128];
        highest.iter_mut().enumerate().for_each(|(k, s)| *s = [0x4000, -0x4000][k % 2]);
        assert!((filter(&highest, 5) >> 15).abs() < 0x100);
    }
}
