//! The SMAP network adapter: buffer descriptors, FIFOs and the EMAC3.
//!
//! Offsets are from [`crate::DEV9_BASE`]. A frame is sent when the driver
//! writes `TxMODE0` with "get new packet": every ready transmit descriptor
//! names a frame in the transmit FIFO. A received frame goes into the
//! receive FIFO (padded to 4 bytes) under the next empty receive
//! descriptor, which then points at it (`0x4000` + FIFO offset).
//!
//! EMAC3 registers are 32-bit but accessed as two halves, the high half of
//! the value at the lower address; writing the second half applies the
//! register.

use crate::{CaptureDirection, Dev9, MAX_FRAME};

/// Size of each FIFO.
pub(crate) const FIFO_SIZE: usize = 16 * 1024;
const FIFO_MASK: usize = FIFO_SIZE - 1;
/// End of the SMAP registers (the flash interface follows).
pub(crate) const END: u32 = 0x4800;

const BD_MODE: u32 = 0x102;
const BD_SWAP: u8 = 1 << 0;
const INTR_CLR: u32 = 0x128;

const TXFIFO_CTRL: u32 = 0x1000;
const TXFIFO_WR_PTR: u32 = 0x1004;
const TXFIFO_SIZE: u32 = 0x1008;
const TXFIFO_FRAME_CNT: u32 = 0x100c;
const TXFIFO_FRAME_INC: u32 = 0x1010;
const TXFIFO_DATA: u32 = 0x1100;
const RXFIFO_CTRL: u32 = 0x1030;
const RXFIFO_RD_PTR: u32 = 0x1034;
const RXFIFO_SIZE: u32 = 0x1038;
const RXFIFO_FRAME_CNT: u32 = 0x103c;
const RXFIFO_FRAME_DEC: u32 = 0x1040;
const RXFIFO_DATA: u32 = 0x1200;
/// `*FIFO_CTRL` bits.
const FIFO_RESET: u8 = 1 << 0;
const FIFO_DMA_ENABLE: u8 = 1 << 1;

const EMAC3_BASE: u32 = 0x2000;
const EMAC3_END: u32 = 0x2070;
const EMAC3_MODE0: u32 = 0x00;
const EMAC3_TXMODE0: u32 = 0x08;
const EMAC3_STA_CTRL: u32 = 0x5c;
/// `MODE0` bits.
const MODE0_RXMAC_IDLE: u32 = 1 << 31;
const MODE0_TXMAC_IDLE: u32 = 1 << 30;
const MODE0_SOFT_RESET: u32 = 1 << 29;
/// `TxMODE0`: get new packet (channel 0).
const TXMODE0_GNP_0: u32 = 1 << 31;
/// `STA_CTRL` bits (PHY access).
const STA_OP_COMPLETE: u32 = 1 << 15;
const STA_READ: u32 = 1 << 12;
const STA_WRITE: u32 = 2 << 12;
const STA_REG_MASK: u32 = 0x1f;

const BD_TX_BASE: u32 = 0x3000;
const BD_RX_BASE: u32 = 0x3200;
const BD_END: u32 = 0x3400;
const BD_COUNT: usize = 64;
/// Transmit descriptor: ready to send (set by the driver).
const BD_TX_READY: u16 = 1 << 15;
/// Receive descriptor: free for a frame (set by the driver).
const BD_RX_EMPTY: u16 = 1 << 15;

/// Interrupt causes (`SPD_R_INTR_STAT`).
const INTR_RXEND: u16 = 1 << 5;
const INTR_TXEND: u16 = 1 << 4;
const INTR_TXDNV: u16 = 1 << 2;

/// PHY registers and status bits (DP83846A).
const PHY_BMCR: usize = 0x00;
const PHY_BMSR: usize = 0x01;
const PHY_IDR1: usize = 0x02;
const PHY_IDR2: usize = 0x03;
const PHY_STS: usize = 0x10;
const BMCR_RESET: u16 = 1 << 15;
const BMSR_LINK: u16 = 1 << 2;
const BMSR_AUTONEG_DONE: u16 = 1 << 5;
const STS_LINK: u16 = 1 << 0;
const STS_FULL_DUPLEX: u16 = 1 << 2;
const STS_AUTONEG_DONE: u16 = 1 << 4;

