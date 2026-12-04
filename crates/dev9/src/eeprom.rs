//! The 93C46-style serial EEPROM on the SPEED's PIO pins: 32 words, the
//! first three holding the network adapter's MAC address and the fourth
//! their checksum.
//!
//! Drivers bit-bang it through `SPD_R_PIO_DIR` / `SPD_R_PIO_DATA`. Every
//! write with chip select and clock high (`0xc0`) is one clock edge; data
//! goes in on bit 5 and comes out on bit 4. A command is a start bit, a
//! two-bit opcode (`10` read, `01` write), a six-bit address (MSB first),
//! then the data: for reads one dummy zero bit followed by 16 bits per
//! word, the address advancing after each word.

/// Words in the EEPROM.
const WORDS: usize = 32;
/// Chip select and clock: only writes with both high clock the EEPROM.
const CLOCK: u16 = 0xc0;
const DATA_IN: u16 = 1 << 5;
/// `PIO_DATA` bit reflecting the EEPROM's output.
const DATA_OUT: u16 = 1 << 4;
const OP_READ: u8 = 0b10;
const OP_WRITE: u8 = 0b01;

/// Where the EEPROM is in a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Waiting for the start bit.
    Ready,
    /// Opcode bit `n` (0: first) next.
    Opcode(u8),
    /// Address bit `n` (0: most significant) next.
    Address(u8),
    /// Shifting data.
    Data,
}

/// The EEPROM and its command state.
#[derive(Debug, Clone)]
pub(crate) struct Eeprom {
    words: [u16; WORDS],
    state: State,
    opcode: u8,
    address: u8,
    /// Bit of the current word next shifted (0: MSB); `None` before the
    /// dummy bit of a read.
    bit: Option<u8>,
}

impl ps2_state::State for State {
    fn save(&self, w: &mut ps2_state::Writer) {
        let (tag, bit) = match *self {
            Self::Ready => (0u8, 0),
            Self::Opcode(bit) => (1, bit),
            Self::Address(bit) => (2, bit),
            Self::Data => (3, 0),
        };
        (tag, bit).save(w);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        let mut v = (0u8, 0u8);
        v.load(r)?;
        *self = match v {
            (0, _) => Self::Ready,
            (1, bit) => Self::Opcode(bit),
            (2, bit) => Self::Address(bit),
            (3, _) => Self::Data,
            (tag, _) => {
                return Err(ps2_state::Error::invalid(format!("no EEPROM state {tag}")));
            }
        };
        Ok(())
    }
}

ps2_state::fields!(Eeprom { words, state, opcode, address, bit });

impl Eeprom {
    /// An EEPROM holding `mac`, with the rest of PCSX2's default image.
    pub(crate) fn new(mac: [u8; 6]) -> Self {
        let mut words = [0; WORDS];
        words[13] = 0x0010;
        words[20] = 0x1000;
        words[28] = 0x0010;
        let mut eeprom = Self { words, state: State::Ready, opcode: 0, address: 0, bit: Some(0) };
        eeprom.set_mac(mac);
        eeprom
    }

    /// Stores `mac` and its checksum (the sum of its three words).
    pub(crate) fn set_mac(&mut self, mac: [u8; 6]) {
        for (word, pair) in self.words.iter_mut().zip(mac.chunks(2)) {
            *word = u16::from_le_bytes([pair[0], pair[1]]);
        }
        self.words[3] = self.words[..3].iter().fold(0u16, |sum, &w| sum.wrapping_add(w));
    }

    /// The words, for tests.
    #[cfg(test)]
    pub(crate) fn words(&self) -> &[u16; WORDS] {
        &self.words
    }

    /// A `PIO_DIR` write: direction `10` (bits 4–5) with the clock high
    /// ends any command.
    pub(crate) fn write_direction(&mut self, value: u16) {
        if value & CLOCK == CLOCK && value & 0x30 == 0x20 {
            self.state = State::Ready;
        }
    }

