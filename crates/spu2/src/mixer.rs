//! The sound itself: each output sample runs both cores' voices, noise,
//! input buffers and reverb, and mixes them.
//!
//! Core 0's output goes into core 1, whose output is what is heard. Like
//! the hardware, the mixer writes what it mixes into the first pages of
//! sound RAM and reads auto-DMA data from the ones after.

use std::collections::VecDeque;

use crate::{
    ADDRESS_MASK, ADMA_BLOCK, ADMA_BUFFER, IOP_CYCLES_PER_SAMPLE, Spu2, Watch, attr, clamp16,
    core_base, pair,
    ramp::{Phase, Volume},
    reg, register,
    reverb::Reverb,
    voice::{Settings, Voice},
};

/// Voices of a core.
pub(crate) const VOICES: usize = 24;
/// Samples of the mixer's buffers in sound RAM.
const BUFFER: u32 = 0x200;
/// Output kept for [`Spu2::take_output`] at most, in values: a second.
const MAX_OUTPUT: usize = 2 * 48_000;

/// `MMIX` bits: what goes into a core's output ("dry") and into its reverb
/// ("wet"). Left; right is one bit down.
mod mmix {
    pub(crate) const WET_EXTERNAL: u32 = 1;
    pub(crate) const DRY_EXTERNAL: u32 = 3;
    pub(crate) const WET_INPUT: u32 = 5;
    pub(crate) const DRY_INPUT: u32 = 7;
    pub(crate) const WET_VOICES: u32 = 9;
    pub(crate) const DRY_VOICES: u32 = 11;
}

/// One core's sound state.
#[derive(Debug, Clone)]
pub(crate) struct Core {
    pub(crate) voices: [Voice; VOICES],
    pub(crate) master: [Volume; 2],
    /// Voices whose key goes down or up at the next sample.
    pub(crate) key_on: u32,
    pub(crate) key_off: u32,
    /// `ENDX`: voices that passed their last block.
    pub(crate) ended: u32,
    /// Auto-DMA data waiting for a free half of the input buffer.
    pub(crate) input: VecDeque<u16>,
    /// A half of the input buffer is free and nothing has filled it.
    pub(crate) input_wanted: bool,
    noise: u16,
    noise_timer: i32,
    reverb: Reverb,
}

ps2_state::fields!(Core {
    voices,
    master,
    key_on,
    key_off,
    ended,
    input,
    input_wanted,
    noise,
    noise_timer,
    reverb,
});

impl Default for Core {
    fn default() -> Self {
        Self {
            voices: std::array::from_fn(|_| Voice::new()),
            master: Default::default(),
            key_on: 0,
            key_off: 0,
            ended: 0,
            input: VecDeque::new(),
            input_wanted: true,
            noise: 0,
            noise_timer: 0,
            reverb: Reverb::new(),
        }
    }
}

impl Core {
    /// Moves the noise on by one sample at the rate in `ATTR`.
    fn advance_noise(&mut self, attributes: u16) {
        let rate = i32::from(attributes >> 8) & 0x3f;
        self.noise_timer -= 4 + (rate & 3);
        if self.noise_timer < 0 {
            let bit = |at: u16| self.noise >> at;
            let next = (bit(15) ^ bit(12) ^ bit(11) ^ bit(10) ^ 1) & 1;
            self.noise = self.noise << 1 | next;
            for _ in 0..2 {
                if self.noise_timer < 0 {
                    self.noise_timer += 0x2_0000 >> (rate >> 2);
                }
            }
        }
    }
}

/// The mixer's state.
#[derive(Debug, Clone, Default)]
pub(crate) struct Mixer {
    pub(crate) cores: [Core; 2],
    /// Where the mixer is in its buffers, `0..BUFFER`.
    pub(crate) position: u32,
    /// IOP cycles since the last sample.
    cycles: u64,
    /// What was played since the last [`Spu2::take_output`]: left, right,
    /// left... Only kept while somebody listens; not part of a save state.
    output: Option<Vec<i16>>,
}

