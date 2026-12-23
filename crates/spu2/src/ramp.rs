//! How volumes move over time: the voices' envelopes (attack, decay,
//! sustain, release) and the volume registers' slides use one stepper.

/// The loudest an envelope or an unsigned slide gets.
pub(crate) const FULL: i32 = 0x7fff;

/// A steady move of a level: up or down, by even steps or by ones that
/// follow the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ramp {
    pub(crate) exponential: bool,
    pub(crate) falling: bool,
    /// `0..32`: each one more halves the speed.
    pub(crate) shift: u32,
    /// `0..4`: each one more takes a little off the step.
    pub(crate) step: i32,
}

impl Ramp {
    /// Moves `counter` on by one sample; the change of `level` when one is
    /// due. A ramp with every rate bit set never moves.
    fn change(self, level: i32, counter: &mut u32) -> Option<i32> {
        let mut speed = 0x8000 >> self.shift.saturating_sub(11);
        let step = if self.falling { self.step - 8 } else { 7 - self.step };
        let mut change = step << 11u32.saturating_sub(self.shift);
        if self.exponential {
            if self.falling {
                change = (change * level) >> 15;
            } else if level > 0x6000 {
                speed >>= 2;
            }
        }
        if (self.shift, self.step) != (31, 3) {
            speed = speed.max(1);
        }
        *counter += speed;
        (*counter >= 0x8000).then(|| {
            *counter = 0;
            change
        })
    }
}

/// Where a voice's envelope is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    /// The voice is silent.
    #[default]
    Stopped,
    Attack,
    Decay,
    Sustain,
    Release,
}

ps2_state::unit_enum!(Phase {
    Phase::Stopped,
    Phase::Attack,
    Phase::Decay,
    Phase::Sustain,
    Phase::Release,
});

/// A voice's envelope. Its settings are the voice's `ADSR1` and `ADSR2`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Envelope {
    pub(crate) phase: Phase,
    /// `0..=FULL`.
    pub(crate) level: i32,
    counter: u32,
}

ps2_state::fields!(Envelope { phase, level, counter });

impl Envelope {
    /// The voice's key goes down.
    pub(crate) fn attack(&mut self) {
        *self = Self { phase: Phase::Attack, ..Self::default() };
    }

    /// The voice's key comes up.
    pub(crate) fn release(&mut self) {
        if self.phase != Phase::Stopped {
            self.phase = Phase::Release;
            self.counter = 0;
        }
    }

    /// Silence at once.
    pub(crate) fn stop(&mut self) {
        *self = Self::default();
    }

    /// Moves on by one sample.
    pub(crate) fn advance(&mut self, adsr1: u16, adsr2: u16) {
        let field = |value: u16, at: u32, bits: u32| u32::from(value >> at) & ((1 << bits) - 1);
        let ramp = match self.phase {
            Phase::Stopped => return,
            Phase::Attack => Ramp {
                exponential: field(adsr1, 15, 1) != 0,
                falling: false,
                shift: field(adsr1, 10, 5),
                step: field(adsr1, 8, 2) as i32,
            },
            Phase::Decay => {
                Ramp { exponential: true, falling: true, shift: field(adsr1, 4, 4), step: 0 }
            }
            Phase::Sustain => Ramp {
                exponential: field(adsr2, 15, 1) != 0,
                falling: field(adsr2, 14, 1) != 0,
                shift: field(adsr2, 8, 5),
                step: field(adsr2, 6, 2) as i32,
            },
            Phase::Release => Ramp {
                exponential: field(adsr2, 5, 1) != 0,
                falling: true,
                shift: field(adsr2, 0, 5),
                step: 0,
            },
        };
        if let Some(change) = ramp.change(self.level, &mut self.counter) {
            self.level = (self.level + change).clamp(0, FULL);
        }
        let sustain_level = (field(adsr1, 0, 4) as i32 + 1) << 11;
        match self.phase {
            Phase::Attack if self.level == FULL => self.phase = Phase::Decay,
            Phase::Decay if self.level <= sustain_level => self.phase = Phase::Sustain,
            Phase::Sustain | Phase::Release if self.level == 0 => self.stop(),
            _ => {}
        }
    }
}

/// The present value of a volume register, which either sets it or makes
/// it slide.
#[derive(Debug, Clone, Default)]
pub(crate) struct Volume {
    pub(crate) level: i32,
    counter: u32,
}

