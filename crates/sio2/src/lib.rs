//! SIO2: the IOP's serial interface to controllers, multitaps, memory
//! cards and the infrared port.
//!
//! Software queues up to 16 commands in `SEND3` (port + length), streams
//! the command bytes into `DATAIN`, starts the transfer through `CTRL` and
//! reads responses from `FIFO`. Results are summarised in `CMD_STAT`
//! (`RECV1`), which reports which ports had no device.
//!
//! A [`DualShock2`] and a [`MemoryCard`] can be plugged into either port;
//! anything else (multitap, infrared, empty ports) answers `0xff` and is
//! reported missing or disconnected. Behaviour follows PCSX2's SIO2 model. DMA (IOP
//! channels 11/12) is not implemented.

pub mod folder;
pub mod mcfs;
mod memcard;
mod pad;
pub mod savefile;

use std::collections::VecDeque;

pub use memcard::{
    ERASE_BLOCK_SECTORS, InvalidImageSize, MemoryCard, SECTOR_DATA, SECTOR_SIZE, SECTORS_8MB,
};
pub use pad::{Button, DualShock2, PadInput, STICK_CENTER};

/// Base physical address of the SIO2 registers (IOP side).
pub const SIO2_BASE: u32 = 0x1f80_8200;
/// End of the SIO2 register window.
pub const SIO2_END: u32 = 0x1f80_8284;

/// Register offsets from [`SIO2_BASE`].
mod reg {
    /// `SEND3[0..16]`: per-command port and length.
    pub(crate) const SEND3: u32 = 0x00;
    /// `SEND1/SEND2[0..4]`, interleaved.
    pub(crate) const SEND12: u32 = 0x40;
    pub(crate) const DATAIN: u32 = 0x60;
    pub(crate) const FIFO: u32 = 0x64;
    pub(crate) const CTRL: u32 = 0x68;
    pub(crate) const CMD_STAT: u32 = 0x6c;
    pub(crate) const PORT_STAT: u32 = 0x70;
    pub(crate) const FIFO_STAT: u32 = 0x74;
    pub(crate) const FIFO_TX: u32 = 0x78;
    pub(crate) const FIFO_RX: u32 = 0x7c;
    pub(crate) const ISTAT: u32 = 0x80;
}

/// `CTRL` start bit.
const CTRL_START: u32 = 1;
/// Value SIO2MAN finds in `CTRL` after reset.
const CTRL_RESET: u32 = 0x3bc;
const PORT_STAT_DEFAULT: u32 = 0xf;

/// `CMD_STAT` values.
mod cmd_stat {
    pub(crate) const DISCONNECTED: u32 = 0x1_d100;
    pub(crate) const CONNECTED: u32 = 0x1100;
    pub(crate) const NO_DEVICES_MISSING: u32 = 0x1000;
    pub(crate) const PORT_1_MISSING: u32 = 0x1_d000;
    pub(crate) const PORT_2_MISSING: u32 = 0x2_d000;
    pub(crate) const ONE_PORT_OPEN: u32 = 0x100;
    pub(crate) const TWO_PORTS_OPEN: u32 = 0x200;
}

/// First byte of each command: the device class.
mod mode {
    pub(crate) const PAD: u8 = 0x01;
    pub(crate) const MULTITAP: u8 = 0x21;
    pub(crate) const MEMCARD: u8 = 0x81;
}

/// The SIO2 controller.
#[derive(Debug, Clone)]
pub struct Sio2 {
    send3: [u32; 16],
    send1: [u32; 4],
    send2: [u32; 4],
    ctrl: u32,
    cmd_stat: u32,
    port_stat: u32,
    fifo_stat: u32,
    fifo_tx: u32,
    fifo_rx: u32,
    istat: u32,
    /// Index of the `SEND3` entry being filled.
    queue_position: usize,
    /// Bytes still expected for the current command (`None` = between commands).
    remaining: Option<usize>,
    /// DMA block size in bytes (0 = programmed I/O, commands end at their
    /// `SEND3` length).
    dma_block: usize,
    fifo_in: Vec<u8>,
    fifo_out: VecDeque<u8>,
    pads: [Option<DualShock2>; 2],
    memcards: [Option<MemoryCard>; 2],
}