ps2_state::fields!(Mixer { cores, position, cycles });

impl Mixer {
    /// Whether somebody takes the output.
    pub(crate) fn listening(&self) -> bool {
        self.output.is_some()
    }
}

/// Adds what `bits` of `MMIX` let through, left at bit `at`.
fn add_gated(sum: &mut [i32; 2], value: [i32; 2], bits: u16, at: u32) {
    for side in 0..2 {
        if bits >> (at - side as u32) & 1 != 0 {
            sum[side] += value[side];
        }
    }
}

fn scaled(value: [i32; 2], volume: [i32; 2]) -> [i32; 2] {
    [0, 1].map(|side: usize| (value[side] * volume[side]) >> 15)
}

impl Spu2 {
    /// Runs the SPU2 for `iop_cycles`: a sample each
    /// [`IOP_CYCLES_PER_SAMPLE`]. It can raise the interrupt
    /// ([`Spu2::take_interrupt`]); returns whether it made a sample.
    #[inline]
    pub fn run(&mut self, iop_cycles: u64) -> bool {
        self.mixer.cycles += iop_cycles;
        if self.mixer.cycles < IOP_CYCLES_PER_SAMPLE {
            return false;
        }
        while self.mixer.cycles >= IOP_CYCLES_PER_SAMPLE {
            self.mixer.cycles -= IOP_CYCLES_PER_SAMPLE;
            self.sample();
        }
        true
    }

    /// Starts or stops keeping what is played for [`Spu2::take_output`].
    pub fn listen(&mut self, on: bool) {
        if on != self.mixer.output.is_some() {
            self.mixer.output = on.then(Vec::new);
        }
    }

