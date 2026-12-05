//! DEV9: the expansion-bay device. The SPEED chip at IOP `0x1000_0000`
//! hosts the network adapter (SMAP: an IBM EMAC3 Ethernet MAC with a
//! National DP83846A PHY), the serial EEPROM holding its MAC address, the
//! ATA interface of the adapter's hard disk ([`Ata`]) and (not modelled)
//! flash.
//!
//! Follows PCSX2's DEV9 (`DEV9.cpp`, `smap.cpp`):
//!
//! - `SPEED` registers: revision and capabilities (the network adapter
//!   when connected, and the ATA interface: as PCSX2 says, the expansion
//!   bay always reports it, and with no drive its status reads `0xFF7F`),
//!   the interrupt cause and mask, the EEPROM's PIO pins, and the 8 KiB
//!   DMA FIFO between DMA channel 8 and the hard disk (`XFR_CTRL`,
//!   `IF_CTRL`, `DBUF_STAT`);
//! - SMAP: 64 transmit and 64 receive buffer descriptors, 16 KiB transmit
//!   and receive FIFOs filled by PIO or IOP DMA channel 8, and the EMAC3
//!   registers (soft reset, transmit request, PHY access through
//!   `STA_CTRL`, with the link always up at 100 Mbit/s full duplex).
//!
//! Frames go to and come from a [`NetBackend`]. With neither a backend nor
//! a hard disk the adapter is absent: every register reads 0, as in PCSX2
//! with networking and the hard disk off.
//! [`Capture`] counts and captures the traffic for tools.
//!
//! The owner (`ps2-system`) maps [`DEV9_BASE`]`..`[`DEV9_END`] and
//! [`DEV9_R_REV`] on the IOP bus, runs DMA channel 8 through
//! [`Dev9::dma_write`] / [`Dev9::dma_read`], calls [`Dev9::poll`] between
//! IOP slices and raises the IOP DEV9 interrupt when
//! [`Dev9::take_interrupt`] says so.

mod ata;
mod capture;
mod dissect;
mod eeprom;
pub mod hddfs;
mod smap;

use std::{collections::VecDeque, fmt};

pub use ata::{Ata, Disk, SECTOR};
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
    /// `REV_3`: the ATA interface (always reported by the expansion bay).
    pub(crate) const CAPS_ATA: u16 = 1 << 1;
    /// `R_0E`: the hard disk module is in.
    pub(crate) const HDD_MODULE: u16 = 0x0002;
    pub(crate) const XFR_CTRL: u32 = 0x32;
    pub(crate) const DBUF_STAT: u32 = 0x38;
    pub(crate) const IF_CTRL: u32 = 0x64;
    pub(crate) const PIO_MODE: u32 = 0x70;
    pub(crate) const MDMA_MODE: u32 = 0x72;
    pub(crate) const UDMA_MODE: u32 = 0x74;
    /// `XFR_CTRL`: the IOP writes to the FIFO (else reads from it).
    pub(crate) const XFR_WRITE: u16 = 1 << 0;
    /// `XFR_CTRL`: IOP ↔ FIFO DMA enabled.
    pub(crate) const XFR_DMAEN: u16 = 1 << 7;
    /// `IF_CTRL`: the drive writes to the FIFO (an ATA read).
    pub(crate) const IF_READ: u16 = 1 << 1;
    /// `IF_CTRL`: drive ↔ FIFO DMA enabled.
    pub(crate) const IF_ATA_DMAEN: u16 = 1 << 2;
    /// `IF_CTRL`: the drive's reset line, active low.
    pub(crate) const IF_HDD_RESET: u16 = 1 << 6;
    /// `IF_CTRL`: reset the ATA interface.
    pub(crate) const IF_ATA_RESET: u16 = 1 << 7;
    /// FIFO blocks of 512 bytes.
    pub(crate) const DBUF_BLOCKS: usize = 0x10;
    pub(crate) const FIFO_BYTES: usize = DBUF_BLOCKS * 512;
    pub(crate) const DBUF_STAT_1: u16 = 1 << 5;
    pub(crate) const DBUF_STAT_2: u16 = 1 << 6;
    pub(crate) const DBUF_STAT_FULL: u16 = 1 << 7;
    pub(crate) const DBUF_RESET_READ: u16 = 1 << 0;
    pub(crate) const DBUF_RESET_WRITE: u16 = 1 << 1;
    /// Interrupt causes: the drive's INTRQ and the FIFO's state.
    pub(crate) const INTR_ATA: u16 = 1 << 0;
    pub(crate) const INTR_FIFO_DATA: u16 = 1 << 1;
    pub(crate) const INTR_FIFO_EMPTY: u16 = 1 << 14;
    pub(crate) const INTR_FIFO_FULL: u16 = 1 << 15;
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
    /// The hard disk on the adapter's ATA interface.
    ata: Option<Ata>,
    /// The SPEED's DMA FIFO, a ring counted by bytes written and read.
    fifo: Box<[u8; speed::FIFO_BYTES]>,
    fifo_written: usize,
    fifo_read: usize,
    xfr_ctrl: u16,
    if_ctrl: u16,
    /// A channel 8 transfer to or from the hard disk under way.
    iop_dma: Option<IopDma>,
    /// Frames for the PS2 waiting for room in the receive FIFO.
    rx_backlog: VecDeque<Vec<u8>>,
    mac: [u8; 6],
    /// The PS2's IPv4 address, as seen in the frames it sends.
    ip: [u8; 4],
    /// Traffic counters and the capture queue.
    pub capture: Capture,
}