/// The controller and what is plugged in. A memory card's contents are
/// the host's file and are not part of the state; only where a card is
/// in its command is, applied to the card in the port when loading.
impl ps2_state::State for Sio2 {
    fn save(&self, w: &mut ps2_state::Writer) {
        self.send3.save(w);
        self.send1.save(w);
        self.send2.save(w);
        for word in [self.ctrl, self.cmd_stat, self.port_stat, self.fifo_stat] {
            word.save(w);
        }
        for word in [self.fifo_tx, self.fifo_rx, self.istat] {
            word.save(w);
        }
        self.queue_position.save(w);
        self.remaining.save(w);
        self.dma_block.save(w);
        self.fifo_in.save(w);
        self.fifo_out.save(w);
        self.pads.save(w);
        for card in &self.memcards {
            card.as_ref().map(MemoryCard::protocol_state).save(w);
        }
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        self.send3.load(r)?;
        self.send1.load(r)?;
        self.send2.load(r)?;
        for word in [&mut self.ctrl, &mut self.cmd_stat, &mut self.port_stat, &mut self.fifo_stat] {
            word.load(r)?;
        }
        for word in [&mut self.fifo_tx, &mut self.fifo_rx, &mut self.istat] {
            word.load(r)?;
        }
        self.queue_position.load(r)?;
        self.remaining.load(r)?;
        self.dma_block.load(r)?;
        self.fifo_in.load(r)?;
        self.fifo_out.load(r)?;
        // A pad keeps the input the host gave it.
        let inputs = self.pads.each_ref().map(|pad| pad.as_ref().map(|p| p.input));
        self.pads.load(r)?;
        for (pad, input) in self.pads.iter_mut().zip(inputs) {
            if let (Some(pad), Some(input)) = (pad, input) {
                pad.input = input;
            }
        }
        for card in &mut self.memcards {
            let mut saved: Option<(u8, usize)> = None;
            saved.load(r)?;
            if let (Some(card), Some((terminator, address))) = (card, saved) {
                let (t, a) = card.protocol();
                (*t, *a) = (terminator, address);
            }
        }
        Ok(())
    }
}

impl Default for Sio2 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sio2 {
    /// Power-on state, as SIO2MAN finds it.
    pub fn new() -> Self {
        Self {
            send3: [0; 16],
            send1: [0; 4],
            send2: [0; 4],
            ctrl: CTRL_RESET,
            cmd_stat: cmd_stat::DISCONNECTED,
            port_stat: PORT_STAT_DEFAULT,
            fifo_stat: 0,
            fifo_tx: 0,
            fifo_rx: 0,
            istat: 0,
            queue_position: 0,
            remaining: None,
            dma_block: 0,
            fifo_in: Vec::with_capacity(32),
            fifo_out: VecDeque::with_capacity(256),
            pads: [None, None],
            memcards: [None, None],
        }
    }

    /// Inserts a memory card into `port` (0 or 1).
    pub fn insert_memcard(&mut self, port: usize, card: MemoryCard) {
        self.memcards[port] = Some(card);
    }

    /// Removes and returns the memory card in `port`.
    pub fn eject_memcard(&mut self, port: usize) -> Option<MemoryCard> {
        self.memcards[port].take()
    }

    /// The memory card in `port`, if any (e.g. to save its image).
    pub fn memcard(&self, port: usize) -> Option<&MemoryCard> {
        self.memcards[port].as_ref()
    }

    /// The memory card in `port`, to change (saving a folder card records
    /// which saves the folder now holds).
    pub fn memcard_mut(&mut self, port: usize) -> Option<&mut MemoryCard> {
        self.memcards[port].as_mut()
    }

    /// Plugs a DualShock 2 into `port` (0 or 1).
    pub fn connect_pad(&mut self, port: usize) {
        self.pads[port] = Some(DualShock2::default());
    }

    /// Unplugs the controller from `port`.
    pub fn disconnect_pad(&mut self, port: usize) {
        self.pads[port] = None;
    }

    /// The controller in `port`, if any (e.g. to update its input).
    pub fn pad_mut(&mut self, port: usize) -> Option<&mut DualShock2> {
        self.pads[port].as_mut()
    }

