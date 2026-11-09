//! EE-side GIF registers (`0x1000_3000`) and the PATH3 FIFO port
//! (`0x1000_6000`).
//!
//! Packet unpacking lives in [`ps2_gs::Gif`]; this module holds the control
//! registers and reports status. Only PATH3 (DMA channel 2 and direct FIFO
//! writes) exists so far: there is no VIF/VU1, so PATH1/PATH2 never
//! arbitrate.

/// `GIF_CTRL`: bit 0 resets the GIF, bit 3 pauses transfers.
pub const GIF_CTRL: u32 = 0x1000_3000;
/// `GIF_MODE`: bit 0 masks PATH3, bit 2 selects intermittent mode.
pub const GIF_MODE: u32 = 0x1000_3010;
/// `GIF_STAT` (read-only).
pub const GIF_STAT: u32 = 0x1000_3020;
/// `GIF_TAG0..3`: the last GIFtag, one word each.
const GIF_TAG0: u32 = 0x1000_3040;
const GIF_TAG3: u32 = 0x1000_3070;
/// `GIF_CNT`: loops left in the current packet.
const GIF_CNT: u32 = 0x1000_3080;
/// `GIF_P3CNT`: PATH3 loops left.
const GIF_P3CNT: u32 = 0x1000_3090;
/// `GIF_P3TAG`: PATH3's last tag (`NLOOP` and `EOP`).
const GIF_P3TAG: u32 = 0x1000_30a0;
/// PATH3 FIFO: 128-bit writes feed packets directly.
pub const GIF_FIFO: u32 = 0x1000_6000;

/// `GIF_CTRL` bits.
const CTRL_RESET: u32 = 1 << 0;
const CTRL_PAUSE: u32 = 1 << 3;
/// `GIF_MODE` bits.
const MODE_MASK_PATH3: u32 = 1 << 0;
const MODE_INTERMITTENT: u32 = 1 << 2;
/// `GIF_STAT` fields.
mod stat {
    pub(super) const M3R: u32 = 1 << 0;
    pub(super) const IMT: u32 = 1 << 2;
    pub(super) const PSE: u32 = 1 << 3;
    /// Output path: 3 = PATH3 (bits 10–11).
    pub(super) const APATH3: u32 = 3 << 10;
    pub(super) const OPH: u32 = 1 << 9;
}

/// GIF control registers.
#[derive(Debug, Clone, Default)]
pub struct GifRegs {
    ctrl: u32,
    mode: u32,
}

impl GifRegs {
    /// Whether PATH3 may transfer (not masked by `GIF_MODE`, not paused).
    pub fn path3_open(&self) -> bool {
        self.mode & MODE_MASK_PATH3 == 0 && self.ctrl & CTRL_PAUSE == 0
    }

    /// Reads a register; `gif` provides packet state.
    pub(crate) fn read(&self, addr: u32, gif: &ps2_gs::Gif) -> Option<u32> {
        Some(match addr {
            GIF_CTRL => self.ctrl & CTRL_PAUSE,
            GIF_MODE => self.mode,
            GIF_STAT => {
                let mut status = 0;
                if self.mode & MODE_MASK_PATH3 != 0 {
                    status |= stat::M3R;
                }
                if self.mode & MODE_INTERMITTENT != 0 {
                    status |= stat::IMT;
                }
                if self.ctrl & CTRL_PAUSE != 0 {
                    status |= stat::PSE;
                }
                if !gif.idle() {
                    status |= stat::APATH3 | stat::OPH;
                }
                status
            }
            GIF_TAG0..=GIF_TAG3 if addr & 0xf == 0 => {
                (gif.last_tag() >> (32 * ((addr - GIF_TAG0) / 0x10))) as u32
            }
            GIF_CNT | GIF_P3CNT => gif.loops_left(),
            GIF_P3TAG => gif.last_tag() as u32 & 0xffff,
            _ => return None,
        })
    }

    /// Writes a register. Returns `None` if `addr` is not a GIF register,
    /// otherwise whether the GIF must be reset.
    pub(crate) fn write(&mut self, addr: u32, value: u32) -> Option<bool> {
        match addr {
            GIF_CTRL => {
                self.ctrl = value & CTRL_PAUSE;
                Some(value & CTRL_RESET != 0)
            }
            GIF_MODE => {
                self.mode = value & (MODE_MASK_PATH3 | MODE_INTERMITTENT);
                Some(false)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_and_pause_close_path3_and_show_in_stat() {
        let (mut regs, gif) = (GifRegs::default(), ps2_gs::Gif::default());
        assert!(regs.path3_open());
        regs.write(GIF_MODE, MODE_MASK_PATH3);
        assert!(!regs.path3_open());
        assert_eq!(regs.read(GIF_STAT, &gif), Some(stat::M3R));
        regs.write(GIF_MODE, 0);
        assert_eq!(regs.write(GIF_CTRL, CTRL_PAUSE | CTRL_RESET), Some(true));
        assert!(!regs.path3_open());
        assert_eq!(regs.read(GIF_STAT, &gif), Some(stat::PSE));
        assert_eq!(regs.read(0x1000_3030, &gif), None);
    }
}