/// The adapter's state. The network backend, the capture and the hard
/// disk image are the host's: a drive's registers are loaded into the drive
/// attached here, if any.
impl ps2_state::State for Dev9 {
    fn save(&self, w: &mut ps2_state::Writer) {
        self.regs.save(w);
        (self.irq_cause, self.irq_mask, self.irq_pending).save(w);
        self.eeprom.save(w);
        self.phy.save(w);
        (self.bd_swap, self.tx_bd, self.rx_bd, self.rx_write).save(w);
        self.tx_fifo.save(w);
        self.rx_fifo.save(w);
        self.ata.is_some().save(w);
        if let Some(ata) = &self.ata {
            ata.save(w);
        }
        self.fifo.save(w);
        (self.fifo_written, self.fifo_read, self.xfr_ctrl, self.if_ctrl).save(w);
        self.iop_dma.as_ref().map(|dma| (dma.buffer.clone(), dma.done)).save(w);
        self.rx_backlog.save(w);
        self.mac.save(w);
        self.ip.save(w);
    }

    fn load(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        self.regs.load(r)?;
        let mut irq = (0u16, 0u16, false);
        irq.load(r)?;
        (self.irq_cause, self.irq_mask, self.irq_pending) = irq;
        self.eeprom.load(r)?;
        self.phy.load(r)?;
        let mut bd = (false, 0usize, 0usize, 0usize);
        bd.load(r)?;
        (self.bd_swap, self.tx_bd, self.rx_bd, self.rx_write) = bd;
        self.tx_fifo.load(r)?;
        self.rx_fifo.load(r)?;
        let mut had_ata = false;
        had_ata.load(r)?;
        if had_ata {
            match &mut self.ata {
                Some(ata) => ata.load(r)?,
                // No drive here: read past the saved one.
                None => Ata::new(Box::new(std::io::Cursor::new(Vec::new())), 0, None).load(r)?,
            }
        }
        self.fifo.load(r)?;
        let mut fifo = (0usize, 0usize, 0u16, 0u16);
        fifo.load(r)?;
        (self.fifo_written, self.fifo_read, self.xfr_ctrl, self.if_ctrl) = fifo;
        let mut dma: Option<(Vec<u8>, usize)> = None;
        dma.load(r)?;
        self.iop_dma = dma.map(|(buffer, done)| IopDma { buffer, done });
        self.rx_backlog.load(r)?;
        self.mac.load(r)?;
        self.ip.load(r)?;
        Ok(())
    }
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
            ata: None,
            fifo: Box::new([0; speed::FIFO_BYTES]),
            fifo_written: 0,
            fifo_read: 0,
            xfr_ctrl: 0,
            if_ctrl: 0,
            iop_dma: None,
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

    /// Disconnects the network (the adapter stays present while it has a
    /// hard disk); returns the backend.
    pub fn detach(&mut self) -> Option<Box<dyn NetBackend>> {
        self.backend.take()
    }

    /// Whether the network is connected.
    pub fn networked(&self) -> bool {
        self.backend.is_some()
    }