    /// What was played since the last call, as 48 kHz stereo (left, right,
    /// left...): the last second of it at most, and nothing unless
    /// [`Spu2::listen`] is on.
    pub fn take_output(&mut self) -> Vec<i16> {
        self.mixer.output.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Samples until the mixer leaves the half of its buffers it is in.
    pub(crate) fn samples_left_in_half(&self) -> u64 {
        u64::from(0x100 - self.mixer.position % 0x100)
    }

    /// Fills the free half of `core`'s input buffer with the next auto-DMA
    /// block, if there is one.
    pub(crate) fn fill_input(&mut self, core: usize) {
        let state = &mut self.mixer.cores[core];
        state.input_wanted = state.input.is_empty();
        if state.input_wanted {
            return;
        }
        let buffer = ADMA_BUFFER + 0x400 * core as u32 + 0x100 * self.adma_half[core];
        for side in [0, 0x200] {
            for k in 0..ADMA_BLOCK as u32 / 2 {
                let word = state.input.pop_front().unwrap_or(0);
                self.sound_ram[(buffer + side + k) as usize] = word;
            }
        }
    }

    /// Makes one sample.
    fn sample(&mut self) {
        let mut watch = Watch::new([0, 1].map(|core| {
            let listening = self.get(core_base(core) + reg::ATTR) & attr::IRQ_ENABLE != 0;
            let flagged = self.get(reg::IRQINFO) & (4 << core) != 0;
            (listening && !flagged).then(|| self.irqa(core))
        }));
        let nothing = self.mix(0, [0; 2], &mut watch);
        let position = self.mixer.position;
        for (side, page) in [0x800, 0xa00].into_iter().enumerate() {
            self.put(page + position, nothing[side], &mut watch);
        }
        let external = [0, 1].map(|side| {
            let register = reg::EXTERNAL_VOLUME + reg::SHARED_CORE1 + 2 * side;
            i32::from(self.get(register) as i16)
        });
        let out = self.mix(1, scaled(nothing, external), &mut watch);

        if let Some(output) = &mut self.mixer.output {
            if output.len() >= MAX_OUTPUT {
                output.drain(..MAX_OUTPUT / 2);
            }
            output.extend(out.map(|value| value as i16));
        }
        self.mixer.position = (position + 1) % BUFFER;
        if self.mixer.position % 0x100 == 0 {
            let playing = self.mixer.position / 0x100;
            for core in 0..2 {
                self.adma_half[core] = playing ^ 1;
                self.fill_input(core);
            }
        }
        for (core, hit) in watch.hit.into_iter().enumerate() {
            if hit {
                self.raise_irq(core);
            }
        }
    }

    /// Stores a value the mixer writes.
    fn put(&mut self, address: u32, value: i32, watch: &mut Watch) {
        watch.touch(address);
        self.sound_ram[address as usize] = value as u16;
    }

    /// `core`'s output, after its master volume, with `external` mixed in.
    fn mix(&mut self, core: usize, external: [i32; 2], watch: &mut Watch) -> [i32; 2] {
        let position = self.mixer.position;
        let base = core_base(core);
        let shared = if core == 0 { 0 } else { reg::SHARED_CORE1 };
        let regs = &self.regs;
        let volumes = |offset: u16| {
            [0, 2].map(|side| i32::from(register(regs, offset + shared + side) as i16))
        };
        let state = &mut self.mixer.cores[core];

        let key_off = std::mem::take(&mut state.key_off);
        let key_on = std::mem::take(&mut state.key_on);
        state.ended &= !key_on;

        // The voices.
        let bits = |offset: u16| {
            u32::from(register(regs, base + offset))
                | u32::from(register(regs, base + offset + 2)) << 16
        };
        let (modulated, noisy) = (bits(reg::PMON) & !1, bits(reg::NON));
        let to_dry = [bits(reg::VMIXL), bits(reg::VMIXR)];
        let to_wet = [bits(reg::VMIXEL), bits(reg::VMIXER)];
        let (mut dry, mut wet) = ([0; 2], [0; 2]);
        let mut before = 0;
        let mut ended = 0;
        for (n, voice) in state.voices.iter_mut().enumerate() {
            let bit = 1 << n;
            if key_off & bit != 0 {
                voice.envelope.release();
            }
            if key_on & bit != 0 {
                voice.key_on(pair(regs, base + reg::SSA + 12 * n as u16));
            }
            let at = base + 16 * n as u16;
            let modulator = (modulated & bit != 0).then_some(before);
            let mut end = false;
            if voice.envelope.phase == Phase::Stopped {
                for (side, volume) in voice.volume.iter_mut().enumerate() {
                    volume.advance(register(regs, at + 2 * side as u16));
                }
                let pitch = register(regs, at + 4);
                voice.idle(pitch, modulator, &self.sound_ram, watch, &mut end);
                ended |= u32::from(end) << n;
                before = 0;
                continue;
            }
            let settings = Settings {
                volume: [register(regs, at), register(regs, at + 2)],
                pitch: register(regs, at + 4),
                adsr: [register(regs, at + 6), register(regs, at + 8)],
                modulator,
                noise: (noisy & bit != 0).then_some(i32::from(state.noise as i16)),
            };
            let out = voice.sample(&settings, &self.sound_ram, watch, &mut end);
            ended |= u32::from(end) << n;
            before = voice.output;
            for side in 0..2 {
                dry[side] += if to_dry[side] & bit != 0 { out[side] } else { 0 };
                wet[side] += if to_wet[side] & bit != 0 { out[side] } else { 0 };
            }
        }
        state.ended |= ended;

        let attributes = register(regs, base + reg::ATTR);
        state.advance_noise(attributes);
        let mut master = [0; 2];
        for (side, volume) in state.master.iter_mut().enumerate() {
            volume.advance(register(regs, reg::MASTER_VOLUME + shared + 2 * side as u16));
            master[side] = volume.level;
        }

        // What auto-DMA brought.
        let input_at = ADMA_BUFFER + 0x400 * core as u32 + position;
        watch.touch(input_at);
        watch.touch(input_at + 0x200);
        let input =
            [0, 0x200].map(|side| i32::from(self.sound_ram[(input_at + side) as usize] as i16));
        let input = scaled(input, volumes(reg::INPUT_VOLUME));

        // The mixer's copies in sound RAM.
        let (dry, wet) = (dry.map(clamp16), wet.map(clamp16));
        let solo = [1, 3].map(|n: usize| state.voices[n].output);
        let pages = 0x400 + 0x800 * core as u32;
        let copies = 0x1000 + 0x800 * core as u32;
        for (page, value) in [
            (pages, solo[0]),
            (pages + 0x200, solo[1]),
            (copies, dry[0]),
            (copies + 0x200, dry[1]),
            (copies + 0x400, wet[0]),
            (copies + 0x600, wet[1]),
        ] {
            watch.touch(page + position);
            self.sound_ram[(page + position) as usize] = value as u16;
        }

        let gates = register(regs, base + reg::MMIX);
        let mut out = [0; 2];
        add_gated(&mut out, dry, gates, mmix::DRY_VOICES);
        add_gated(&mut out, input, gates, mmix::DRY_INPUT);
        let mut send = [0; 2];
        add_gated(&mut send, wet, gates, mmix::WET_VOICES);
        add_gated(&mut send, input, gates, mmix::WET_INPUT);
        if core == 1 {
            add_gated(&mut out, external, gates, mmix::DRY_EXTERNAL);
            add_gated(&mut send, external, gates, mmix::WET_EXTERNAL);
        }

        let effects = attributes & attr::EFFECTS != 0;
        let level = volumes(reg::EFFECT_VOLUME);
        let echo = state.reverb.sample(
            regs,
            &mut self.sound_ram,
            core,
            send,
            (effects, level != [0; 2]),
            watch,
        );
        let echo = scaled(echo, level);
        scaled([0, 1].map(|side: usize| clamp16(out[side] + echo[side])), master)
    }

    /// Registers that show what the mixer is doing, instead of what was
    /// written to them.
    pub(crate) fn live(&self, offset: u16) -> Option<u16> {
        if offset >= reg::SHARED {
            let (core, local) = match offset - reg::SHARED {
                local @ 0..0x28 => (0, local + reg::SHARED),
                local @ 0x28..0x50 => (1, local - reg::SHARED_CORE1 + reg::SHARED),
                _ => return None,
            };
            let side = match local {
                reg::MASTER_NOW => 0,
                reg::MASTER_NOW_RIGHT => 1,
                _ => return None,
            };
            return Some(self.mixer.cores[core].master[side].level as u16);
        }
        let (core, local) = crate::split(offset);
        let core = &self.mixer.cores[core];
        let half = |address: u32, low: bool| if low { address } else { address >> 16 } as u16;
        match local {
            0..0x180 => {
                let voice = &core.voices[usize::from(local / 16)];
                match (local % 16) & !1 {
                    0xa => Some(voice.envelope.level as u16),
                    0xc => Some(voice.volume[0].level as u16),
                    0xe => Some(voice.volume[1].level as u16),
                    _ => None,
                }
            }
            reg::SSA..reg::SSA_END => {
                let voice = &core.voices[usize::from((local - reg::SSA) / 12)];
                let field = (local - reg::SSA) % 12;
                match field / 4 {
                    1 => Some(half(voice.loop_start, field & 2 != 0)),
                    2 => Some(half(voice.next, field & 2 != 0)),
                    _ => None,
                }
            }
            reg::ENDX | reg::ENDX_HIGH => Some(half(core.ended, local == reg::ENDX)),
            _ => None,
        }
    }

    /// Passes a register write on to the mixer.
    pub(crate) fn control(&mut self, offset: u16, value: u16) {
        if offset >= reg::SHARED {
            for (core, base) in
                [reg::MASTER_VOLUME, reg::MASTER_VOLUME + reg::SHARED_CORE1].into_iter().enumerate()
            {
                if let Some(side @ (0 | 2)) = offset.checked_sub(base) {
                    self.mixer.cores[core].master[usize::from(side / 2)].set(value);
                }
            }
            return;
        }
        let (n, local) = crate::split(offset);
        let core = &mut self.mixer.cores[n];
        let bits = |low: u16| u32::from(value) << if local == low { 0 } else { 16 };
        let joined = |old: u32, low: bool| {
            let value = u32::from(value);
            let new = if low { (old & 0xf_0000) | value } else { (old & 0xffff) | value << 16 };
            new & ADDRESS_MASK & !7
        };
        match local {
            0..0x180 => {
                let voice = &mut core.voices[usize::from(local / 16)];
                match local % 16 {
                    side @ (0 | 2) => voice.volume[usize::from(side / 2)].set(value),
                    0xa => voice.envelope.level = i32::from(value & 0x7fff),
                    _ => {}
                }
            }
            reg::SSA..reg::SSA_END => {
                let voice = &mut core.voices[usize::from((local - reg::SSA) / 12)];
                let field = (local - reg::SSA) % 12;
                match field / 4 {
                    1 => {
                        voice.loop_start = joined(voice.loop_start, field & 2 != 0);
                        voice.loop_fixed = true;
                    }
                    2 => voice.go_to(joined(voice.next, field & 2 != 0)),
                    _ => {}
                }
            }
            reg::KON | reg::KON_HIGH => core.key_on |= bits(reg::KON),
            reg::KOFF | reg::KOFF_HIGH => core.key_off |= bits(reg::KOFF),
            // Any write clears the half it goes to.
            reg::ENDX => core.ended &= !0xffff,
            reg::ENDX_HIGH => core.ended &= 0xffff,
            reg::ADMAS if value & (1 << n) == 0 => {
                // Stopped: what is left must not play on.
                core.input.clear();
                core.input_wanted = true;
                if register(&self.regs, offset) & (1 << n) != 0 {
                    let buffer = (ADMA_BUFFER + 0x400 * n as u32) as usize;
                    self.sound_ram[buffer..buffer + 0x400].fill(0);
                }
            }
            _ => {}
        }
    }

    /// A mixer for registers from a save state that had none: volumes as
    /// they were set, all voices silent.
    pub(crate) fn mixer_from_registers(&self) -> Mixer {
        let mut mixer = Mixer::default();
        for (n, core) in mixer.cores.iter_mut().enumerate() {
            let shared = if n == 0 { 0 } else { reg::SHARED_CORE1 };
            for side in 0..2 {
                core.master[side].set(self.get(reg::MASTER_VOLUME + shared + 2 * side as u16));
                for (v, voice) in core.voices.iter_mut().enumerate() {
                    let at = core_base(n) + 16 * v as u16 + 2 * side as u16;
                    voice.volume[side].set(self.get(at));
                }
            }
        }
        mixer
    }
}

#[cfg(test)]
mod tests {
    use ps2_state::{Reader, State, Writer};

