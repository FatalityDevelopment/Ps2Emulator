//! EE DMA controller (DMAC) registers.
//!
//! This models the register file and its interrupt/condition outputs:
//! `INT1` (channel, stall, MFIFO-empty and bus-error interrupts) and
//! `CPCOND0` (tested by `BC0T`/`BC0F`), plus the MFIFO ring buffer
//! (`D_CTRL.MFD`, `D_RBOR`, `D_RBSR`) and stall control (`D_CTRL.STS`/`STD`,
//! `D_STADR`). The transfers themselves live in the
//! per-channel modules; starting a channel (`CHCR.STR`) is also counted so
//! the frontend can report it.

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

/// DMAC extension page (`0x1000_f500..0x1000_f600`): besides `D_ENABLER`
/// and `D_ENABLEW` its registers just hold what is written (as in PCSX2).
const EXT_BASE: u32 = 0x1000_f500;
const EXT_END: u32 = 0x1000_f600;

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

/// Channels whose transfers are emulated (SIF2, the PS1-mode GPU link, is not).
pub const CHANNEL_EMULATED: [bool; 10] =
    [true, true, true, true, true, true, true, false, true, true];

/// `D_STAT` bits.
mod stat {
    /// Channel interrupt status (write 1 to clear).
    pub(super) const CIS: u32 = 0x3ff;
    /// Stall, MFIFO empty and bus error status (write 1 to clear).
    pub(super) const SIS_MEIS_BEIS: u32 = 0b111 << 13;
    /// Stall: a drain channel waits for the stall source (`D_STADR`).
    pub(super) const SIS: u32 = 1 << 13;
    /// MFIFO empty: the drain channel caught up with `SPR_FROM`.
    pub(super) const MEIS: u32 = 1 << 14;
    pub(super) const BEIS: u32 = 1 << 15;
    /// Status bits gated by a mask 16 bits above them (`CIM`, `SIM`, `MEIM`).
    pub(super) const MASKABLE: u32 = CIS | (0b11 << 13);
    /// Channel and stall/MFIFO interrupt masks (write 1 to toggle).
    pub(super) const MASKS: u32 = (0x3ff << 16) | (0b11 << 29);
    pub(super) const MASK_SHIFT: u32 = 16;
}

/// `D_CTRL.MFD` (bits 2..4): which channel drains the MFIFO.
const CTRL_MFD_SHIFT: u32 = 2;
const MFD_VIF1: u32 = 2;
const MFD_GIF: u32 = 3;
/// `D_CTRL.STS` (bits 4..6): the stall source channel (SIF0, SPR_FROM,
/// IPU_FROM), which publishes its `MADR` in `D_STADR`.
const CTRL_STS_SHIFT: u32 = 4;
const STALL_SOURCES: [Option<usize>; 4] = [None, Some(5), Some(8), Some(3)];
/// `D_CTRL.STD` (bits 6..8): the stall drain channel (VIF1, GIF, SIF1),
/// which may not read past `D_STADR`.
const CTRL_STD_SHIFT: u32 = 6;
const STALL_DRAINS: [Option<usize>; 4] = [None, Some(1), Some(2), Some(6)];
/// `CHCR.MOD` normal mode and the `CNTS`/`REFS` tag IDs (in `CHCR.TAG`).
const MODE_NORMAL: u32 = 0;
const TAG_CNTS: u32 = 0;
const TAG_REFS: u32 = 4;

/// `D_RBOR`/`D_RBSR` hold quadword-aligned physical addresses.
const RING_ADDR_MASK: u32 = 0x7fff_fff0;

/// The MFIFO ring buffer: `D_RBOR` is its base, `D_RBSR` the offset mask
/// (size − 16). `SPR_FROM` fills it and the drain channel (VIF1 or GIF)
/// reads tags and data from it in source-chain mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ring {
    base: u32,
    mask: u32,
}

impl Ring {
    /// Folds `addr` into the ring: `base + (addr & mask)`.
    pub(crate) fn wrap(self, addr: u32) -> u32 {
        self.base.wrapping_add(addr & self.mask)
    }

    /// Whether `addr` lies inside the ring.
    pub(crate) fn contains(self, addr: u32) -> bool {
        addr.wrapping_sub(self.base) <= self.mask
    }