    /// A `PIO_DATA` write: one clock edge when chip select and clock are
    /// high.
    pub(crate) fn write_data(&mut self, value: u16) {
        if value & CLOCK != CLOCK {
            return;
        }
        let bit_in = u8::from(value & DATA_IN != 0);
        self.state = match self.state {
            State::Ready => {
                self.opcode = 0;
                State::Opcode(0)
            }
            State::Opcode(0) => {
                self.opcode = bit_in << 1;
                self.bit = None;
                State::Opcode(1)
            }
            State::Opcode(_) => {
                self.opcode |= bit_in;
                State::Address(0)
            }
            State::Address(n) => {
                let mask = 0x20 >> n;
                self.address = (self.address & !mask) | if bit_in != 0 { mask } else { 0 };
                if n == 5 { State::Data } else { State::Address(n + 1) }
            }
            State::Data => {
                if self.opcode == OP_WRITE {
                    // Writes have no dummy bit.
                    let bit = self.bit.unwrap_or(0);
                    let word = &mut self.words[usize::from(self.address) % WORDS];
                    let mask = 0x8000 >> bit;
                    *word = (*word & !mask) | if bit_in != 0 { mask } else { 0 };
                    self.advance(bit);
                }
                State::Data
            }
        };
    }

    /// A `PIO_DATA` read: the next data bit of a read command (on bit 4),
    /// else 0.
    pub(crate) fn read_data(&mut self) -> u16 {
        if self.state != State::Data || self.opcode != OP_READ {
            return 0;
        }
        match self.bit {
            None => {
                self.bit = Some(0);
                0
            }
            Some(bit) => {
                let word = self.words[usize::from(self.address) % WORDS];
                let out = if word & (0x8000 >> bit) != 0 { DATA_OUT } else { 0 };
                self.advance(bit);
                out
            }
        }
    }

    /// Moves past `bit` of the current word.
    fn advance(&mut self, bit: u8) {
        if bit == 15 {
            self.address = (self.address + 1) & 0x3f;
            self.bit = Some(0);
        } else {
            self.bit = Some(bit + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clocks one bit into `eeprom`.
    fn clock(eeprom: &mut Eeprom, bit: bool) {
        eeprom.write_data(CLOCK | if bit { DATA_IN } else { 0 });
    }

    /// Sends start, `opcode` and `address`.
    fn command(eeprom: &mut Eeprom, opcode: u8, address: u8) {
        eeprom.write_direction(0xe0);
        clock(eeprom, true);
        clock(eeprom, opcode & 2 != 0);
        clock(eeprom, opcode & 1 != 0);
        for n in (0..6).rev() {
            clock(eeprom, address >> n & 1 != 0);
        }
    }

    fn read_word(eeprom: &mut Eeprom) -> u16 {
        (0..16).fold(0, |word, _| word << 1 | u16::from(eeprom.read_data() == DATA_OUT))
    }

    #[test]
    fn reads_the_mac_and_its_checksum() {
        let mut eeprom = Eeprom::new([0x00, 0x04, 0x1f, 0x82, 0x30, 0x31]);
        command(&mut eeprom, OP_READ, 0);
        assert_eq!(eeprom.read_data(), 0, "dummy bit");
        let words: Vec<u16> = (0..4).map(|_| read_word(&mut eeprom)).collect();
        assert_eq!(words, [0x0400, 0x821f, 0x3130, 0x0400u16.wrapping_add(0x821f + 0x3130)]);
    }

    #[test]
    fn writes_land_at_the_addressed_word() {
        let mut eeprom = Eeprom::new([0; 6]);
        command(&mut eeprom, OP_WRITE, 0x25);
        for n in (0..16).rev() {
            clock(&mut eeprom, 0xbeefu16 >> n & 1 != 0);
        }
        assert_eq!(eeprom.words()[0x25 % WORDS], 0xbeef);
        command(&mut eeprom, OP_READ, 0x25);
        eeprom.read_data();
        assert_eq!(read_word(&mut eeprom), 0xbeef);
    }

    #[test]
    fn edges_without_clock_and_select_are_ignored() {
        let mut eeprom = Eeprom::new([0; 6]);
        eeprom.write_data(0x80 | DATA_IN);
        assert_eq!(eeprom.state, State::Ready);
        assert_eq!(eeprom.read_data(), 0);
    }
}