    /// Puts a hard disk on the ATA interface (the adapter is then present).
    pub fn insert_hdd(&mut self, ata: Ata) {
        self.ata = Some(ata);
        self.iop_dma = None;
    }

    /// Takes the hard disk out, with what it had buffered written.
    pub fn eject_hdd(&mut self) -> Option<Ata> {
        self.iop_dma = None;
        self.irq_cause &= !speed::INTR_ATA;
        let mut ata = self.ata.take()?;
        let _ = ata.flush();
        Some(ata)
    }

    /// The hard disk, if one is in.
    pub fn hdd(&self) -> Option<&Ata> {
        self.ata.as_ref()
    }

    /// The hard disk, if one is in.
    pub fn hdd_mut(&mut self) -> Option<&mut Ata> {
        self.ata.as_mut()
    }

    /// Whether the adapter is present (a network backend or a hard disk).
    pub fn enabled(&self) -> bool {
        self.backend.is_some() || self.ata.is_some()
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
        if (ata::reg::BASE..ata::reg::END).contains(&offset) {
            return match size {
                4 => 0,
                1 => u32::from(self.ata_read(offset) as u8),
                _ => u32::from(self.ata_read(offset)),
            };
        }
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
        if (ata::reg::BASE..ata::reg::END).contains(&offset) {
            if size != 4 {
                self.ata_write(offset, value as u16);
            }
            return;
        }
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

    fn dma_to_smap(&self) -> bool {
        self.reg16(speed::DMA_CTRL) & speed::DMA_TO_SMAP != 0
    }

    /// Whether DMA channel 8 has somewhere to go: the SMAP, or the hard
    /// disk's FIFO when a drive is in (with none, as in PCSX2, a transfer
    /// to it never completes).
    pub fn dma_ready(&self) -> bool {
        self.enabled() && (self.dma_to_smap() || self.ata.is_some())
    }

    /// Whether [`dma_write`](Self::dma_write) reads its `data`: false while
    /// a hard disk transfer already holds the channel's bytes.
    pub fn dma_wants_data(&self) -> bool {
        self.dma_to_smap() || self.iop_dma.is_none()
    }

    /// DMA channel 8, IOP RAM → device: the SMAP transmit FIFO takes
    /// `data` if its DMA is enabled; the hard disk's FIFO takes it as the
    /// drive makes room. Returns whether the channel completes.
    pub fn dma_write(&mut self, data: &[u8]) -> bool {
        if !self.dma_ready() {
            return false;
        }
        if self.dma_to_smap() {
            self.smap_dma_write(data);
            return true;
        }
        if self.xfr_ctrl & speed::XFR_WRITE == 0 {
            return false;
        }
        if self.iop_dma.is_none() {
            self.iop_dma = Some(IopDma { buffer: data.to_vec(), done: 0 });
        }
        self.run_fifo();
        self.take_finished_dma().is_some()
    }

    /// DMA channel 8, device → IOP RAM: fills `data` from the SMAP receive
    /// FIFO if its DMA is enabled (else leaves it alone), or from the hard
    /// disk's FIFO once the drive has filled the whole transfer. Returns
    /// whether the channel completes.
    pub fn dma_read(&mut self, data: &mut [u8]) -> bool {
        if !self.dma_ready() {
            return false;
        }
        if self.dma_to_smap() {
            self.smap_dma_read(data);
            return true;
        }
        if self.xfr_ctrl & speed::XFR_WRITE != 0 {
            return false;
        }
        if self.iop_dma.is_none() {
            self.iop_dma = Some(IopDma { buffer: vec![0; data.len()], done: 0 });
        }
        self.run_fifo();
        match self.take_finished_dma() {
            Some(done) => {
                let n = done.buffer.len().min(data.len());
                data[..n].copy_from_slice(&done.buffer[..n]);
                true
            }
            None => false,
        }
    }

    fn take_finished_dma(&mut self) -> Option<IopDma> {
        if self.iop_dma.as_ref().is_some_and(|dma| dma.done == dma.buffer.len()) {
            self.iop_dma.take()
        } else {
            None
        }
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
            speed::REV_3 => speed::CAPS_ATA | if self.networked() { speed::CAPS_SMAP } else { 0 },
            speed::R_0E => speed::HDD_MODULE,
            speed::XFR_CTRL => self.xfr_ctrl,
            speed::IF_CTRL => self.if_ctrl,
            speed::DBUF_STAT => self.dbuf_stat(),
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
            speed::XFR_CTRL => {
                let old = std::mem::replace(&mut self.xfr_ctrl, value);
                if (value ^ old) & speed::XFR_WRITE != 0 || value & speed::XFR_DMAEN != 0 {
                    self.run_fifo();
                }
            }
            speed::DBUF_STAT => {
                if value & speed::DBUF_RESET_READ != 0 {
                    self.fifo_read = 0;
                }
                if value & speed::DBUF_RESET_WRITE != 0 {
                    self.fifo_written = 0;
                }
                if value != 0 {
                    self.fifo_interrupts();
                }
            }
            speed::IF_CTRL => self.write_if_ctrl(value),
            speed::PIO_MODE | speed::MDMA_MODE | speed::UDMA_MODE => self.set_reg16(offset, value),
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

/// A channel 8 transfer between IOP RAM and the hard disk's FIFO: the
/// bytes to write (or read so far) and how many have moved.
#[derive(Debug)]
struct IopDma {
    buffer: Vec<u8>,
    done: usize,
}

/// The hard disk side of the SPEED (PCSX2's `DEV9runFIFO` and friends).
impl Dev9 {
    fn ata_read(&mut self, offset: u32) -> u16 {
        self.ata_sync_in();
        let value = match self.ata.as_mut() {
            Some(ata) => ata.read(offset),
            None if offset == ata::reg::STATUS || offset == ata::reg::CONTROL => {
                ata::absent_status()
            }
            None => 0,
        };
        self.ata_sync_out();
        value
    }

    fn ata_write(&mut self, offset: u32, value: u16) {
        self.ata_sync_in();
        if let Some(ata) = self.ata.as_mut() {
            ata.write(offset, value);
        }
        self.ata_sync_out();
        // A command may have made data ready for the FIFO.
        if self.ata.as_ref().is_some_and(|ata| ata.dma_ready) {
            self.run_fifo();
        }
    }

    /// The drive sees INTRQ as the SPEED has it (software may have cleared
    /// the cause).
    fn ata_sync_in(&mut self) {
        let line = self.irq_cause & speed::INTR_ATA != 0;
        if let Some(ata) = self.ata.as_mut() {
            ata.intrq = line;
        }
    }

    fn ata_sync_out(&mut self) {
        let Some(ata) = self.ata.as_mut() else { return };
        if ata.intrq {
            self.irq_cause |= speed::INTR_ATA;
        } else {
            self.irq_cause &= !speed::INTR_ATA;
        }
        if std::mem::take(&mut ata.raised) {
            self.irq_pending = true;
        }
    }

    fn write_if_ctrl(&mut self, value: u16) {
        let old = std::mem::replace(&mut self.if_ctrl, value);
        if (value ^ old) & speed::IF_READ != 0 || value & speed::IF_ATA_DMAEN != 0 {
            self.run_fifo();
        }
        if value & speed::IF_HDD_RESET == 0 {
            self.ata_sync_in();
            if let Some(ata) = self.ata.as_mut() {
                ata.hard_reset();
            }
            self.ata_sync_out();
        }
        if value & speed::IF_ATA_RESET != 0 {
            self.if_ctrl = 0x001a;
            self.set_reg16(speed::PIO_MODE, 0x24);
            self.set_reg16(speed::MDMA_MODE, 0x45);
            self.set_reg16(speed::UDMA_MODE, 0x83);
        }
    }

    fn unread(&self) -> usize {
        self.fifo_written.wrapping_sub(self.fifo_read)
    }

    fn dbuf_stat(&self) -> u16 {
        let count = (self.unread() / 512) as u16;
        let max = speed::DBUF_BLOCKS as u16;
        let mut stat = if self.xfr_ctrl & speed::XFR_WRITE != 0 {
            (max - count.min(max))
                | if count == 0 { speed::DBUF_STAT_1 } else { 0 }
                | if count > 0 { speed::DBUF_STAT_2 } else { 0 }
        } else {
            count
                | if count < max { speed::DBUF_STAT_1 } else { 0 }
                | if count == 0 { speed::DBUF_STAT_2 } else { 0 }
        };
        if count == max {
            stat |= speed::DBUF_STAT_FULL;
        }
        stat
    }

    /// Moves data between IOP RAM, the FIFO and the drive, each as far as
    /// the FIFO allows, in the order the transfer's direction needs.
    fn run_fifo(&mut self) {
        let iop_write = self.xfr_ctrl & speed::XFR_WRITE != 0;
        let hdd_read = self.if_ctrl & speed::IF_READ != 0;
        let iop = self.iop_dma.is_some() && self.xfr_ctrl & speed::XFR_DMAEN != 0;
        let hdd = |dev9: &Self| {
            dev9.ata.as_ref().is_some_and(|ata| ata.dma_ready)
                && dev9.if_ctrl & speed::IF_ATA_DMAEN != 0
        };
        self.ata_sync_in();
        if iop_write {
            if iop {
                self.iop_to_fifo();
            }
            if hdd(self) && !hdd_read {
                self.fifo_to_hdd();
            }
        } else {
            if hdd(self) && hdd_read {
                self.hdd_to_fifo();
            }
            if iop {
                self.fifo_to_iop();
                if hdd(self) && hdd_read {
                    self.hdd_to_fifo();
                }
            }
        }
        self.ata_sync_out();
        self.fifo_interrupts();
    }

    fn hdd_to_fifo(&mut self) {
        let mut space = speed::FIFO_BYTES - self.unread();
        let Some(ata) = self.ata.as_mut() else { return };
        while space > 0 {
            let base = self.fifo_written % speed::FIFO_BYTES;
            let run = space.min(speed::FIFO_BYTES - base);
            let moved = ata.dma_to_fifo(&mut self.fifo[base..base + run]);
            self.fifo_written = self.fifo_written.wrapping_add(moved);
            space -= moved;
            if moved < run {
                break;
            }
        }
    }

    fn fifo_to_hdd(&mut self) {
        let Some(ata) = self.ata.as_mut() else { return };
        let mut unread = self.fifo_written.wrapping_sub(self.fifo_read);
        while unread > 0 {
            let base = self.fifo_read % speed::FIFO_BYTES;
            let run = unread.min(speed::FIFO_BYTES - base);
            let moved = ata.dma_from_fifo(&self.fifo[base..base + run]);
            self.fifo_read = self.fifo_read.wrapping_add(moved);
            unread -= moved;
            if moved < run {
                break;
            }
        }
    }

    fn fifo_to_iop(&mut self) {
        let Some(dma) = self.iop_dma.as_mut() else { return };
        let n = (dma.buffer.len() - dma.done).min(self.fifo_written.wrapping_sub(self.fifo_read));
        for k in 0..n {
            dma.buffer[dma.done + k] = self.fifo[(self.fifo_read + k) % speed::FIFO_BYTES];
        }
        dma.done += n;
        self.fifo_read = self.fifo_read.wrapping_add(n);
    }

    fn iop_to_fifo(&mut self) {
        let unread = self.unread();
        let Some(dma) = self.iop_dma.as_mut() else { return };
        let n = (dma.buffer.len() - dma.done).min(speed::FIFO_BYTES - unread);
        for k in 0..n {
            self.fifo[(self.fifo_written + k) % speed::FIFO_BYTES] = dma.buffer[dma.done + k];
        }
        dma.done += n;
        self.fifo_written = self.fifo_written.wrapping_add(n);
    }

    /// The FIFO's interrupt causes: data, empty and full.
    fn fifo_interrupts(&mut self) {
        let unread = self.unread();
        if unread == 0 {
            self.irq_cause &= !speed::INTR_FIFO_DATA;
            if self.irq_cause & speed::INTR_FIFO_EMPTY == 0 {
                self.raise(speed::INTR_FIFO_EMPTY);
            }
        } else {
            self.irq_cause &= !speed::INTR_FIFO_EMPTY;
            if self.irq_cause & speed::INTR_FIFO_DATA == 0 {
                self.raise(speed::INTR_FIFO_DATA);
            }
        }
        if unread == speed::FIFO_BYTES {
            if self.irq_cause & speed::INTR_FIFO_FULL == 0 {
                self.raise(speed::INTR_FIFO_FULL);
            }
        } else {
            self.irq_cause &= !speed::INTR_FIFO_FULL;
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ata_tests;
