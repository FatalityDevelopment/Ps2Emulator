//! One of a core's 24 voices: it reads ADPCM blocks from sound RAM, plays
//! them at its pitch and shapes them with its envelope and volumes.

use crate::{
    ADDRESS_MASK, Watch,
    gauss::interpolate,
    ramp::{Envelope, Phase, Volume},
};

/// Words of an ADPCM block: a header and 28 samples of 4 bits.
const BLOCK_WORDS: u32 = 8;
/// Decoded samples kept for playing.
const BUFFER: usize = 32;
/// With this many samples waiting no more are decoded.
const ENOUGH: i32 = 12;
/// The fastest pitch: just under four samples each output sample
/// (`0x1000` is one).
const MAX_PITCH: u32 = 0x3fff;

/// The flags in a block's header.
mod flag {
    /// The last block: go to the loop start.
    pub(crate) const END: u16 = 1 << 8;
    /// With `END`: keep playing.
    pub(crate) const REPEAT: u16 = 1 << 9;
    /// The loop starts at this block.
    pub(crate) const START: u16 = 1 << 10;
}

/// The weights of the two samples before, by the header's filter number.
const FILTERS: [[i32; 2]; 16] = {
    let mut filters = [[0; 2]; 16];
    filters[1] = [60, 0];
    filters[2] = [115, -52];
    filters[3] = [98, -55];
    filters[4] = [122, -60];
    filters
};

/// The registers a voice plays by.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub(crate) volume: [u16; 2],
    pub(crate) pitch: u16,
    pub(crate) adsr: [u16; 2],
    /// The voice before, when it bends this one's pitch.
    pub(crate) modulator: Option<i32>,
    /// The core's noise, when the voice plays that.
    pub(crate) noise: Option<i32>,
}

/// A voice's state.
#[derive(Debug, Clone)]
pub(crate) struct Voice {
    pub(crate) volume: [Volume; 2],
    pub(crate) envelope: Envelope,
    /// The word read next (`NAX`).
    pub(crate) next: u32,
    /// Where a finished sound goes on (`LSA`).
    pub(crate) loop_start: u32,
    /// `LSA` was written since the key went down: blocks do not move it.
    pub(crate) loop_fixed: bool,
    /// The output before volumes, for the voice after.
    pub(crate) output: i32,
    /// Position after `read`, in 1/4096 of a sample.
    fraction: u32,
    read: u32,
    written: u32,
    buffer: [i16; BUFFER],
    /// The block being read, decoded.
    block: [i16; 28],
    decoded: bool,
}

ps2_state::fields!(Voice {
    volume,
    envelope,
    next,
    loop_start,
    loop_fixed,
    output,
    fraction,
    read,
    written,
    buffer,
    block,
    decoded,
});

impl Voice {
    pub(crate) fn new() -> Self {
        Self {
            volume: Default::default(),
            envelope: Envelope::default(),
            next: 0x2801,
            loop_start: 0x2800,
            loop_fixed: false,
            output: 0,
            fraction: 0,
            read: 0,
            written: 0,
            buffer: [0; BUFFER],
            block: [0; 28],
            decoded: false,
        }
    }

    /// The key goes down: play from `start`.
    pub(crate) fn key_on(&mut self, start: u32) {
        self.envelope.attack();
        self.go_to(start);
        self.loop_fixed = false;
        (self.fraction, self.read, self.written) = (0, 0, 0);
        self.buffer = [0; BUFFER];
        self.block = [0; 28];
    }

    /// Reads on at the block that holds `address`.
    pub(crate) fn go_to(&mut self, address: u32) {
        self.next = (address & ADDRESS_MASK & !(BLOCK_WORDS - 1)) | 1;
        self.decoded = false;
    }