/// A buffer descriptor (host order).
#[derive(Debug, Clone, Copy)]
struct Descriptor {
    status: u16,
    length: u16,
    pointer: u16,
}

impl Dev9 {
    /// Power-on state: FIFOs empty, every receive descriptor free, the PHY
    /// identifying as a DP83846A.
    pub(crate) fn smap_reset(&mut self) {
        self.reset_tx_fifo();
        self.reset_rx_fifo();
        for n in 0..BD_COUNT {
            let at = BD_RX_BASE + 8 * n as u32;
            self.set_reg16(at, BD_RX_EMPTY);
            self.set_reg16(at + 4, 0);
        }
        self.phy[PHY_IDR1] = 0x2000;
        self.phy[PHY_IDR2] = 0x5c23;
    }

    fn reset_tx_fifo(&mut self) {
        self.tx_bd = 0;
        self.regs[TXFIFO_FRAME_CNT as usize] = 0;
        self.set_reg32(TXFIFO_WR_PTR, 0);
        self.set_reg32(TXFIFO_SIZE, FIFO_SIZE as u32);
    }

    fn reset_rx_fifo(&mut self) {
        self.rx_bd = 0;
        self.rx_write = 0;
        self.regs[RXFIFO_FRAME_CNT as usize] = 0;
        self.set_reg32(RXFIFO_RD_PTR, 0);
        self.set_reg32(RXFIFO_SIZE, FIFO_SIZE as u32);
    }

    fn descriptor(&self, base: u32, index: usize) -> Descriptor {
        let at = base + 8 * index as u32;
        Descriptor {
            status: self.reg16(at),
            length: self.reg16(at + 4),
            pointer: self.reg16(at + 6),
        }
    }

    fn set_descriptor(&mut self, base: u32, index: usize, descriptor: Descriptor) {
        let at = base + 8 * index as u32;
        self.set_reg16(at, descriptor.status);
        self.set_reg16(at + 4, descriptor.length);
        self.set_reg16(at + 6, descriptor.pointer);
    }

    pub(crate) fn smap_read8(&mut self, offset: u32) -> u8 {
        match offset {
            BD_MODE => u8::from(self.bd_swap),
            _ => self.regs[offset as usize],
        }
    }

    pub(crate) fn smap_read16(&mut self, offset: u32) -> u16 {
        let value = self.reg16(offset);
        if (BD_TX_BASE..BD_END).contains(&offset) && self.bd_swap {
            value.swap_bytes()
        } else {
            value
        }
    }

    pub(crate) fn smap_read32(&mut self, offset: u32) -> u32 {
        match offset {
            EMAC3_BASE..EMAC3_END => {
                u32::from(self.smap_read16(offset)) | u32::from(self.smap_read16(offset + 2)) << 16
            }
            RXFIFO_DATA => {
                let read = self.reg32(RXFIFO_RD_PTR) as usize & FIFO_MASK;
                let word = fifo_word(&self.rx_fifo, read);
                self.set_reg32(RXFIFO_RD_PTR, ((read + 4) & FIFO_MASK) as u32);
                word
            }
            _ => self.reg32(offset),
        }
    }

    pub(crate) fn smap_write8(&mut self, offset: u32, value: u8) {
        let at = offset as usize;
        match offset {
            TXFIFO_FRAME_INC => {
                self.regs[TXFIFO_FRAME_CNT as usize] =
                    self.regs[TXFIFO_FRAME_CNT as usize].wrapping_add(1);
            }
            RXFIFO_FRAME_DEC => {
                self.regs[at] = value;
                self.regs[RXFIFO_FRAME_CNT as usize] =
                    self.regs[RXFIFO_FRAME_CNT as usize].wrapping_sub(1);
            }
            TXFIFO_CTRL => {
                if value & FIFO_RESET != 0 {
                    self.reset_tx_fifo();
                }
                self.regs[at] = value & !FIFO_RESET;
            }
            RXFIFO_CTRL => {
                if value & FIFO_RESET != 0 {
                    self.reset_rx_fifo();
                }
                self.regs[at] = value & !FIFO_RESET;
            }
            BD_MODE => self.bd_swap = value & BD_SWAP != 0,
            _ => self.regs[at] = value,
        }
    }