    /// Reads the register at `offset` from [`SIO2_BASE`]. `FIFO` reads pop
    /// one response byte (`0xff` when empty).
    pub fn read(&mut self, offset: u32) -> Option<u32> {
        let value = self.peek(offset);
        if offset == reg::FIFO {
            self.fifo_out.pop_front();
        }
        value
    }

    /// The register at `offset` as a read returns it, without popping the
    /// `FIFO`.
    pub fn peek(&self, offset: u32) -> Option<u32> {
        Some(match offset {
            o if o < reg::SEND12 => self.send3[((o - reg::SEND3) / 4) as usize],
            o if o < reg::DATAIN => self.send12(o),
            reg::FIFO => u32::from(self.fifo_out.front().copied().unwrap_or(0xff)),
            reg::CTRL => self.ctrl,
            reg::CMD_STAT => self.cmd_stat,
            reg::PORT_STAT => self.port_stat,
            reg::FIFO_STAT => self.fifo_stat,
            reg::FIFO_TX => self.fifo_tx,
            reg::FIFO_RX => self.fifo_rx,
            reg::ISTAT => self.istat,
            _ => return None,
        })
    }

    /// Writes the register at `offset`. Returns `Some(raise)` when handled,
    /// where `raise` asks for the IOP SIO2 interrupt.
    pub fn write(&mut self, offset: u32, value: u32) -> Option<bool> {
        match offset {
            o if o < reg::SEND12 => {
                let index = ((o - reg::SEND3) / 4) as usize;
                self.send3[index] = value;
                if index == 0 {
                    self.soft_reset();
                }
            }
            o if o < reg::DATAIN => {
                let index = ((o - reg::SEND12) / 8) as usize;
                if o & 4 != 0 {
                    self.send2[index] = value;
                } else {
                    self.send1[index] = value;
                }
            }
            reg::DATAIN => self.write_data(value as u8),
            reg::CTRL => {
                self.ctrl = value;
                if value & CTRL_START != 0 {
                    let raise = self.istat == 0;
                    self.istat |= 1;
                    return Some(raise);
                }
            }
            reg::CMD_STAT => self.cmd_stat = value,
            reg::PORT_STAT => self.port_stat = value,
            reg::FIFO_STAT => self.fifo_stat = value,
            reg::FIFO_TX => self.fifo_tx = value,
            reg::FIFO_RX => self.fifo_rx = value,
            reg::ISTAT => self.istat &= !value,
            _ => return None,
        }
        Some(false)
    }

    fn send12(&self, offset: u32) -> u32 {
        let index = ((offset - reg::SEND12) / 8) as usize;
        if offset & 4 != 0 { self.send2[index] } else { self.send1[index] }
    }

    /// Writing `SEND3[0]` starts a new packet.
    fn soft_reset(&mut self) {
        self.queue_position = 0;
        self.remaining = None;
        self.dma_block = 0;
        self.fifo_in.clear();
        self.cmd_stat = 0;
    }

    /// Starts a DMA input transfer of `block_size`-byte blocks: each command
    /// consumes one whole block. Reset by the next `SEND3[0]` write.
    pub fn begin_dma_block(&mut self, block_size: usize) {
        self.dma_block = block_size;
    }

    /// Feeds one byte from DMA channel 11.
    pub fn dma_write(&mut self, byte: u8) {
        self.write_data(byte);
    }

    /// Takes one reply byte for DMA channel 12 (`0xff` when empty).
    pub fn dma_read(&mut self) -> u8 {
        self.fifo_out.pop_front().unwrap_or(0xff)
    }

    /// Collects command bytes; a complete command is answered at once.
    fn write_data(&mut self, byte: u8) {
        let remaining = match self.remaining {
            Some(remaining) => remaining,
            None => {
                let Some(&command) = self.send3.get(self.queue_position) else { return };
                self.fifo_in.clear();
                let length = ((command >> 8) & 0x3ff) as usize;
                if length > 0 && self.dma_block > 0 { self.dma_block } else { length }
            }
        };
        if remaining == 0 {
            // Zero-length entry: the queue is exhausted.
            self.remaining = Some(0);
            return;
        }
        self.fifo_in.push(byte);
        if remaining > 1 {
            self.remaining = Some(remaining - 1);
            return;
        }
        let command = self.send3[self.queue_position];
        let port = (command & 1) as usize;
        self.remaining = None;
        self.queue_position += 1;
        // A DMA block may carry padding beyond the command itself.
        self.fifo_in.truncate(((command >> 8) & 0x3ff) as usize);
        let start = self.fifo_out.len();
        self.respond(port);
        if self.dma_block > 0 {
            let written = self.fifo_out.len() - start;
            let padding = (self.dma_block - written % self.dma_block) % self.dma_block;
            self.fifo_out.extend(std::iter::repeat_n(0x00, padding));
        }
    }

