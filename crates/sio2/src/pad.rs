//! DualShock 2 controller protocol.
//!
//! Each SIO2 transfer to a pad is a packet: byte 0 selects the device
//! (answered by SIO2 itself), byte 1 is the command (answered with the
//! current mode ID), byte 2 is answered with `0x5a`, and the rest is
//! command-specific. Behaviour follows PCSX2's `PadDualshock2`.

/// Controller buttons, with their bit in the active-low button word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Button {
    L2 = 0,
    R2 = 1,
    L1 = 2,
    R1 = 3,
    Triangle = 4,
    Circle = 5,
    Cross = 6,
    Square = 7,
    Select = 8,
    L3 = 9,
    R3 = 10,
    Start = 11,
    Up = 12,
    Right = 13,
    Down = 14,
    Left = 15,
}

/// Order of the pressure bytes in an extended poll response.
const PRESSURE_ORDER: [Button; 12] = [
    Button::Right,
    Button::Left,
    Button::Up,
    Button::Down,
    Button::Triangle,
    Button::Circle,
    Button::Cross,
    Button::Square,
    Button::L1,
    Button::R1,
    Button::L2,
    Button::R2,
];

/// Neutral analog stick position.
pub const STICK_CENTER: u8 = 0x7f;

/// Pad commands.
mod command {
    pub(super) const MYSTERY: u8 = 0x40;
    pub(super) const BUTTON_QUERY: u8 = 0x41;
    pub(super) const POLL: u8 = 0x42;
    pub(super) const CONFIG: u8 = 0x43;
    pub(super) const MODE_SWITCH: u8 = 0x44;
    pub(super) const STATUS_INFO: u8 = 0x45;
    pub(super) const CONST_1: u8 = 0x46;
    pub(super) const CONST_2: u8 = 0x47;
    pub(super) const CONST_3: u8 = 0x4c;
    pub(super) const VIBRATION_MAP: u8 = 0x4d;
    pub(super) const RESPONSE_BYTES: u8 = 0x4f;
}

/// Mode IDs reported in byte 1 of every response.
mod mode {
    pub(super) const DIGITAL: u8 = 0x41;
    /// Buttons and both sticks, no pressures (DualShock analog).
    pub(super) const ANALOG: u8 = 0x73;
    pub(super) const DUALSHOCK2: u8 = 0x79;
    pub(super) const CONFIG: u8 = 0xf3;
}

/// `RESPONSE_BYTES` mask enabling every analog and pressure byte.
const RESPONSE_DUALSHOCK2: u32 = 0x0003_ffff;
const PHYSICAL_TYPE_STANDARD: u8 = 0x03;

/// Host-side controller state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadInput {
    /// Active-low button word (bit = [`Button`]).
    pub buttons: u16,
    /// Left stick (x, y), `0x00..=0xff`, centre [`STICK_CENTER`].
    pub left_stick: (u8, u8),
    /// Right stick (x, y).
    pub right_stick: (u8, u8),
    /// Pressure per button (indexed by [`Button`]), 0 = released.
    pub pressure: [u8; 16],
}

impl Default for PadInput {
    fn default() -> Self {
        Self {
            buttons: 0xffff,
            left_stick: (STICK_CENTER, STICK_CENTER),
            right_stick: (STICK_CENTER, STICK_CENTER),
            pressure: [0; 16],
        }
    }
}

impl PadInput {
    /// Presses or releases `button` (full pressure when pressed).
    pub fn set(&mut self, button: Button, pressed: bool) {
        let bit = 1 << button as u16;
        if pressed {
            self.buttons &= !bit;
            self.pressure[button as usize] = 0xff;
        } else {
            self.buttons |= bit;
            self.pressure[button as usize] = 0;
        }
    }

    fn pressed(&self, button: Button) -> bool {
        self.buttons & (1 << button as u16) == 0
    }
}

/// A DualShock 2 plugged into an SIO2 port.
#[derive(Debug, Clone)]
pub struct DualShock2 {
    /// Current input state, set by the host.
    pub input: PadInput,
    mode: u8,
    in_config: bool,
    analog_light: bool,
    analog_locked: bool,
    response_bytes: u32,
    motors: [u8; 2],
    small_motor_map: u8,
    large_motor_map: u8,
    command_stage: bool,
    command: u8,
    bytes_received: usize,
}

// The input is the host's: a load keeps what the host set last.
ps2_state::fields!(DualShock2 {
    mode,
    in_config,
    analog_light,
    analog_locked,
    response_bytes,
    motors,
    small_motor_map,
    large_motor_map,
    command_stage,
    command,
    bytes_received,
});

impl Default for DualShock2 {
    fn default() -> Self {
        Self {
            input: PadInput::default(),
            mode: mode::DIGITAL,
            in_config: false,
            analog_light: false,
            analog_locked: false,
            response_bytes: 0,
            motors: [0; 2],
            small_motor_map: 0xff,
            large_motor_map: 0xff,
            command_stage: false,
            command: 0,
            bytes_received: 1,
        }
    }
}

