//! GIF registers (`0x1000_3000..0x1000_3100`).
//!
//! `GIF_CTRL` resets the GIF (dropping a partly received packet) and pauses
//! PATH3 (`PSE`); `GIF_MODE` masks PATH3 (`M3R`) and selects intermittent
//! mode (`IMT`). `GIF_STAT` reports those bits plus VIF1's `MSKPATH3`
//! (`M3P`) and a queued PATH3 request (`P3Q`). Paths transfer at once here,
//! so the GIF is never seen mid-packet: `APATH`, `OPH` and `FQC` read 0, as
//! do the tag and count registers, which are only meaningful while paused.
//! Follows PCSX2 (`HwWrite.cpp`, `Gif.h`).

/// First GIF register.
pub(crate) const GIF_BASE: u32 = 0x1000_3000;
/// End of the GIF register window.
pub(crate) const GIF_END: u32 = 0x1000_3100;
const CTRL: u32 = 0x00;
const MODE: u32 = 0x10;
const STAT: u32 = 0x20;
/// `TAG0..TAG3`, `CNT`, `P3CNT`, `P3TAG` (read-only).
const LAST_READABLE: u32 = 0xa0;

/// `GIF_CTRL` bits.
const CTRL_RST: u32 = 1 << 0;
const CTRL_PSE: u32 = 1 << 3;
/// `GIF_MODE` bits.
const MODE_M3R: u32 = 1 << 0;
const MODE_IMT: u32 = 1 << 2;
/// `GIF_STAT` bits not mirrored from `MODE`/`CTRL`.
const STAT_M3P: u32 = 1 << 1;
const STAT_P3Q: u32 = 1 << 6;

/// GIF register state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GifRegisters {
    mode: u32,
    pse: bool,
}

/// What a register write asks of the rest of the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GifWrite {
    /// Nothing beyond the register update.
    Done,
    /// `GIF_CTRL.RST`: drop the GIF's partly received packet.
    Reset,
    /// Not a writable GIF register.
    Unhandled,
}

ps2_state::fields!(GifRegisters { mode, pse });

impl GifRegisters {
    /// Whether `GIF_MODE.M3R` or `GIF_CTRL.PSE` holds PATH3 back.
    pub(crate) fn path3_held(&self) -> bool {
        self.pse || self.mode & MODE_M3R != 0
    }

    /// Reads a register at `offset` from [`GIF_BASE`]. `m3p` is VIF1's
    /// `MSKPATH3` and `p3_queued` a started GIF DMA that is held back.
    pub(crate) fn read(&self, offset: u32, m3p: bool, p3_queued: bool) -> Option<u32> {
        match offset {
            STAT => Some(
                self.mode
                    | if m3p { STAT_M3P } else { 0 }
                    | if self.pse { CTRL_PSE } else { 0 }
                    | if p3_queued { STAT_P3Q } else { 0 },
            ),
            // CTRL and MODE are write-only.
            CTRL | MODE => Some(0),
            _ if offset <= LAST_READABLE && offset & 0xf == 0 => Some(0),
            _ => None,
        }
    }

    /// Writes a register at `offset` from [`GIF_BASE`].
    pub(crate) fn write(&mut self, offset: u32, value: u32) -> GifWrite {
        match offset {
            CTRL => {
                self.pse = value & CTRL_PSE != 0;
                if value & CTRL_RST != 0 { GifWrite::Reset } else { GifWrite::Done }
            }
            MODE => {
                self.mode = value & (MODE_M3R | MODE_IMT);
                GifWrite::Done
            }
            _ => GifWrite::Unhandled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_mirrors_mode_ctrl_and_path3_inputs() {
        let mut gif = GifRegisters::default();
        assert_eq!(gif.read(STAT, false, false), Some(0));
        assert_eq!(gif.write(MODE, MODE_M3R | MODE_IMT | 0xf0), GifWrite::Done);
        assert_eq!(gif.write(CTRL, CTRL_PSE), GifWrite::Done);
        assert!(gif.path3_held());
        let stat = MODE_M3R | STAT_M3P | MODE_IMT | CTRL_PSE | STAT_P3Q;
        assert_eq!(gif.read(STAT, true, true), Some(stat));
        assert_eq!(gif.read(MODE, false, false), Some(0), "write-only");
    }

    #[test]
    fn rst_requests_a_reset_and_clears_pause() {
        let mut gif = GifRegisters::default();
        gif.write(CTRL, CTRL_PSE);
        assert_eq!(gif.write(CTRL, CTRL_RST), GifWrite::Reset);
        assert!(!gif.path3_held());
    }

    #[test]
    fn tag_and_count_registers_read_zero() {
        let mut gif = GifRegisters::default();
        assert_eq!(gif.read(0x40, false, false), Some(0));
        assert_eq!(gif.read(0xa0, false, false), Some(0));
        assert_eq!(gif.read(0xb0, false, false), None);
        assert_eq!(gif.write(0x40, 1), GifWrite::Unhandled);
    }
}