    /// Answers a complete command from the device it addresses.
    fn respond(&mut self, port: usize) {
        let length = self.fifo_in.len();
        let device = self.fifo_in[0];
        if device == mode::PAD || device == mode::MULTITAP {
            self.open_port();
        }
        match (device, self.pads[port].as_mut()) {
            (mode::PAD, Some(pad)) => {
                // SIO2 answers the device byte; the pad answers the rest.
                self.fifo_out.push_back(0xff);
                pad.begin_packet();
                for &byte in &self.fifo_in[1..] {
                    self.fifo_out.push_back(pad.exchange(byte));
                }
            }
            (mode::PAD, None) => {
                let missing =
                    if port == 1 { cmd_stat::PORT_2_MISSING } else { cmd_stat::PORT_1_MISSING };
                self.cmd_stat |= missing;
                self.fifo_out.extend(std::iter::repeat_n(0xff, length));
            }
            (mode::MEMCARD, _) if self.memcards[port].is_some() => {
                self.cmd_stat = cmd_stat::CONNECTED;
                let card = self.memcards[port].as_mut().expect("checked above");
                card.respond(&self.fifo_in[1..], length, &mut self.fifo_out);
            }
            (mode::MULTITAP, _) => {
                // No multitap; PCSX2 reports port 1 missing regardless of port.
                self.cmd_stat |= cmd_stat::PORT_1_MISSING;
                self.fifo_out.extend(std::iter::repeat_n(0xff, length));
            }
            // Memory cards, infrared and unknown devices: nothing attached.
            _ => {
                self.cmd_stat = cmd_stat::DISCONNECTED;
                self.fifo_out.extend(std::iter::repeat_n(0xff, length));
            }
        }
        self.fifo_in.clear();
    }