impl DualShock2 {
    /// Vibration motor values from the last poll (small, large).
    pub fn motors(&self) -> (bool, u8) {
        let pick = |map: u8| match map {
            0 => self.motors[0],
            1 => self.motors[1],
            _ => 0,
        };
        (pick(self.small_motor_map) & 1 != 0, pick(self.large_motor_map))
    }

    /// Whether the analog LED is on.
    pub fn analog_light(&self) -> bool {
        self.analog_light
    }

    /// Prepares for a new packet. SIO2 consumes byte 0 (the device
    /// select), so the pad's own count starts at 1.
    pub(crate) fn begin_packet(&mut self) {
        self.bytes_received = 1;
    }

    /// Exchanges one byte of the current packet.
    pub(crate) fn exchange(&mut self, byte: u8) -> u8 {
        let index = self.bytes_received;
        self.bytes_received += 1;
        match index {
            1 => {
                self.command = byte;
                if self.in_config { mode::CONFIG } else { self.mode }
            }
            2 => 0x5a,
            _ => self.command_byte(index, byte),
        }
    }

    fn command_byte(&mut self, index: usize, byte: u8) -> u8 {
        match self.command {
            command::MYSTERY => match index {
                5 => 0x02,
                8 => 0x5a,
                _ => 0x00,
            },
            command::BUTTON_QUERY if self.mode != mode::DIGITAL => match index {
                3 | 4 => 0xff,
                5 => 0x03,
                8 => 0x5a,
                _ => 0x00,
            },
            command::BUTTON_QUERY => 0x00,
            command::POLL => self.poll(index, byte),
            command::CONFIG => {
                if index == 3 {
                    self.in_config = byte != 0;
                }
                0x00
            }
            command::MODE_SWITCH => {
                match index {
                    // 0 digital, 1 analog: the mode the pad answers with
                    // once config ends. Games that set the main mode this
                    // way (libpad's padSetMainMode) wait to see 0x73.
                    3 => {
                        self.analog_light = byte != 0;
                        self.mode = if self.analog_light { mode::ANALOG } else { mode::DIGITAL };
                    }
                    4 => self.analog_locked = byte == 0x03,
                    _ => {}
                }
                0x00
            }
            command::STATUS_INFO => match index {
                3 => PHYSICAL_TYPE_STANDARD,
                4 | 6 => 0x02,
                5 => u8::from(self.analog_light),
                7 => 0x01,
                _ => 0x00,
            },
            command::CONST_1 => match index {
                3 => {
                    self.command_stage = byte != 0;
                    0x00
                }
                5 => 0x01,
                6 => {
                    if self.command_stage {
                        0x01
                    } else {
                        0x02
                    }
                }
                7 => u8::from(self.command_stage),
                8 => {
                    if self.command_stage {
                        0x14
                    } else {
                        0x0a
                    }
                }
                _ => 0x00,
            },
            command::CONST_2 => match index {
                5 => 0x02,
                7 => 0x01,
                _ => 0x00,
            },
            command::CONST_3 => match index {
                3 => {
                    self.command_stage = byte != 0;
                    0x00
                }
                6 => {
                    if self.command_stage {
                        0x07
                    } else {
                        0x04
                    }
                }
                _ => 0x00,
            },
            command::VIBRATION_MAP => match index {
                3 => std::mem::replace(&mut self.small_motor_map, byte),
                4 => std::mem::replace(&mut self.large_motor_map, byte),
                _ => 0xff,
            },
            command::RESPONSE_BYTES => match index {
                3 => {
                    self.response_bytes = u32::from(byte);
                    0x00
                }
                4 => {
                    self.response_bytes |= u32::from(byte) << 8;
                    0x00
                }
                5 => {
                    self.response_bytes |= u32::from(byte) << 16;
                    if self.response_bytes == RESPONSE_DUALSHOCK2 {
                        (self.analog_light, self.mode) = (true, mode::DUALSHOCK2);
                    } else {
                        (self.analog_light, self.mode) = (false, mode::DIGITAL);
                    }
                    0x00
                }
                8 => 0x5a,
                _ => 0x00,
            },
            _ => 0x00,
        }
    }