    pub(crate) fn smap_write16(&mut self, offset: u32, value: u16) {
        match offset {
            BD_TX_BASE..BD_END => {
                self.set_reg16(offset, if self.bd_swap { value.swap_bytes() } else { value });
            }
            INTR_CLR => self.irq_cause &= !value,
            EMAC3_BASE..EMAC3_END => {
                self.set_reg16(offset, value);
                if offset & 2 != 0 {
                    self.emac3_write(offset & !3);
                }
            }
            _ => self.set_reg16(offset, value),
        }
    }

    pub(crate) fn smap_write32(&mut self, offset: u32, value: u32) {
        match offset {
            EMAC3_BASE..EMAC3_END => {
                self.smap_write16(offset, value as u16);
                self.smap_write16(offset + 2, (value >> 16) as u16);
            }
            TXFIFO_DATA => {
                let write = self.reg32(TXFIFO_WR_PTR) as usize & FIFO_MASK;
                set_fifo_word(&mut self.tx_fifo, write, value);
                self.set_reg32(TXFIFO_WR_PTR, ((write + 4) & FIFO_MASK) as u32);
            }
            _ => self.set_reg32(offset, value),
        }
    }

    /// Applies EMAC3 register `offset` once both halves are written.
    fn emac3_write(&mut self, offset: u32) {
        let mut value = self.reg32(offset).rotate_left(16);
        match offset - EMAC3_BASE {
            EMAC3_MODE0 => {
                // Soft reset completes at once; the MACs idle.
                value = (value & !MODE0_SOFT_RESET) | MODE0_TXMAC_IDLE | MODE0_RXMAC_IDLE;
                let sta = EMAC3_BASE + EMAC3_STA_CTRL + 2;
                self.set_reg16(sta, self.reg16(sta) | STA_OP_COMPLETE as u16);
            }
            EMAC3_TXMODE0 => {
                self.tx_process();
                value &= !TXMODE0_GNP_0;
            }
            EMAC3_STA_CTRL => value = self.phy_access(value),
            _ => {}
        }
        self.set_reg32(offset, value.rotate_left(16));
    }

    /// Runs a PHY read or write from `STA_CTRL`; returns the new value.
    fn phy_access(&mut self, mut value: u32) -> u32 {
        let reg = (value & STA_REG_MASK) as usize;
        if value & STA_READ != 0 {
            value |= STA_OP_COMPLETE;
            let mut data = self.phy[reg];
            // The link is always up: 100 Mbit/s, full duplex.
            match reg {
                PHY_BMSR => data |= BMSR_LINK | BMSR_AUTONEG_DONE,
                PHY_STS => data |= STS_LINK | STS_FULL_DUPLEX | STS_AUTONEG_DONE,
                _ => {}
            }
            value = (value & 0xffff) | u32::from(data) << 16;
        }
        if value & STA_WRITE != 0 {
            value |= STA_OP_COMPLETE;
            let mut data = (value >> 16) as u16;
            if reg == PHY_BMCR {
                if data & BMCR_RESET != 0 {
                    if let Some(backend) = self.backend.as_mut() {
                        backend.reset();
                    }
                }
                data = (data & !BMCR_RESET) | 1;
            }
            self.phy[reg] = data;
        }
        value
    }

    /// Sends every frame with a ready transmit descriptor.
    fn tx_process(&mut self) {
        let mut sent = 0;
        loop {
            let mut descriptor = self.descriptor(BD_TX_BASE, self.tx_bd);
            if descriptor.status & BD_TX_READY == 0 {
                break;
            }
            let length = usize::from(descriptor.length);
            if length <= MAX_FRAME {
                let start = usize::from(descriptor.pointer.wrapping_sub(0x1000)) & FIFO_MASK;
                let frame: Vec<u8> =
                    (0..length).map(|k| self.tx_fifo[(start + k) & FIFO_MASK]).collect();
                if self.is_detection_frame(&descriptor, start) {
                    // Drivers probe for the adapter with this frame and
                    // expect both interrupts, as PCSX2 provides.
                    self.raise(INTR_RXEND | INTR_TXDNV);
                }
                self.transmit(&frame);
            }
            descriptor.status &= !BD_TX_READY;
            self.set_descriptor(BD_TX_BASE, self.tx_bd, descriptor);
            self.tx_bd = (self.tx_bd + 1) % BD_COUNT;
            let count = &mut self.regs[TXFIFO_FRAME_CNT as usize];
            *count = count.wrapping_sub(1);
            sent += 1;
        }
        self.raise(if sent > 0 { INTR_TXEND } else { INTR_TXDNV });
    }