    use super::*;

    /// Where the tests keep a sound.
    const SOUND: u32 = 0x5000;
    /// `ADSR1`, `ADSR2`: full volume at once and held; key off is fast.
    const ORGAN: [u16; 2] = [0x00ff, 0x1fc0];

    fn set_pair(spu2: &mut Spu2, offset: u16, address: u32) {
        spu2.write(offset, (address >> 16) as u16);
        spu2.write(offset + 2, address as u16);
    }

    /// A block of a square wave: 14 samples up, 14 down, `level` in `1..8`.
    fn square(flags: u16, level: u16) -> [u16; 8] {
        let (up, down) = (level * 0x1111, ((16 - level) & 0xf) * 0x1111);
        [flags << 8, up, up, up, (up & 0xff) | (down & 0xff00), down, down, down]
    }

    fn store(spu2: &mut Spu2, at: u32, blocks: &[[u16; 8]]) {
        set_pair(spu2, reg::TSA, at);
        for &word in blocks.iter().flatten() {
            spu2.write(reg::DATA, word);
        }
    }

    /// An SPU2 that listens, with both cores' master volumes up.
    fn started() -> Spu2 {
        let mut spu2 = Spu2::new();
        for side in [0, 2] {
            spu2.write(reg::MASTER_VOLUME + side, 0x3fff);
            spu2.write(reg::MASTER_VOLUME + reg::SHARED_CORE1 + side, 0x3fff);
        }
        spu2.listen(true);
        spu2
    }

