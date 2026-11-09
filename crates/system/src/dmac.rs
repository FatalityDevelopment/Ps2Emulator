//! EE DMA controller (DMAC) registers.
//!
//! This models the register file and its interrupt/condition outputs:
//! `INT1` (channel interrupts) and `CPCOND0` (tested by `BC0T`/`BC0F`).
//! Transfers are not performed yet: starting a channel (`CHCR.STR`) is
//! recorded so the frontend can report it.

/// Global register block.
pub const DMAC_BASE: u32 = 0x1000_e000;
const D_CTRL: u32 = 0x1000_e000;
const D_STAT: u32 = 0x1000_e010;
const D_PCR: u32 = 0x1000_e020;
const D_SQWC: u32 = 0x1000_e030;
const D_RBSR: u32 = 0x1000_e040;
const D_RBOR: u32 = 0x1000_e050;
const D_STADR: u32 = 0x1000_e060;
/// `D_ENABLER` (read side of the enable register).
pub const D_ENABLER: u32 = 0x1000_f520;
/// `D_ENABLEW` (write side of the enable register).
pub const D_ENABLEW: u32 = 0x1000_f590;

/// Channel register blocks, in channel-number order.
const CHANNEL_BASES: [u32; 10] = [
    0x1000_8000, // VIF0
    0x1000_9000, // VIF1
    0x1000_a000, // GIF
    0x1000_b000, // IPU_FROM
    0x1000_b400, // IPU_TO
    0x1000_c000, // SIF0
    0x1000_c400, // SIF1
    0x1000_c800, // SIF2
    0x1000_d000, // SPR_FROM
    0x1000_d400, // SPR_TO
];

/// Channel names, for diagnostics.
pub const CHANNEL_NAMES: [&str; 10] =
    ["VIF0", "VIF1", "GIF", "IPU_FROM", "IPU_TO", "SIF0", "SIF1", "SIF2", "SPR_FROM", "SPR_TO"];

/// `D_STAT` bits.
mod stat {
    /// Channel interrupt status (write 1 to clear).
    pub(super) const CIS: u32 = 0x3ff;
    /// Stall, MFIFO empty and bus error status (write 1 to clear).
    pub(super) const SIS_MEIS_BEIS: u32 = 0b111 << 13;
    pub(super) const BEIS: u32 = 1 << 15;
    /// Channel and stall/MFIFO interrupt masks (write 1 to toggle).
    pub(super) const MASKS: u32 = (0x3ff << 16) | (0b11 << 29);
    pub(super) const CIM_SHIFT: u32 = 16;
}

const CHCR_STR: u32 = 1 << 8;
const ENABLE_RESET: u32 = 0x1201;

/// One DMA channel's registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Channel {
    /// Channel control.
    pub chcr: u32,
    /// Memory address.
    pub madr: u32,
    /// Quadword count.
    pub qwc: u32,
    /// Tag address.
    pub tadr: u32,
    /// Tag address stack.
    pub asr: [u32; 2],
    /// Scratchpad address.
    pub sadr: u32,
}

/// DMAC state.
#[derive(Debug, Clone)]
pub struct Dmac {
    ctrl: u32,
    stat: u32,
    pcr: u32,
    sqwc: u32,
    rbsr: u32,
    rbor: u32,
    stadr: u32,
    enable: u32,
    /// Channel registers.
    pub channels: [Channel; 10],
    /// Number of times each channel was started (transfers not emulated).
    pub starts: [u64; 10],
}

impl Default for Dmac {
    fn default() -> Self {
        Self {
            ctrl: 0,
            stat: 0,
            pcr: 0,
            sqwc: 0,
            rbsr: 0,
            rbor: 0,
            stadr: 0,
            enable: ENABLE_RESET,
            channels: [Channel::default(); 10],
            starts: [0; 10],
        }
    }
}

impl Dmac {
    /// State of the EE `INT1` line.
    #[inline]
    pub fn int1(&self) -> bool {
        let channels = self.stat & stat::CIS & (self.stat >> stat::CIM_SHIFT);
        channels != 0 || self.stat & stat::BEIS != 0
    }

    /// State of `CPCOND0`: every channel selected in `D_PCR.CPC` has its
    /// interrupt status set.
    #[inline]
    pub fn cpcond0(&self) -> bool {
        let selected = self.pcr & stat::CIS;
        selected & !self.stat == 0
    }

