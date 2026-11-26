//! DEV9: the expansion-bay device. The SPEED chip at IOP `0x1000_0000`
//! hosts the network adapter (SMAP: an IBM EMAC3 Ethernet MAC with a
//! National DP83846A PHY), the serial EEPROM holding its MAC address, and
//! (not modelled) the hard disk and flash interfaces.
//!
//! Follows PCSX2's DEV9 (`DEV9.cpp`, `smap.cpp`):
//!
//! - `SPEED` registers: revision and capabilities (SMAP only, no hard
//!   disk), the interrupt cause and mask, and the EEPROM's PIO pins;
//! - SMAP: 64 transmit and 64 receive buffer descriptors, 16 KiB transmit
//!   and receive FIFOs filled by PIO or IOP DMA channel 8, and the EMAC3
//!   registers (soft reset, transmit request, PHY access through
//!   `STA_CTRL`, with the link always up at 100 Mbit/s full duplex).
//!
//! Frames go to and come from a [`NetBackend`]. Without one the adapter is
//! absent: every register reads 0, as in PCSX2 with networking off.
//! [`Capture`] counts and captures the traffic for tools.
//!
//! The owner (`ps2-system`) maps [`DEV9_BASE`]`..`[`DEV9_END`] and
//! [`DEV9_R_REV`] on the IOP bus, runs DMA channel 8 through
//! [`Dev9::dma_write`] / [`Dev9::dma_read`], calls [`Dev9::poll`] between
//! IOP slices and raises the IOP DEV9 interrupt when
//! [`Dev9::take_interrupt`] says so.

mod capture;
mod dissect;
mod eeprom;
mod smap;

use std::{collections::VecDeque, fmt};

pub use capture::{
    Capture, CaptureDirection, CaptureFilter, CaptureStats, CapturedPacket, DirectionFilter,
    Protocol,
};
pub use dissect::dissect;

use eeprom::Eeprom;

/// First DEV9 register (IOP physical address).
pub const DEV9_BASE: u32 = 0x1000_0000;
/// End of the DEV9 register window.
pub const DEV9_END: u32 = 0x1001_0000;
/// The DEV9 revision register, in the SSBUS area (16-bit).
pub const DEV9_R_REV: u32 = 0x1f80_146e;
/// `DEV9_R_REV` for an expansion-bay SPEED (PCMCIA ones read `0x2x`).
const REVISION: u16 = 0x0032;

/// The MAC address PCSX2 gives the adapter.
pub const DEFAULT_MAC: [u8; 6] = [0x00, 0x04, 0x1f, 0x82, 0x30, 0x31];
/// The largest frame the adapter sends or receives (no FCS).
pub const MAX_FRAME: usize = 1514;
/// Received frames kept while the receive FIFO is full.
const RX_BACKLOG: usize = 64;

/// SPEED registers (offsets from [`DEV9_BASE`]).
mod speed {
    pub(crate) const REV_1: u32 = 0x00;
    pub(crate) const REV_2: u32 = 0x02;
    pub(crate) const REV_3: u32 = 0x04;
    pub(crate) const R_0E: u32 = 0x0e;
    pub(crate) const R_20: u32 = 0x20;
    pub(crate) const DMA_CTRL: u32 = 0x24;
    pub(crate) const INTR_STAT: u32 = 0x28;
    pub(crate) const INTR_MASK: u32 = 0x2a;
    pub(crate) const PIO_DIR: u32 = 0x2c;
    pub(crate) const PIO_DATA: u32 = 0x2e;
    /// `REV_2`: the SPEED revision.
    pub(crate) const REVISION: u16 = 0x11;
    /// `REV_3`: a network adapter is present.
    pub(crate) const CAPS_SMAP: u16 = 1 << 0;
    /// `DMA_CTRL`: DMA channel 8 serves the SMAP (else the hard disk).
    pub(crate) const DMA_TO_SMAP: u16 = 1 << 0;
    /// The SMAP's registers start here.
    pub(crate) const END: u32 = 0x100;
}

/// Where the adapter's frames go: a host network, a test harness.
pub trait NetBackend: Send {
    /// Sends a frame from the PS2.
    fn send(&mut self, frame: &[u8]);
    /// The next frame for the PS2, if one is waiting.
    fn recv(&mut self) -> Option<Vec<u8>>;
    /// The PHY was reset (the driver is (re)initializing).
    fn reset(&mut self) {}
    /// PCSX2's `NetApi` number for status reports (4: sockets).
    fn api(&self) -> u8 {
        0
    }
}

/// The DEV9 device.
pub struct Dev9 {
    /// Register storage, as PCSX2's `dev9R` (offsets from [`DEV9_BASE`]).
    regs: Box<[u8; 0x1_0000]>,
    irq_cause: u16,
    irq_mask: u16,
    /// A cause was set since the interrupt was last checked.
    irq_pending: bool,
    eeprom: Eeprom,
    phy: [u16; 32],
    bd_swap: bool,
    tx_bd: usize,
    rx_bd: usize,
    rx_write: usize,
    tx_fifo: Box<[u8; smap::FIFO_SIZE]>,
    rx_fifo: Box<[u8; smap::FIFO_SIZE]>,
    backend: Option<Box<dyn NetBackend>>,
    /// Frames for the PS2 waiting for room in the receive FIFO.
    rx_backlog: VecDeque<Vec<u8>>,
    mac: [u8; 6],
    /// The PS2's IPv4 address, as seen in the frames it sends.
    ip: [u8; 4],
    /// Traffic counters and the capture queue.
    pub capture: Capture,
}