    /// Plays the sound at [`SOUND`] on `voice` of `core`.
    fn play(spu2: &mut Spu2, core: usize, voice: u16, pitch: u16) {
        let base = core_base(core);
        let at = base + 16 * voice;
        for (offset, value) in [(0, 0x3fff), (2, 0x3fff), (4, pitch), (6, ORGAN[0]), (8, ORGAN[1])]
        {
            spu2.write(at + offset, value);
        }
        set_pair(spu2, base + reg::SSA + 12 * voice, SOUND);
        spu2.write(base + reg::KON + 2 * (voice / 16), 1 << (voice % 16));
    }

    /// The left and right channels of the next `samples`.
    fn hear(spu2: &mut Spu2, samples: u64) -> [Vec<i32>; 2] {
        spu2.take_output();
        spu2.run(samples * IOP_CYCLES_PER_SAMPLE);
        let output = spu2.take_output();
        assert_eq!(output.len() as u64, 2 * samples);
        [0, 1].map(|side| output.iter().skip(side).step_by(2).map(|&v| i32::from(v)).collect())
    }

    fn loudest(heard: &[i32]) -> i32 {
        heard.iter().map(|v| v.abs()).max().unwrap_or(0)
    }

    /// Times `heard` goes from below zero to above.
    fn waves(heard: &[i32]) -> usize {
        heard.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count()
    }