    /// The adapter-detection frame: `0x5ea` bytes at FIFO offset 0 whose
    /// words count up by 4.
    fn is_detection_frame(&self, descriptor: &Descriptor, start: usize) -> bool {
        descriptor.length == 0x5ea
            && descriptor.pointer == 0x1000
            && (0..0x5ea).step_by(4).all(|k| fifo_word(&self.tx_fifo, start + k) == k as u32)
    }

    /// Whether the receive FIFO can take another frame.
    pub(crate) fn rx_can_receive(&self) -> bool {
        if usize::from(self.regs[RXFIFO_FRAME_CNT as usize]) >= BD_COUNT {
            return false;
        }
        let read = self.reg32(RXFIFO_RD_PTR) as usize;
        let used = self.rx_write.wrapping_sub(read) & FIFO_MASK;
        FIFO_SIZE - used >= MAX_FRAME
    }

    /// Puts `frame` in the receive FIFO under the next descriptor and
    /// raises `RXEND`. Fails if that descriptor is not free.
    pub(crate) fn rx_receive(&mut self, frame: &[u8]) -> bool {
        let mut descriptor = self.descriptor(BD_RX_BASE, self.rx_bd);
        if descriptor.status & BD_RX_EMPTY == 0 {
            return false;
        }
        let start = self.rx_write;
        let padded = frame.len().next_multiple_of(4);
        for k in 0..padded {
            self.rx_fifo[(start + k) & FIFO_MASK] = frame.get(k).copied().unwrap_or(0);
        }
        self.rx_write = (start + padded) & FIFO_MASK;
        descriptor.length = frame.len() as u16;
        descriptor.pointer = 0x4000 + start as u16;
        descriptor.status &= !BD_RX_EMPTY;
        self.set_descriptor(BD_RX_BASE, self.rx_bd, descriptor);
        self.rx_bd = (self.rx_bd + 1) % BD_COUNT;
        let count = &mut self.regs[RXFIFO_FRAME_CNT as usize];
        *count = count.wrapping_add(1);
        self.capture.record(CaptureDirection::Rx, frame);
        self.raise(INTR_RXEND);
        true
    }

    /// DMA into the transmit FIFO, if its DMA is enabled (then disabled).
    pub(crate) fn smap_dma_write(&mut self, data: &[u8]) {
        let ctrl = TXFIFO_CTRL as usize;
        if self.regs[ctrl] & FIFO_DMA_ENABLE == 0 {
            return;
        }
        let mut write = self.reg32(TXFIFO_WR_PTR) as usize & FIFO_MASK;
        for word in data.chunks(4) {
            for (k, &byte) in word.iter().enumerate() {
                self.tx_fifo[(write + k) & FIFO_MASK] = byte;
            }
            write = (write + 4) & FIFO_MASK;
        }
        self.set_reg32(TXFIFO_WR_PTR, write as u32);
        self.regs[ctrl] &= !FIFO_DMA_ENABLE;
    }

    /// DMA out of the receive FIFO, if its DMA is enabled (then disabled).
    pub(crate) fn smap_dma_read(&mut self, data: &mut [u8]) {
        let ctrl = RXFIFO_CTRL as usize;
        if self.regs[ctrl] & FIFO_DMA_ENABLE == 0 {
            return;
        }
        let mut read = self.reg32(RXFIFO_RD_PTR) as usize & FIFO_MASK;
        for word in data.chunks_mut(4) {
            for (k, byte) in word.iter_mut().enumerate() {
                *byte = self.rx_fifo[(read + k) & FIFO_MASK];
            }
            read = (read + 4) & FIFO_MASK;
        }
        self.set_reg32(RXFIFO_RD_PTR, read as u32);
        self.regs[ctrl] &= !FIFO_DMA_ENABLE;
    }
}

/// The little-endian word at `at` in `fifo` (wrapping).
fn fifo_word(fifo: &[u8; FIFO_SIZE], at: usize) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|k| fifo[(at + k) & FIFO_MASK]))
}

fn set_fifo_word(fifo: &mut [u8; FIFO_SIZE], at: usize, value: u32) {
    for (k, byte) in value.to_le_bytes().into_iter().enumerate() {
        fifo[(at + k) & FIFO_MASK] = byte;
    }
}