impl fmt::Debug for Dev9 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dev9")
            .field("enabled", &self.enabled())
            .field("irq_cause", &self.irq_cause)
            .field("irq_mask", &self.irq_mask)
            .field("mac", &self.mac)
            .field("ip", &self.ip)
            .finish_non_exhaustive()
    }
}

impl Default for Dev9 {
    fn default() -> Self {
        Self::new()
    }
}

impl Dev9 {
    /// A DEV9 without a network backend (absent until
    /// [`attach`](Self::attach)).
    pub fn new() -> Self {
        let mut dev9 = Self {
            regs: Box::new([0; 0x1_0000]),
            irq_cause: 0,
            irq_mask: 0,
            irq_pending: false,
            eeprom: Eeprom::new(DEFAULT_MAC),
            phy: [0; 32],
            bd_swap: false,
            tx_bd: 0,
            rx_bd: 0,
            rx_write: 0,
            tx_fifo: Box::new([0; smap::FIFO_SIZE]),
            rx_fifo: Box::new([0; smap::FIFO_SIZE]),
            backend: None,
            rx_backlog: VecDeque::new(),
            mac: DEFAULT_MAC,
            ip: [0; 4],
            capture: Capture::default(),
        };
        dev9.smap_reset();
        dev9
    }

    /// Connects the adapter to `backend`: from now on it is present.
    pub fn attach(&mut self, backend: Box<dyn NetBackend>) {
        self.backend = Some(backend);
    }

    /// Whether the adapter is present (has a backend).
    pub fn enabled(&self) -> bool {
        self.backend.is_some()
    }

    /// The backend's PCSX2 `NetApi` number (0 when absent).
    pub fn api(&self) -> u8 {
        self.backend.as_ref().map_or(0, |backend| backend.api())
    }