    #[test]
    fn a_looping_voice_plays_its_wave_at_its_pitch_from_either_core() {
        for core in 0..2 {
            for (pitch, expected) in [(0x1000, 100), (0x0800, 50), (0x2000, 200)] {
                let mut spu2 = started();
                store(&mut spu2, SOUND, &[square(0b111, 4)]);
                play(&mut spu2, core, 17, pitch);
                hear(&mut spu2, 100);
                let [left, right] = hear(&mut spu2, 2800);
                assert_eq!(left, right);
                assert!(
                    waves(&left).abs_diff(expected) <= 1,
                    "{core} {pitch:#x}: {}",
                    waves(&left)
                );
                // 4 << 12 at full volume, a little over at the edges.
                assert!((0x3e00..0x4800).contains(&loudest(&left)), "{:#x}", loudest(&left));
            }
        }
    }

    #[test]
    fn nothing_is_kept_unless_somebody_listens() {
        let mut spu2 = started();
        spu2.listen(false);
        assert!(spu2.run(10 * IOP_CYCLES_PER_SAMPLE));
        assert!(!spu2.run(1), "no sample is due");
        assert!(spu2.take_output().is_empty());
        spu2.listen(true);
        spu2.run(100_000 * IOP_CYCLES_PER_SAMPLE);
        assert!(spu2.take_output().len() <= MAX_OUTPUT);
    }

    #[test]
    fn a_sound_without_a_loop_ends_and_tells() {
        let mut spu2 = started();
        store(&mut spu2, SOUND, &[square(0, 4), square(0b001, 4)]);
        play(&mut spu2, 0, 2, 0x1000);
        assert!(loudest(&hear(&mut spu2, 40)[0]) > 0x3000);
        assert_eq!(spu2.read(reg::ENDX), 0);
        assert_ne!(spu2.read(2 * 16 + 0xa), 0, "ENVX while it plays");
        hear(&mut spu2, 40);
        assert_eq!(spu2.read(reg::ENDX) & 4, 4);
        assert_eq!(spu2.read(2 * 16 + 0xa), 0);
        assert_eq!(loudest(&hear(&mut spu2, 100)[0]), 0);
        spu2.write(reg::ENDX, 0);
        assert_eq!(spu2.read(reg::ENDX) & 4, 0);
    }

    #[test]
    fn a_key_up_fades_the_voice_out() {
        let mut spu2 = started();
        store(&mut spu2, SOUND, &[square(0b111, 4)]);
        play(&mut spu2, 1, 0, 0x1000);
        assert!(loudest(&hear(&mut spu2, 200)[0]) > 0x3000);
        spu2.write(reg::CORE1 + reg::KOFF, 1);
        hear(&mut spu2, 50);
        assert_eq!(loudest(&hear(&mut spu2, 100)[0]), 0);
    }