    /// Port bookkeeping shared by pad and multitap transfers.
    fn open_port(&mut self) {
        if self.cmd_stat & cmd_stat::ONE_PORT_OPEN != 0 {
            self.cmd_stat &= !cmd_stat::ONE_PORT_OPEN;
            self.cmd_stat |= cmd_stat::TWO_PORTS_OPEN;
        } else {
            self.cmd_stat |= cmd_stat::ONE_PORT_OPEN;
        }
        self.cmd_stat |= cmd_stat::NO_DEVICES_MISSING;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Queues one command of `bytes` on `port` and runs it.
    fn transfer(sio2: &mut Sio2, port: u32, bytes: &[u8]) -> Vec<u8> {
        sio2.write(reg::SEND3, port | ((bytes.len() as u32) << 8));
        for &byte in bytes {
            sio2.write(reg::DATAIN, u32::from(byte));
        }
        assert_eq!(sio2.write(reg::CTRL, CTRL_START), Some(true));
        (0..bytes.len()).map(|_| sio2.read(reg::FIFO).unwrap() as u8).collect()
    }

    #[test]
    fn reset_state_matches_sio2man_expectations() {
        let mut sio2 = Sio2::new();
        assert_eq!(sio2.read(reg::CTRL), Some(CTRL_RESET));
        assert_eq!(sio2.read(reg::CMD_STAT), Some(cmd_stat::DISCONNECTED));
        assert_eq!(sio2.read(reg::PORT_STAT), Some(PORT_STAT_DEFAULT));
        assert_eq!(sio2.read(0x90), None);
    }

    #[test]
    fn missing_pad_answers_ff_and_reports_the_port() {
        let mut sio2 = Sio2::new();
        let response = transfer(&mut sio2, 1, &[mode::PAD, 0x42, 0x00, 0x00, 0x00]);
        assert_eq!(response, [0xff; 5]);
        let stat = sio2.read(reg::CMD_STAT).unwrap();
        assert_eq!(stat & cmd_stat::PORT_2_MISSING, cmd_stat::PORT_2_MISSING);
        assert_eq!(stat & cmd_stat::ONE_PORT_OPEN, cmd_stat::ONE_PORT_OPEN);
    }

    #[test]
    fn connected_pad_answers_polls() {
        let mut sio2 = Sio2::new();
        sio2.connect_pad(0);
        sio2.pad_mut(0).unwrap().input.set(Button::Circle, true);
        let response = transfer(&mut sio2, 0, &[mode::PAD, 0x42, 0x00, 0x00, 0x00]);
        assert_eq!(response, [0xff, 0x41, 0x5a, 0xff, !(1 << 5)]);
        let stat = sio2.read(reg::CMD_STAT).unwrap();
        // PORT_1_MISSING includes the NO_DEVICES_MISSING bit; check the rest.
        let port_1_missing = cmd_stat::PORT_1_MISSING & !cmd_stat::NO_DEVICES_MISSING;
        assert_eq!(stat & port_1_missing, 0, "port 1 has a pad");
        assert_ne!(stat & cmd_stat::NO_DEVICES_MISSING, 0);
    }

    #[test]
    fn inserted_memory_card_answers_probes() {
        let mut sio2 = Sio2::new();
        sio2.insert_memcard(1, MemoryCard::blank());
        let response = transfer(&mut sio2, 1, &[mode::MEMCARD, 0x11, 0x00, 0x00]);
        assert_eq!(response, [0x00, 0x00, 0x2b, 0x66]);
        assert_eq!(sio2.read(reg::CMD_STAT), Some(cmd_stat::CONNECTED));
        sio2.write(reg::ISTAT, 1); // acknowledge, as SIO2MAN does
        let empty_port = transfer(&mut sio2, 0, &[mode::MEMCARD, 0x11, 0x00, 0x00]);
        assert_eq!(empty_port, [0xff; 4]);
    }

    #[test]
    fn dma_blocks_carry_one_command_each_and_pad_replies() {
        let mut sio2 = Sio2::new();
        sio2.connect_pad(0);
        sio2.write(reg::SEND3, 5 << 8); // port 0, 5-byte poll
        sio2.write(reg::SEND3 + 4, 5 << 8);
        sio2.begin_dma_block(8);
        let block = [mode::PAD, 0x42, 0, 0, 0, 0xee, 0xee, 0xee];
        for &byte in block.iter().chain(&block) {
            sio2.dma_write(byte);
        }
        let reply: Vec<u8> = (0..16).map(|_| sio2.dma_read()).collect();
        let expected = [0xff, 0x41, 0x5a, 0xff, 0xff, 0, 0, 0];
        assert_eq!(reply[..8], expected);
        assert_eq!(reply[8..], expected, "second block, second command");
    }

    #[test]
    fn missing_memory_card_is_disconnected() {
        let mut sio2 = Sio2::new();
        let response = transfer(&mut sio2, 0, &[0x81, 0x11, 0x00, 0x00]);
        assert_eq!(response, [0xff; 4]);
        assert_eq!(sio2.read(reg::CMD_STAT), Some(cmd_stat::DISCONNECTED));
    }

    #[test]
    fn istat_latches_until_acknowledged() {
        let mut sio2 = Sio2::new();
        assert_eq!(sio2.write(reg::CTRL, CTRL_START), Some(true));
        assert_eq!(sio2.write(reg::CTRL, CTRL_START), Some(false), "already pending");
        sio2.write(reg::ISTAT, 1);
        assert_eq!(sio2.read(reg::ISTAT), Some(0));
    }

    #[test]
    fn send1_and_send2_interleave() {
        let mut sio2 = Sio2::new();
        sio2.write(reg::SEND12, 0x11);
        sio2.write(reg::SEND12 + 4, 0x22);
        sio2.write(reg::SEND12 + 8, 0x33);
        assert_eq!((sio2.send1[0], sio2.send2[0], sio2.send1[1]), (0x11, 0x22, 0x33));
        assert_eq!(sio2.read(reg::SEND12 + 4), Some(0x22));
    }
}