    /// The adapter's MAC address.
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Changes the MAC address (stored in the EEPROM, read by drivers at
    /// startup).
    pub fn set_mac(&mut self, mac: [u8; 6]) {
        self.mac = mac;
        self.eeprom.set_mac(mac);
    }

    /// The PS2's IPv4 address, learnt from its traffic (0.0.0.0 until it
    /// sends a packet with one).
    pub fn ip(&self) -> [u8; 4] {
        self.ip
    }

    /// Reads `size` (1, 2 or 4) bytes at IOP address `addr`
    /// ([`DEV9_BASE`]`..`[`DEV9_END`] or [`DEV9_R_REV`]).
    pub fn read(&mut self, addr: u32, size: usize) -> u32 {
        if !self.enabled() {
            return 0;
        }
        if addr == DEV9_R_REV {
            return u32::from(REVISION);
        }
        let offset = addr.wrapping_sub(DEV9_BASE) & 0xffff;
        match (offset, size) {
            (..speed::END, 4) => self.reg32(offset),
            (..speed::END, 1) => u32::from(self.speed_read(offset) as u8),
            (..speed::END, _) => u32::from(self.speed_read(offset)),
            (..smap::END, 1) => u32::from(self.smap_read8(offset)),
            (..smap::END, 2) => u32::from(self.smap_read16(offset)),
            (..smap::END, _) => self.smap_read32(offset),
            // Flash and the rest: not modelled.
            _ => 0,
        }
    }

    /// Writes the low `size` (1, 2 or 4) bytes of `value` at IOP address
    /// `addr`.
    pub fn write(&mut self, addr: u32, value: u32, size: usize) {
        if !self.enabled() || addr == DEV9_R_REV {
            return;
        }
        let offset = addr.wrapping_sub(DEV9_BASE) & 0xffff;
        match (offset, size) {
            (..speed::END, 4) => self.set_reg32(offset, value),
            (..speed::END, _) => self.speed_write(offset, value as u16, size),
            (..smap::END, 1) => self.smap_write8(offset, value as u8),
            (..smap::END, 2) => self.smap_write16(offset, value as u16),
            (..smap::END, _) => self.smap_write32(offset, value),
            _ => {}
        }
    }

    /// Whether an enabled interrupt cause was raised since the last call:
    /// the owner then raises the IOP DEV9 interrupt.
    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.irq_pending) && self.irq_cause & self.irq_mask != 0
    }

    /// Sets interrupt `cause` bits.
    fn raise(&mut self, cause: u16) {
        self.irq_cause |= cause;
        self.irq_pending = true;
    }

    /// Whether a DMA channel 8 transfer would complete now: the adapter is
    /// present and the channel serves the SMAP (the hard disk, absent,
    /// never completes it).
    pub fn dma_ready(&self) -> bool {
        self.enabled() && self.reg16(speed::DMA_CTRL) & speed::DMA_TO_SMAP != 0
    }

    /// DMA channel 8, IOP RAM → device: the SMAP transmit FIFO takes
    /// `data` if its DMA is enabled. Returns whether the channel completes
    /// ([`dma_ready`](Self::dma_ready)).
    pub fn dma_write(&mut self, data: &[u8]) -> bool {
        if !self.dma_ready() {
            return false;
        }
        self.smap_dma_write(data);
        true
    }

    /// DMA channel 8, device → IOP RAM: fills `data` from the SMAP receive
    /// FIFO if its DMA is enabled (else leaves it alone). Returns whether
    /// the channel completes ([`dma_ready`](Self::dma_ready)).
    pub fn dma_read(&mut self, data: &mut [u8]) -> bool {
        if !self.dma_ready() {
            return false;
        }
        self.smap_dma_read(data);
        true
    }

    /// Moves frames from the backend into the receive FIFO while it has
    /// room. Call between IOP slices.
    pub fn poll(&mut self) {
        let Some(backend) = self.backend.as_mut() else { return };
        while let Some(frame) = backend.recv() {
            let for_us = frame.len() >= 12
                && frame.len() <= MAX_FRAME
                && (frame[..6] == self.mac || frame[..6] == [0xff; 6])
                && frame[6..12] != self.mac;
            if for_us {
                if self.rx_backlog.len() == RX_BACKLOG {
                    self.rx_backlog.pop_front();
                }
                self.rx_backlog.push_back(frame);
            }
        }
        while self.rx_can_receive() {
            let Some(frame) = self.rx_backlog.front() else { break };
            let frame = frame.clone();
            if !self.rx_receive(&frame) {
                break; // no free descriptor: retry later
            }
            self.rx_backlog.pop_front();
        }
    }

    /// Hands `frame` to the PS2 now, as if received (PINE
    /// `MsgNetInject`). Fails if the adapter is absent, the frame is not
    /// 1–1514 bytes, or the receive FIFO has no room.
    pub fn inject_rx(&mut self, frame: &[u8]) -> bool {
        self.enabled()
            && (1..=MAX_FRAME).contains(&frame.len())
            && self.rx_can_receive()
            && self.rx_receive(frame)
    }

    /// Sends `frame` out as if the PS2 sent it (PINE `MsgNetInjectTx`).
    /// Fails if the adapter is absent or the frame is not 1–1514 bytes.
    pub fn inject_tx(&mut self, frame: &[u8]) -> bool {
        if !self.enabled() || !(1..=MAX_FRAME).contains(&frame.len()) {
            return false;
        }
        self.transmit(frame);
        true
    }

    /// Sends a frame from the PS2 to the backend.
    fn transmit(&mut self, frame: &[u8]) {
        self.capture.record(CaptureDirection::Tx, frame);
        // IPv4 from the PS2: remember its address.
        if frame.len() >= 34 && frame[12..14] == [0x08, 0x00] && frame[26..30] != [0; 4] {
            self.ip.copy_from_slice(&frame[26..30]);
        }
        if let Some(backend) = self.backend.as_mut() {
            backend.send(frame);
        }
    }

    fn speed_read(&mut self, offset: u32) -> u16 {
        match offset {
            speed::R_20 => 1,
            speed::INTR_STAT => self.irq_cause,
            speed::INTR_MASK => self.irq_mask,
            speed::PIO_DATA => self.eeprom.read_data(),
            speed::REV_1 => 0,
            speed::REV_2 => speed::REVISION,
            speed::REV_3 => speed::CAPS_SMAP,
            // No hard disk module.
            speed::R_0E => 0,
            _ => self.reg16(offset & !1) >> (8 * (offset & 1)),
        }
    }

    fn speed_write(&mut self, offset: u32, value: u16, size: usize) {
        match offset {
            speed::R_20 => {}
            speed::INTR_STAT => self.irq_cause = value,
            speed::INTR_MASK => {
                // Unmasking a pending cause interrupts.
                if value != self.irq_mask && (self.irq_mask | value) & self.irq_cause != 0 {
                    self.irq_pending = true;
                }
                self.irq_mask = value;
            }
            speed::PIO_DIR => self.eeprom.write_direction(value),
            speed::PIO_DATA => self.eeprom.write_data(value),
            _ if size == 1 => self.regs[offset as usize] = value as u8,
            _ => self.set_reg16(offset, value),
        }
    }

    fn reg16(&self, offset: u32) -> u16 {
        let at = offset as usize & 0xfffe;
        u16::from_le_bytes([self.regs[at], self.regs[at + 1]])
    }

    fn set_reg16(&mut self, offset: u32, value: u16) {
        let at = offset as usize & 0xfffe;
        self.regs[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn reg32(&self, offset: u32) -> u32 {
        let at = offset as usize & 0xfffc;
        u32::from_le_bytes(self.regs[at..at + 4].try_into().expect("4 bytes"))
    }

    fn set_reg32(&mut self, offset: u32, value: u32) {
        let at = offset as usize & 0xfffc;
        self.regs[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests;
