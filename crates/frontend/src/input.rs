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
        pad_input(pressed, self.sticks.load(Ordering::Relaxed).to_le_bytes())
    }
}

/// The pad state with `pressed` held down and the sticks at `sticks`.
pub(crate) fn pad_input(pressed: Buttons, sticks: Sticks) -> PadInput {
    let [lx, ly, rx, ry] = sticks;
    let mut input = PadInput { left_stick: (lx, ly), right_stick: (rx, ry), ..PadInput::default() };
    for button in BUTTONS {
        input.set(button, pressed & bit(button) != 0);
    }
    input
}

/// Button names accepted by `--press` and `tap`, in [`Button`] bit order.
const BUTTON_NAMES: [&str; 16] = [
    "l2", "r2", "l1", "r1", "triangle", "circle", "cross", "square", "select", "l3", "r3", "start",
    "up", "right", "down", "left",
];

/// Fields a scripted press stays down: long enough for games that poll the
/// pad every other frame.
pub(crate) const PRESS_FIELDS: u64 = 6;

/// The set of buttons named in a comma-separated list (`cross,up`).
pub(crate) fn buttons_named(list: &str) -> Result<Buttons, String> {
    list.split(',').try_fold(0, |buttons, name| {
        let index =
            BUTTON_NAMES
                .iter()
                .position(|known| known.eq_ignore_ascii_case(name.trim()))
                .ok_or(format!("unknown button `{name}` (one of {})", BUTTON_NAMES.join(", ")))?;
        Ok(buttons | (1 << index))
    })
}

/// A scripted button press (`--press`): `buttons` go down at EE instruction
/// `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Press {
    pub(crate) buttons: Buttons,
    pub(crate) at: u64,
}

impl Press {
    /// Parses `button@step`, e.g. `cross@21g`.
    pub(crate) fn parse(
        text: &str,
        number: impl Fn(&str) -> Result<u64, String>,
    ) -> Result<Self, String> {
        let (name, at) = text.split_once('@').ok_or(format!("`{text}` is not button@step"))?;
        Ok(Self { buttons: buttons_named(name)?, at: number(at)? })
    }
}

/// The buttons a script holds down at EE instruction `step`, with fields
/// lasting `field` instructions.
pub(crate) fn scripted_buttons(script: &[Press], step: u64, field: u64) -> Buttons {
    let held = |press: &&Press| (press.at..press.at + PRESS_FIELDS * field).contains(&step);
    script.iter().filter(held).fold(0, |buttons, press| buttons | press.buttons)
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
    fn scripted_presses_hold_for_a_few_fields() {
        let number = |text: &str| text.parse::<u64>().map_err(|e| e.to_string());
        let script = [
            Press::parse("cross@1000", number).unwrap(),
            Press::parse("START@1200", number).unwrap(),
        ];
        assert_eq!(script[0], Press { buttons: bit(Button::Cross), at: 1000 });
        assert_eq!(scripted_buttons(&script, 999, 100), 0);
        assert_eq!(scripted_buttons(&script, 1000, 100), bit(Button::Cross));
        assert_eq!(scripted_buttons(&script, 1599, 100), bit(Button::Cross) | bit(Button::Start));
        assert_eq!(scripted_buttons(&script, 1600, 100), bit(Button::Start));
        assert!(Press::parse("cross", number).is_err());
        assert!(Press::parse("jump@5", number).is_err());
        assert!(Press::parse("cross@x", number).is_err());
        assert_eq!(buttons_named("up, Cross"), Ok(bit(Button::Up) | bit(Button::Cross)));
        assert!(buttons_named("").is_err());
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