ps2_state::fields!(Volume { level, counter });

impl Volume {
    /// The register was written: a slide starts from the level there is.
    pub(crate) fn set(&mut self, register: u16) {
        if register & 0x8000 == 0 {
            self.level = i32::from((register << 1) as i16);
        }
    }

    /// Moves on by one sample.
    #[inline]
    pub(crate) fn advance(&mut self, register: u16) {
        if register & 0x8000 != 0 {
            self.slide(register);
        }
    }

    fn slide(&mut self, register: u16) {
        let ramp = Ramp {
            exponential: register & 0x4000 != 0,
            falling: register & 0x2000 != 0,
            shift: u32::from(register >> 2) & 0x1f,
            step: i32::from(register & 3),
        };
        let negative = register & 0x1000 != 0;
        let Some(change) = ramp.change(self.level, &mut self.counter) else { return };
        // The negative phase mirrors the move, but for an exponential fall,
        // which follows the level towards zero either way.
        let mirrored = negative && !(ramp.exponential && ramp.falling);
        let level = self.level + if mirrored { -change } else { change };
        self.level = match (ramp.falling, mirrored) {
            (false, _) => level.clamp(-0x8000, FULL),
            (true, false) => level.clamp(0, FULL),
            (true, true) => level.clamp(-0x8000, 0),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples until `envelope` leaves its phase.
    fn time(envelope: &mut Envelope, adsr1: u16, adsr2: u16) -> u32 {
        let phase = envelope.phase;
        (1..1_000_000)
            .find(|_| {
                envelope.advance(adsr1, adsr2);
                envelope.phase != phase
            })
            .expect("the phase ends")
    }

    #[test]
    fn an_envelope_rises_falls_to_its_sustain_level_and_dies_away() {
        // Linear attack with shift 11: 7 a sample. Decay to 0x4000.
        let (adsr1, adsr2) = (11 << 10 | 8 << 4 | 7, 31 << 8 | 3 << 6 | 10);
        let mut envelope = Envelope::default();
        envelope.attack();
        assert_eq!(time(&mut envelope, adsr1, adsr2), 0x7fff_u32.div_ceil(7));
        assert_eq!((envelope.phase, envelope.level), (Phase::Decay, FULL));
        time(&mut envelope, adsr1, adsr2);
        assert_eq!(envelope.phase, Phase::Sustain);
        assert!((0x3f00..=0x4000).contains(&envelope.level), "{:#x}", envelope.level);
        // All rate bits set: held.
        let held = envelope.level;
        (0..100_000).for_each(|_| envelope.advance(adsr1, adsr2));
        assert_eq!(envelope.level, held);
        envelope.release();
        // Shift 10: 16 a sample.
        assert_eq!(time(&mut envelope, adsr1, adsr2), (held as u32).div_ceil(16));
        assert_eq!((envelope.phase, envelope.level), (Phase::Stopped, 0));
    }

    #[test]
    fn an_exponential_attack_slows_near_the_top() {
        let mut linear = Envelope::default();
        linear.attack();
        let mut exponential = linear.clone();
        let rate = 12 << 10;
        let even = time(&mut linear, rate, 0);
        let slowed = time(&mut exponential, 0x8000 | rate, 0);
        assert!(slowed > even * 3 / 2, "{slowed} against {even}");
    }

    #[test]
    fn a_volume_is_set_or_slides_from_where_it_is() {
        let mut volume = Volume::default();
        volume.set(0x3fff);
        assert_eq!(volume.level, 0x7ffe);
        volume.set(0x4000);
        assert_eq!(volume.level, -0x8000);
        volume.set(0x1000);
        let falling = 0x8000 | 0x2000 | 11 << 2;
        volume.set(falling);
        assert_eq!(volume.level, 0x2000);
        volume.advance(falling);
        assert_eq!(volume.level, 0x2000 - 8);
        (0..0x2000).for_each(|_| volume.advance(falling));
        assert_eq!(volume.level, 0);
        // The negative phase rises towards the bottom.
        let negative = 0x8000 | 0x1000 | 11 << 2;
        (0..0x2000).for_each(|_| volume.advance(negative));
        assert_eq!(volume.level, -0x8000);
    }
}
