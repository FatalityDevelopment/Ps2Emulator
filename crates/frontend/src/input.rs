//! Host controller input shared between the window thread and the
//! emulator thread.
//!
//! The window thread publishes which buttons are held and where the sticks
//! are; the emulator thread copies that into port 1's DualShock 2 once per
//! field. Everything is atomics, so neither side ever waits.
//!
//! Presses are *latched*: a button pressed at any time since the emulator
//! last looked counts as held for the next field even if it was already
//! released. Emulation can run far slower than real time, so a quick tap
//! could otherwise start and end between two pad polls and be lost.

use std::sync::atomic::{AtomicU32, Ordering};

use ps2_sio2::{Button, PadInput, STICK_CENTER};

/// Every button, in [`Button`] bit order.
pub(crate) const BUTTONS: [Button; 16] = [
    Button::L2,
    Button::R2,
    Button::L1,
    Button::R1,
    Button::Triangle,
    Button::Circle,
    Button::Cross,
    Button::Square,
    Button::Select,
    Button::L3,
    Button::R3,
    Button::Start,
    Button::Up,
    Button::Right,
    Button::Down,
    Button::Left,
];

/// A set of buttons, bit `n` = [`Button`] with discriminant `n` (pressed = 1).
pub(crate) type Buttons = u32;

/// The bit for `button` in a [`Buttons`] set.
pub(crate) const fn bit(button: Button) -> Buttons {
    1 << button as u32
}

/// Analog stick positions: left x, left y, right x, right y.
pub(crate) type Sticks = [u8; 4];

/// Centred sticks.
pub(crate) const STICKS_CENTERED: Sticks = [STICK_CENTER; 4];

/// Controller state published by the window thread.
#[derive(Debug)]
pub(crate) struct SharedPad {
    held: AtomicU32,
    /// Buttons pressed since the emulator last took the state.
    latched: AtomicU32,
    sticks: AtomicU32,
}

impl Default for SharedPad {
    fn default() -> Self {
        Self {
            held: AtomicU32::new(0),
            latched: AtomicU32::new(0),
            sticks: AtomicU32::new(u32::from_le_bytes(STICKS_CENTERED)),
        }
    }
}

impl SharedPad {
    /// Publishes the buttons held now and the stick positions.
    pub(crate) fn publish(&self, held: Buttons, sticks: Sticks) {
        self.held.store(held, Ordering::Relaxed);
        self.latched.fetch_or(held, Ordering::Relaxed);
        self.sticks.store(u32::from_le_bytes(sticks), Ordering::Relaxed);
    }

    /// The input for the next field: held buttons plus any pressed since the
    /// last call.
    pub(crate) fn take(&self) -> PadInput {
        let pressed = self.held.load(Ordering::Relaxed) | self.latched.swap(0, Ordering::Relaxed);
        let [lx, ly, rx, ry] = self.sticks.load(Ordering::Relaxed).to_le_bytes();
        let mut input =
            PadInput { left_stick: (lx, ly), right_stick: (rx, ry), ..PadInput::default() };
        for button in BUTTONS {
            input.set(button, pressed & bit(button) != 0);
        }
        input
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_table_matches_bit_order() {
        for (n, button) in BUTTONS.into_iter().enumerate() {
            assert_eq!(button as usize, n);
        }
    }

    #[test]
    fn held_buttons_reach_the_pad_active_low() {
        let pad = SharedPad::default();
        pad.publish(bit(Button::Cross) | bit(Button::Up), [0, 0xff, 0x7f, 0x10]);
        let input = pad.take();
        assert_eq!(input.buttons, !(bit(Button::Cross) | bit(Button::Up)) as u16);
        assert_eq!(input.pressure[Button::Cross as usize], 0xff);
        assert_eq!((input.left_stick, input.right_stick), ((0, 0xff), (0x7f, 0x10)));
    }

    #[test]
    fn a_tap_released_before_the_emulator_looks_still_counts_once() {
        let pad = SharedPad::default();
        pad.publish(bit(Button::Start), STICKS_CENTERED);
        pad.publish(0, STICKS_CENTERED);
        assert_eq!(pad.take().buttons, !bit(Button::Start) as u16, "latched");
        assert_eq!(pad.take().buttons, 0xffff, "then released");
    }
}