    #[test]
    fn mixer_gates_and_volumes_choose_the_side() {
        let mut spu2 = started();
        store(&mut spu2, SOUND, &[square(0b111, 4)]);
        play(&mut spu2, 1, 0, 0x1000);
        spu2.write(reg::CORE1 + reg::VMIXL, 0xfffe);
        let [left, right] = hear(&mut spu2, 200);
        assert_eq!(loudest(&left), 0);
        assert!(loudest(&right) > 0x3000);
        spu2.write(reg::CORE1 + 2, 0x1000); // a quarter of the volume
        hear(&mut spu2, 50);
        let quiet = loudest(&hear(&mut spu2, 200)[1]);
        assert!((0xf00..0x1300).contains(&quiet), "{quiet:#x}");
        assert_eq!(spu2.read(reg::CORE1 + 0xe), 0x2000, "VOLXR");
    }

    #[test]
    fn a_voice_reading_at_irqa_interrupts() {
        let mut spu2 = started();
        store(&mut spu2, SOUND, &[square(0b110, 4), square(0b011, 4)]);
        spu2.write(reg::CORE1 + reg::ATTR, attr::IRQ_ENABLE);
        set_pair(&mut spu2, reg::CORE1 + reg::IRQA, SOUND + 8);
        play(&mut spu2, 0, 0, 0x1000); // a voice of the other core
        hear(&mut spu2, 5);
        assert!(!spu2.take_interrupt());
        hear(&mut spu2, 40);
        assert!(spu2.take_interrupt());
        assert_eq!(spu2.read(reg::IRQINFO), 8);
        hear(&mut spu2, 100);
        assert!(!spu2.take_interrupt(), "once until acknowledged");
    }

    #[test]
    fn auto_dma_plays_on_from_one_transfer_to_the_next() {
        let mut spu2 = started();
        spu2.write(reg::CORE1 + reg::ADMAS, 0b10);
        let mut n = 0i16;
        // Left counts up, right down, in blocks of 256 samples.
        let mut transfer = |spu2: &mut Spu2| {
            let words: Vec<u16> = (0..4)
                .flat_map(|_| {
                    let left: Vec<i16> = (n..n + 0x100).collect();
                    n += 0x100;
                    let right: Vec<i16> = left.iter().map(|v| -v).collect();
                    [left, right].concat()
                })
                .map(|v| v as u16)
                .collect();
            let mut words = words.into_iter();
            spu2.dma_write(1, 4 * ADMA_BLOCK, || words.next().unwrap())
        };
        let mut heard = [Vec::new(), Vec::new()];
        for _ in 0..4 {
            let cycles = transfer(&mut spu2);
            // The driver starts the next one a little late.
            let samples = cycles / IOP_CYCLES_PER_SAMPLE + 10;
            for (all, new) in heard.iter_mut().zip(hear(&mut spu2, samples)) {
                all.extend(new);
            }
            spu2.dma_complete(1);
        }
        // Silent until the first half comes up, then every sample in turn
        // (rounded down by the volumes).
        let left = &heard[0][0x100..];
        for (k, &value) in left[..0xe00].iter().enumerate() {
            assert!((k as i32 - 3..=k as i32).contains(&value), "sample {k}: {value}");
        }
        assert!(heard[1][0x200] < 0);
        // Turned off: silence, not the last block again and again.
        spu2.write(reg::CORE1 + reg::ADMAS, 0);
        assert_eq!(loudest(&hear(&mut spu2, 0x400)[0]), 0);
    }