    /// Plays one sample: left and right, before the core's mixer. `ended`
    /// is set when the voice passes its last block.
    #[inline]
    pub(crate) fn sample(
        &mut self,
        settings: &Settings,
        ram: &[u16],
        watch: &mut Watch,
        ended: &mut bool,
    ) -> [i32; 2] {
        self.volume[0].advance(settings.volume[0]);
        self.volume[1].advance(settings.volume[1]);
        self.read_on(ram, watch, ended);

        let mut out = [0; 2];
        self.output = 0;
        if self.envelope.phase != Phase::Stopped {
            let value = settings.noise.unwrap_or_else(|| {
                let at = |k: u32| self.buffer[(self.read + k) as usize % BUFFER];
                interpolate([at(0), at(1), at(2), at(3)], (self.fraction >> 4) as usize)
            });
            self.envelope.advance(settings.adsr[0], settings.adsr[1]);
            self.output = (value * self.envelope.level) >> 15;
            out = [0, 1].map(|side: usize| (self.output * self.volume[side].level) >> 15);
        }

        self.step(settings.pitch, settings.modulator);
        out
    }

    /// Moves a stopped voice on by one sample. It is silent, but reads on,
    /// which can hit `IRQA`. Its block's header is only looked at with each
    /// word it reads.
    #[inline]
    pub(crate) fn idle(
        &mut self,
        pitch: u16,
        modulator: Option<i32>,
        ram: &[u16],
        watch: &mut Watch,
        ended: &mut bool,
    ) {
        self.output = 0;
        if !self.has_enough() {
            self.read_on(ram, watch, ended);
        }
        self.step(pitch, modulator);
    }

    /// Moves on by the pitch.
    #[inline]
    fn step(&mut self, pitch: u16, modulator: Option<i32>) {
        let mut pitch = u32::from(pitch);
        if let Some(modulator) = modulator {
            pitch = (pitch * (0x8000 + modulator) as u32) >> 15;
        }
        self.fraction += pitch.min(MAX_PITCH);
        self.read = self.read.wrapping_add(self.fraction >> 12);
        self.fraction &= 0xfff;
    }

    #[inline]
    fn has_enough(&self) -> bool {
        self.written.wrapping_sub(self.read) as i32 > ENOUGH
    }

    /// Reads the block's header and, unless enough samples wait, the next
    /// word of four.
    #[inline]
    fn read_on(&mut self, ram: &[u16], watch: &mut Watch, ended: &mut bool) {
        let start = self.next & !(BLOCK_WORDS - 1);
        watch.touch(start);
        let header = ram[(start & ADDRESS_MASK) as usize];
        if header & flag::START != 0 && !self.loop_fixed {
            self.loop_start = start;
        }
        if self.has_enough() {
            return;
        }
        if self.envelope.phase != Phase::Stopped {
            if !self.decoded {
                self.decode(ram, start);
            }
            let from = ((self.next - start).max(1) as usize - 1) * 4;
            for k in 0..4 {
                self.buffer[(self.written as usize + k) % BUFFER] = self.block[from + k];
            }
        }
        self.written = self.written.wrapping_add(4);
        watch.touch(self.next);
        self.next = (self.next + 1) & ADDRESS_MASK;
        if self.next % BLOCK_WORDS == 0 {
            if header & flag::END != 0 {
                *ended = true;
                self.next = self.loop_start;
                if header & flag::REPEAT == 0 {
                    self.envelope.stop();
                }
            }
            watch.touch(self.next);
            self.go_to(self.next);
        }
    }

    /// Decodes the block at `start`. Its samples follow on from the last
    /// two of the block before.
    fn decode(&mut self, ram: &[u16], start: u32) {
        let words = &ram[start as usize..][..BLOCK_WORDS as usize];
        let shift = match words[0] & 0xf {
            13.. => 9,
            shift => shift,
        };
        let weights = FILTERS[usize::from(words[0] >> 4) & 0xf];
        let [mut before, mut last] = [self.block[26], self.block[27]].map(i32::from);
        for (k, sample) in self.block.iter_mut().enumerate() {
            let bits = words[1 + k / 4] >> (4 * (k % 4));
            let value = i32::from((bits << 12) as i16) >> shift;
            let value = value + ((weights[0] * last + weights[1] * before + 32) >> 6);
            *sample = value.clamp(-0x8000, 0x7fff) as i16;
            (before, last) = (last, i32::from(*sample));
        }
        self.decoded = true;
    }
}