    /// Whether transfers may run: `D_CTRL.DMAE` set and not suspended by
    /// `D_ENABLER` bit 16.
    pub fn enabled(&self) -> bool {
        self.ctrl & 1 != 0 && self.enable & (1 << 16) == 0
    }

    /// `D_SQWC`: interleave skip (`SQWC`, bits 0..8) and transfer (`TQWC`,
    /// bits 16..24) quadword counts.
    pub(crate) fn sqwc(&self) -> u32 {
        self.sqwc
    }

    /// Flags channel `n` as having finished, as a completed transfer will.
    pub fn complete(&mut self, n: usize) {
        self.channels[n].chcr &= !CHCR_STR;
        self.stat |= 1 << n;
    }

    pub(crate) fn read(&self, addr: u32) -> Option<u32> {
        Some(match addr {
            D_CTRL => self.ctrl,
            D_STAT => self.stat,
            D_PCR => self.pcr,
            D_SQWC => self.sqwc,
            D_RBSR => self.rbsr,
            D_RBOR => self.rbor,
            D_STADR => self.stadr,
            D_ENABLER => self.enable,
            _ => {
                let (n, register) = channel_register(addr)?;
                let channel = &self.channels[n];
                match register {
                    0x00 => channel.chcr,
                    0x10 => channel.madr,
                    0x20 => channel.qwc,
                    0x30 => channel.tadr,
                    0x40 => channel.asr[0],
                    0x50 => channel.asr[1],
                    0x80 => channel.sadr,
                    _ => return None,
                }
            }
        })
    }

    pub(crate) fn write(&mut self, addr: u32, value: u32) -> bool {
        match addr {
            D_CTRL => self.ctrl = value,
            D_STAT => {
                let cleared = self.stat & !(value & (stat::CIS | stat::SIS_MEIS_BEIS));
                self.stat = cleared ^ (value & stat::MASKS);
            }
            D_PCR => self.pcr = value,
            D_SQWC => self.sqwc = value,
            D_RBSR => self.rbsr = value,
            D_RBOR => self.rbor = value,
            D_STADR => self.stadr = value,
            D_ENABLEW => self.enable = value,
            _ => {
                let Some((n, register)) = channel_register(addr) else { return false };
                let channel = &mut self.channels[n];
                match register {
                    0x00 => {
                        if value & CHCR_STR != 0 && channel.chcr & CHCR_STR == 0 {
                            self.starts[n] += 1;
                        }
                        channel.chcr = value;
                    }
                    0x10 => channel.madr = value,
                    0x20 => channel.qwc = value & 0xffff,
                    0x30 => channel.tadr = value,
                    0x40 => channel.asr[0] = value,
                    0x50 => channel.asr[1] = value,
                    0x80 => channel.sadr = value & 0x3ff0,
                    _ => return false,
                }
            }
        }
        true
    }
}

/// Maps a channel register address to (channel, register offset).
fn channel_register(addr: u32) -> Option<(usize, u32)> {
    let base = addr & !0xff;
    let n = CHANNEL_BASES.iter().position(|&b| b == base)?;
    Some((n, addr & 0xff))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_clears_status_and_toggles_masks() {
        let mut dmac = Dmac::default();
        dmac.complete(2);
        assert!(!dmac.int1(), "masked");
        dmac.write(D_STAT, 1 << (16 + 2));
        assert!(dmac.int1());
        dmac.write(D_STAT, 1 << 2);
        assert!(!dmac.int1());
        assert_eq!(dmac.read(D_STAT), Some(1 << 18), "mask kept");
    }

    #[test]
    fn cpcond0_follows_selected_channels() {
        let mut dmac = Dmac::default();
        assert!(dmac.cpcond0(), "no channels selected");
        dmac.write(D_PCR, 0b101);
        assert!(!dmac.cpcond0());
        dmac.complete(0);
        dmac.complete(2);
        assert!(dmac.cpcond0());
    }

    #[test]
    fn channel_registers_and_start_tracking() {
        let mut dmac = Dmac::default();
        let gif = CHANNEL_BASES[2];
        dmac.write(gif + 0x10, 0x1234);
        dmac.write(gif, CHCR_STR);
        assert_eq!(dmac.read(gif + 0x10), Some(0x1234));
        assert_eq!(dmac.starts[2], 1);
        assert_eq!(dmac.read(D_ENABLER), Some(ENABLE_RESET));
    }
}