    #[test]
    fn reverb_echoes_after_the_sound_and_writes_only_when_on() {
        let echo = |on: bool| {
            let mut spu2 = started();
            store(&mut spu2, SOUND, &[square(0b001, 7)]);
            let ring = 0x2_0000;
            set_pair(&mut spu2, reg::CORE1 + 0x2e0, ring);
            spu2.write(reg::CORE1 + 0x33c, 2);
            // One comb looks 0x400 half-rate samples back at the reflection.
            set_pair(&mut spu2, reg::CORE1 + 0x2ec, 0x800);
            set_pair(&mut spu2, reg::CORE1 + 0x2f4, 0x400);
            // The all-pass filters only pass on, 0x10 later each.
            for (back, to, at) in [(0x2e4, 0x32c, 0x10), (0x2e8, 0x334, 0x30)] {
                set_pair(&mut spu2, reg::CORE1 + back, 0x10);
                set_pair(&mut spu2, reg::CORE1 + to, at);
            }
            for (offset, value) in [(0x774, 0x7fff), (0x776, 0x7fff), (0x784, 0x7fff)] {
                spu2.write(offset + reg::SHARED_CORE1, value);
            }
            spu2.write(reg::EFFECT_VOLUME + reg::SHARED_CORE1, 0x7fff);
            spu2.write(reg::CORE1 + reg::ATTR, if on { attr::EFFECTS } else { 0 });
            play(&mut spu2, 1, 0, 0x0400);
            hear(&mut spu2, 0x700);
            loudest(&hear(&mut spu2, 0x400)[0])
        };
        assert!(echo(true) > 0x1000, "{:#x}", echo(true));
        assert_eq!(echo(false), 0);
    }

    #[test]
    fn noise_and_pitch_modulation_change_what_a_voice_plays() {
        let play_with = |register: Option<u16>| {
            let mut spu2 = started();
            store(&mut spu2, SOUND, &[square(0b111, 4)]);
            spu2.write(reg::CORE1 + reg::ATTR, 0x3000);
            if let Some(register) = register {
                spu2.write(reg::CORE1 + register, 2);
            }
            play(&mut spu2, 1, 0, 0x0123);
            play(&mut spu2, 1, 1, 0x1000);
            hear(&mut spu2, 1000)[0].clone()
        };
        let plain = play_with(None);
        for register in [reg::NON, reg::PMON] {
            let other = play_with(Some(register));
            assert!(loudest(&other) > 0x1000);
            assert_ne!(plain, other, "{register:#x}");
        }
    }

    #[test]
    fn a_state_plays_on_and_an_older_one_still_loads() {
        let mut spu2 = started();
        store(&mut spu2, SOUND, &[square(0b111, 4)]);
        play(&mut spu2, 1, 5, 0x0777);
        hear(&mut spu2, 333);
        let mut w = Writer::new();
        spu2.save(&mut w);
        let state = w.into_bytes();
        let mut w = Writer::new();
        spu2.mixer.save(&mut w);
        let mixer = w.into_bytes().len();
        let expected = hear(&mut spu2, 500);

        let mut other = Spu2::new();
        other.listen(true);
        other.load(&mut Reader::new(&state)).unwrap();
        assert_eq!(hear(&mut other, 500), expected);

        // Before the mixer was saved: silent, but set up to play.
        let mut old = Spu2::new();
        old.listen(true);
        old.load(&mut Reader::new(&state[..state.len() - mixer])).unwrap();
        assert_eq!(loudest(&hear(&mut old, 100)[0]), 0);
        old.write(reg::CORE1 + reg::KON, 1 << 5);
        assert!(loudest(&hear(&mut old, 100)[0]) > 0x3000);
    }

    /// `cargo test --release -p ps2-spu2 -- --ignored --nocapture speed`
    #[test]
    #[ignore = "a measurement"]
    fn speed() {
        for voices in [0, 24] {
            let mut spu2 = started();
            store(&mut spu2, SOUND, &[square(0b111, 1)]);
            for core in 0..2 {
                (0..voices).for_each(|voice| play(&mut spu2, core, voice, 0x1000));
                spu2.write(core_base(core) + reg::ATTR, attr::EFFECTS);
            }
            let start = std::time::Instant::now();
            spu2.run(480_000 * IOP_CYCLES_PER_SAMPLE);
            println!("{voices} voices a core: {:?} for a second", start.elapsed() / 10);
        }
    }
}