    /// `0x42`: buttons, then sticks and pressures (DualShock 2 mode).
    fn poll(&mut self, index: usize, byte: u8) -> u8 {
        let input = &self.input;
        match index {
            3 => {
                self.motors[0] = byte;
                (input.buttons >> 8) as u8
            }
            4 => {
                self.motors[1] = byte;
                input.buttons as u8
            }
            5 => input.right_stick.0,
            6 => input.right_stick.1,
            7 => input.left_stick.0,
            8 => input.left_stick.1,
            9..=20 => {
                let button = PRESSURE_ORDER[index - 9];
                if input.pressed(button) { input.pressure[button as usize] } else { 0 }
            }
            _ => 0x00,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends a packet (without the SIO2 device byte) and returns the reply.
    fn packet(pad: &mut DualShock2, bytes: &[u8]) -> Vec<u8> {
        pad.begin_packet();
        bytes.iter().map(|&b| pad.exchange(b)).collect()
    }

    #[test]
    fn digital_poll_reports_active_low_buttons() {
        let mut pad = DualShock2::default();
        pad.input.set(Button::Cross, true);
        pad.input.set(Button::Start, true);
        let reply = packet(&mut pad, &[0x42, 0x00, 0x00, 0x00]);
        assert_eq!(reply, [mode::DIGITAL, 0x5a, !(1 << 3), !(1 << 6)]);
    }

    #[test]
    fn config_sequence_switches_to_dualshock2_mode() {
        let mut pad = DualShock2::default();
        // Enter config, enable all response bytes, leave config.
        assert_eq!(packet(&mut pad, &[0x43, 0x00, 0x01, 0x00, 0x00])[0], mode::DIGITAL);
        assert_eq!(packet(&mut pad, &[0x4f, 0x00, 0xff, 0xff, 0x03, 0, 0, 0])[0], mode::CONFIG);
        packet(&mut pad, &[0x43, 0x00, 0x00, 0x00, 0x00]);
        assert!(pad.analog_light());

        pad.input.set(Button::Triangle, true);
        pad.input.left_stick = (0x00, 0xff);
        let reply = packet(&mut pad, &[0x42; 20]);
        assert_eq!(reply[0], mode::DUALSHOCK2);
        assert_eq!(reply[2..4], [0xff, !(1 << 4)]);
        assert_eq!(reply[4..8], [0x7f, 0x7f, 0x00, 0xff], "right x/y, left x/y");
        assert_eq!(reply[12], 0xff, "triangle pressure");
        assert_eq!(reply[13], 0x00, "circle released");
    }

    /// SOCOM: U.S. Navy SEALs' padman sets analog mode with 0x44 and polls
    /// until the pad answers 0x73; a pad left digital made it retry
    /// forever, and the game never read a button.
    #[test]
    fn mode_switch_to_analog_answers_0x73() {
        let mut pad = DualShock2::default();
        packet(&mut pad, &[0x43, 0x00, 0x01, 0x00]);
        assert_eq!(packet(&mut pad, &[0x44, 0x00, 0x01, 0x03, 0, 0, 0, 0])[0], mode::CONFIG);
        packet(&mut pad, &[0x43, 0x00, 0x00, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a]);
        assert!(pad.analog_light());

        pad.input.set(Button::Cross, true);
        let reply = packet(&mut pad, &[0x42, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(reply[..4], [mode::ANALOG, 0x5a, 0xff, !(1 << 6)]);
        assert_eq!(reply[4..8], [0x7f; 4], "sticks centred");

        // Back to digital the same way.
        packet(&mut pad, &[0x43, 0x00, 0x01, 0x00]);
        packet(&mut pad, &[0x44, 0x00, 0x00, 0x00, 0, 0, 0, 0]);
        packet(&mut pad, &[0x43, 0x00, 0x00, 0x00]);
        assert_eq!(packet(&mut pad, &[0x42, 0, 0, 0])[0], mode::DIGITAL);
        assert!(!pad.analog_light());
    }

    #[test]
    fn status_info_and_constants() {
        let mut pad = DualShock2::default();
        packet(&mut pad, &[0x43, 0x00, 0x01]);
        assert_eq!(
            packet(&mut pad, &[0x45, 0, 0, 0, 0, 0, 0, 0])[2..7],
            [0x03, 0x02, 0, 0x02, 0x01]
        );
        assert_eq!(
            packet(&mut pad, &[0x46, 0, 0, 0, 0, 0, 0, 0])[3..8],
            [0, 0x01, 0x02, 0x00, 0x0a]
        );
        assert_eq!(
            packet(&mut pad, &[0x46, 0, 1, 0, 0, 0, 0, 0])[3..8],
            [0, 0x01, 0x01, 0x01, 0x14]
        );
        assert_eq!(packet(&mut pad, &[0x4c, 0, 1, 0, 0, 0, 0, 0])[5], 0x07);
    }

    #[test]
    fn vibration_map_routes_motor_bytes() {
        let mut pad = DualShock2::default();
        packet(&mut pad, &[0x43, 0x00, 0x01]);
        assert_eq!(
            packet(&mut pad, &[0x4d, 0x00, 0x00, 0x01, 0xff, 0xff, 0xff, 0xff])[2..4],
            [0xff, 0xff]
        );
        packet(&mut pad, &[0x43, 0x00, 0x00]);
        packet(&mut pad, &[0x42, 0x00, 0x01, 0xc0]);
        assert_eq!(pad.motors(), (true, 0xc0));
    }
}