    /// Quadwords written by `SPR_FROM` (now at `fill`) that the drain (at
    /// `drain`) has not read yet. Equal addresses mean empty.
    pub(crate) fn queued(self, drain: u32, fill: u32) -> u32 {
        (fill.wrapping_sub(drain) & self.mask) / 16
    }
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
    /// Other registers of the extension page, one per quadword.
    ext: [u32; 16],
    /// Channel registers.
    pub channels: [Channel; 10],
    /// Number of times each channel was started (`STR` going from 0 to 1).
    /// Also tells a paused transfer from a new one (see `mfifo::ChainState`).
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
            ext: [0; 16],
            channels: [Channel::default(); 10],
            starts: [0; 10],
        }
    }
}

ps2_state::fields!(Channel { chcr, madr, qwc, tadr, asr, sadr });
ps2_state::fields!(Dmac {
    ctrl,
    stat,
    pcr,
    sqwc,
    rbsr,
    rbor,
    stadr,
    enable,
    ext,
    channels,
    starts
});

impl Dmac {
    /// State of the EE `INT1` line.
    #[inline]
    pub fn int1(&self) -> bool {
        let pending = self.stat & stat::MASKABLE & (self.stat >> stat::MASK_SHIFT);
        pending != 0 || self.stat & stat::BEIS != 0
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

    /// The MFIFO ring and the channel draining it (`VIF1` or `GIF`), if
    /// `D_CTRL.MFD` selects one.
    pub(crate) fn mfifo(&self) -> Option<(usize, Ring)> {
        let drain = match (self.ctrl >> CTRL_MFD_SHIFT) & 3 {
            MFD_VIF1 => 1,
            MFD_GIF => 2,
            _ => return None,
        };
        Some((drain, Ring { base: self.rbor & RING_ADDR_MASK, mask: self.rbsr & RING_ADDR_MASK }))
    }

    /// Raises `D_STAT.MEIS`: the MFIFO drain found the ring empty.
    pub(crate) fn mfifo_empty(&mut self) {
        self.stat |= stat::MEIS;
    }

    /// Stall control, source side: if `D_CTRL.STS` selects channel `n` and
    /// it runs in normal/interleave mode or under a `CNTS` tag, its `MADR`
    /// becomes `D_STADR` (PCSX2 `SPR.cpp`, `Sif0.cpp`, `IPUdma.cpp`).
    pub(crate) fn update_stall_address(&mut self, n: usize) {
        if STALL_SOURCES[((self.ctrl >> CTRL_STS_SHIFT) & 3) as usize] != Some(n) {
            return;
        }
        let channel = &self.channels[n];
        let mode = (channel.chcr >> 2) & 3;
        if mode != 1 || (channel.chcr >> 28) & 7 == TAG_CNTS {
            self.stadr = channel.madr;
        }
    }

    /// Stall control, drain side: how many of `wanted` quadwords at `MADR`
    /// channel `n` may read now. Only limited when `D_CTRL.STD` selects it
    /// and it runs in normal mode or under a `REFS` tag; data must then end
    /// at or before `D_STADR` (PCSX2 `Gif.cpp`, `Vif1_Dma.cpp`, `Sif1.cpp`).
    pub(crate) fn stall_allowance(&self, n: usize, wanted: u32) -> u32 {
        if STALL_DRAINS[((self.ctrl >> CTRL_STD_SHIFT) & 3) as usize] != Some(n) {
            return wanted;
        }
        let channel = &self.channels[n];
        let mode = (channel.chcr >> 2) & 3;
        if mode != MODE_NORMAL && (channel.chcr >> 28) & 7 != TAG_REFS {
            return wanted;
        }
        wanted.min(self.stadr.saturating_sub(channel.madr) / 16)
    }

    /// Raises `D_STAT.SIS`: a drain channel is waiting on `D_STADR`.
    pub(crate) fn stall_interrupt(&mut self) {
        self.stat |= stat::SIS;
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
            EXT_BASE..EXT_END if addr & 0xf == 0 => self.ext[ext_index(addr)],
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
            EXT_BASE..EXT_END if addr & 0xf == 0 => self.ext[ext_index(addr)] = value,
            _ => {
                let Some((n, register)) = channel_register(addr) else { return false };
                let channel = &mut self.channels[n];
                match register {
                    0x00 => {
                        if value & CHCR_STR != 0 && channel.chcr & CHCR_STR == 0 {
                            self.starts[n] += 1;
                        }
                        // TAG (the upper half) is read-only: it keeps the
                        // last tag the channel read. A chain restarted with
                        // a count left (SOCOM II resumes VIF1 this way)
                        // goes on or ends by that tag, not by zeros written.
                        channel.chcr = (channel.chcr & 0xffff_0000) | (value & 0xffff);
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

fn ext_index(addr: u32) -> usize {
    ((addr - EXT_BASE) >> 4) as usize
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
    fn mfifo_empty_interrupt_is_masked_by_meim() {
        let mut dmac = Dmac::default();
        dmac.mfifo_empty();
        assert!(!dmac.int1(), "masked");
        dmac.write(D_STAT, 1 << 30);
        assert!(dmac.int1());
        dmac.write(D_STAT, stat::MEIS);
        assert!(!dmac.int1());
    }

    #[test]
    fn mfifo_ring_follows_ctrl_rbor_and_rbsr() {
        let mut dmac = Dmac::default();
        assert_eq!(dmac.mfifo(), None);
        dmac.write(D_RBOR, 0x10_0000);
        dmac.write(D_RBSR, 0x3_fff0); // 256 KiB
        dmac.write(D_CTRL, 1 | (MFD_VIF1 << CTRL_MFD_SHIFT));
        let (drain, ring) = dmac.mfifo().expect("VIF1 drains");
        assert_eq!(drain, 1);
        assert_eq!(ring.wrap(0x14_0000), 0x10_0000);
        assert_eq!(ring.wrap(0x13_fff0), 0x13_fff0);
        assert!(ring.contains(0x13_fff0) && !ring.contains(0x14_0000));
        assert!(!ring.contains(0xf_fff0));
        assert_eq!(ring.queued(0x10_0100, 0x10_0100), 0, "empty");
        assert_eq!(ring.queued(0x10_0100, 0x10_0140), 4);
        assert_eq!(ring.queued(0x13_fff0, 0x10_0010), 2, "wrapped");
        dmac.write(D_CTRL, 1 | (MFD_GIF << CTRL_MFD_SHIFT));
        assert_eq!(dmac.mfifo().map(|(n, _)| n), Some(2));
    }

    #[test]
    fn stall_control_publishes_and_limits_by_stadr() {
        let mut dmac = Dmac::default();
        // STS = SPR_FROM, STD = GIF.
        dmac.write(D_CTRL, 1 | (2 << CTRL_STS_SHIFT) | (2 << CTRL_STD_SHIFT));
        dmac.channels[8].madr = 0x2_0040;
        dmac.update_stall_address(8);
        assert_eq!(dmac.read(D_STADR), Some(0x2_0040));
        dmac.channels[5].madr = 0x9_0000;
        dmac.update_stall_address(5);
        assert_eq!(dmac.read(D_STADR), Some(0x2_0040), "SIF0 is not the source");

        let gif = &mut dmac.channels[2];
        (gif.madr, gif.chcr) = (0x2_0000, (TAG_REFS << 28) | (1 << 2));
        assert_eq!(dmac.stall_allowance(2, 8), 4, "stops at STADR");
        dmac.channels[2].chcr = (1 << 28) | (1 << 2); // CNT
        assert_eq!(dmac.stall_allowance(2, 8), 8, "only REFS stalls");
        assert_eq!(dmac.stall_allowance(1, 8), 8, "VIF1 is not the drain");

        dmac.stall_interrupt();
        assert!(!dmac.int1(), "SIM masks it");
        dmac.write(D_STAT, 1 << 29);
        assert!(dmac.int1());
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

    #[test]
    fn extension_page_registers_hold_values() {
        let mut dmac = Dmac::default();
        assert!(dmac.write(0x1000_f510, 7));
        assert_eq!(dmac.read(0x1000_f510), Some(7));
        dmac.write(D_ENABLEW, 1 << 16);
        assert_eq!(dmac.read(D_ENABLER), Some(1 << 16), "enable still special");
    }
}
