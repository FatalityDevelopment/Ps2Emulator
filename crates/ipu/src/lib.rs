//! IPU: the EE's image processing unit (MPEG-2 macroblock decoder and
//! colour converter).
//!
//! Software writes a command to `IPU_CMD`, feeds the bitstream through
//! the input FIFO (DMA channel 4, `IPU_TO`) and collects results from the
//! output FIFO (channel 3, `IPU_FROM`). Commands run as soon as their data
//! is there and raise the IPU interrupt when they finish.
//!
//! Every command is implemented, with the `IPU_CMD`/`IPU_CTRL`/`IPU_BP`/
//! `IPU_TOP` registers, following PCSX2 (`IPU.cpp`, `IPU_MultiISA.cpp`):
//! `BCLR`, `FDEC`, `SETIQ`, `SETVQ`, `SETTH`, the colour conversions `CSC`
//! and `PACK`, and MPEG-2 decoding with `IDEC` (intra slices to RGB),
//! `BDEC` (macroblocks to 16-bit samples) and `VDEC` (single VLC symbols).
//! Like PCSX2 the IPU decodes frame pictures; output is bit-exact with
//! its integer IDCT. The output FIFO is not bounded (DMA drains it).

mod bitstream;
mod colour;
mod decode;
mod mpeg;
mod vlc;

use std::collections::VecDeque;

use bitstream::Bitstream;
use colour::{PIXELS, YCBCR_BYTES};
use decode::Phase;
use mpeg::{DcPredictors, Params};

/// Base physical address of the registers (repeating every 0x100 up to
/// `0x1000_3000`).
pub const IPU_BASE: u32 = 0x1000_2000;
/// Output FIFO (`IPU_out_FIFO`, read by the EE or DMA channel 3).
pub const OUT_FIFO: u32 = 0x1000_7000;
/// Input FIFO (`IPU_in_FIFO`, written by the EE or DMA channel 4).
pub const IN_FIFO: u32 = 0x1000_7010;

/// Register offsets from [`IPU_BASE`].
pub mod reg {
    #![allow(missing_docs)]
    pub const CMD: u32 = 0x00;
    pub const CTRL: u32 = 0x10;
    pub const BP: u32 = 0x20;
    pub const TOP: u32 = 0x30;
}

/// Command codes (`IPU_CMD` bits 28..32).
mod command {
    pub(super) const BCLR: u32 = 0;
    pub(super) const IDEC: u32 = 1;
    pub(super) const BDEC: u32 = 2;
    pub(super) const VDEC: u32 = 3;
    pub(super) const FDEC: u32 = 4;
    pub(super) const SETIQ: u32 = 5;
    pub(super) const SETVQ: u32 = 6;
    pub(super) const CSC: u32 = 7;
    pub(super) const PACK: u32 = 8;
    pub(super) const SETTH: u32 = 9;
}

/// `IPU_CTRL` bits.
mod ctrl {
    pub(super) const OFC_SHIFT: u32 = 4;
    pub(super) const CBP_SHIFT: u32 = 8;
    pub(super) const ECD: u32 = 1 << 14;
    pub(super) const SCD: u32 = 1 << 15;
    /// Error and start code detected.
    pub(super) const ECD_SCD: u32 = ECD | SCD;
    /// Bits software may write (IDP, AS, IVF, QST, MP1, PCT, RST).
    pub(super) const WRITABLE: u32 = 0x47f3_0000;
    pub(super) const RST: u32 = 1 << 30;
    pub(super) const BUSY: u32 = 1 << 31;
    /// What a reset keeps (PCSX2's `tIPU_CTRL::reset`).
    pub(super) const RESET_KEEP: u32 = 0x07f3_3f00;
}

/// Output FIFO depth in quadwords (reported in `IPU_CTRL.OFC`).
const OUT_FIFO_DEPTH: usize = 8;

/// IPU state.
#[derive(Debug, Clone)]
pub struct Ipu {
    ctrl: u32,
    /// `IPU_CMD.DATA`.
    data: u32,
    /// `IPU_CMD.BUSY` / `IPU_TOP.BUSY` (decoding commands only).
    data_busy: bool,
    /// The command in progress.
    current: Option<u32>,
    /// Code of the last command written (`IPU_CMD.DATA` keeps `FDEC` and
    /// `VDEC` results after they finish).
    last: u32,
    /// Macroblocks done by the current `CSC`/`PACK`.
    done: u32,
    /// Bytes of the macroblock being gathered (the FIFO is smaller than
    /// one, so it arrives piecemeal).
    gathered: Vec<u8>,
    input: Bitstream,
    output: VecDeque<u128>,
    intra_matrix: [u8; 64],
    non_intra_matrix: [u8; 64],
    vq_palette: [u16; 16],
    thresholds: [u16; 2],
    interrupt: bool,
    /// Decoding parameters of the current `IDEC`/`BDEC`/`VDEC`.
    params: Params,
    /// DC predictors (kept between `BDEC` commands unless `DCR`).
    dc: DcPredictors,
    /// Coded block pattern of the last macroblock (`IPU_CTRL.CBP`).
    cbp: u32,
    phase: Phase,
}

ps2_state::fields!(Ipu {
    ctrl,
    data,
    data_busy,
    current,
    last,
    done,
    gathered,
    input,
    output,
    intra_matrix,
    non_intra_matrix,
    vq_palette,
    thresholds,
    interrupt,
    params,
    dc,
    cbp,
    phase,
});

impl Default for Ipu {
    fn default() -> Self {
        Self {
            ctrl: 0,
            data: 0,
            data_busy: false,
            current: None,
            last: command::BCLR,
            done: 0,
            gathered: Vec::new(),
            input: Bitstream::default(),
            output: VecDeque::new(),
            intra_matrix: [0; 64],
            non_intra_matrix: [0; 64],
            vq_palette: [0; 16],
            thresholds: [0; 2],
            interrupt: false,
            params: Params::default(),
            dc: DcPredictors::default(),
            cbp: 0,
            phase: Phase::default(),
        }
    }
}

impl Ipu {
    /// Reads a 64-bit register at `offset` from [`IPU_BASE`] (32-bit reads
    /// take the low half).
    pub fn read(&self, offset: u32) -> u64 {
        match offset & 0xf0 {
            reg::CMD => {
                // Outside FDEC/VDEC, DATA shows the next 32 stream bits.
                let decoding = matches!(self.last, command::FDEC | command::VDEC);
                let data = if decoding || self.input.available() < 32 {
                    self.data
                } else {
                    self.input.peek(32)
                };
                u64::from(data) | (u64::from(self.data_busy) << 63)
            }
            reg::CTRL => {
                let ofc = self.output.len().min(OUT_FIFO_DEPTH) as u32;
                let counts = self.input.fifo_count().min(8) | (ofc << ctrl::OFC_SHIFT);
                let cbp = (self.cbp & 0x3f) << ctrl::CBP_SHIFT;
                u64::from((self.ctrl & !0x3fff) | cbp | counts)
            }
            reg::BP => u64::from(self.input.register()),
            reg::TOP => {
                let ready = self.input.available() >= 32;
                let busy = self.data_busy || !ready;
                let top = if ready { self.input.peek(32) } else { 0 };
                u64::from(top) | (u64::from(busy) << 63)
            }
            _ => 0,
        }
    }

    /// Writes a register.
    pub fn write(&mut self, offset: u32, value: u32) {
        match offset & 0xf0 {
            reg::CMD => self.start(value),
            reg::CTRL => {
                self.ctrl = (value & ctrl::WRITABLE) | (self.ctrl & !ctrl::WRITABLE);
                // An intra DC precision of 3 is invalid; PCSX2 uses 9 bits.
                if (self.ctrl >> 16) & 3 == 3 {
                    self.ctrl = (self.ctrl & !(3 << 16)) | (1 << 16);
                }
                if value & ctrl::RST != 0 {
                    self.reset();
                }
            }
            _ => {}
        }
    }

    /// Whether the input FIFO takes another quadword.
    pub fn input_space(&self) -> bool {
        self.input.has_space()
    }

    /// Feeds one quadword of bitstream; the current command resumes.
    pub fn push_input(&mut self, qword: u128) {
        self.input.push(qword);
        self.run();
    }

    /// Takes one quadword of output.
    pub fn pop_output(&mut self) -> Option<u128> {
        self.output.pop_front()
    }

    /// Takes a pending IPU interrupt request.
    pub fn take_interrupt(&mut self) -> bool {
        std::mem::take(&mut self.interrupt)
    }

    /// Whether a command is in progress (`IPU_CTRL.BUSY`).
    pub fn busy(&self) -> bool {
        self.ctrl & ctrl::BUSY != 0
    }

    /// `IPU_CTRL.RST`: clears the FIFOs, bit pointer and command state.
    fn reset(&mut self) {
        let ctrl = self.ctrl & ctrl::RESET_KEEP;
        let mut dc = DcPredictors::default();
        dc.reset((ctrl >> 16) & 3);
        *self = Self { ctrl, dc, interrupt: true, ..Self::default() };
    }

    fn start(&mut self, value: u32) {
        self.ctrl &= !ctrl::ECD_SCD;
        self.current = None;
        self.last = code(value);
        self.done = 0;
        self.gathered.clear();
        match code(value) {
            command::BCLR => {
                self.input.clear(value);
                self.finish();
                return;
            }
            command::SETTH => {
                self.thresholds = [(value & 0x1ff) as u16, ((value >> 16) & 0x1ff) as u16];
                self.finish();
                return;
            }
            command::IDEC | command::BDEC | command::VDEC | command::FDEC | command::SETIQ => {
                self.input.advance(value & 0x3f);
                self.input.commit();
                self.data_busy = matches!(code(value), command::VDEC | command::FDEC);
                if matches!(code(value), command::IDEC | command::BDEC | command::VDEC) {
                    self.start_decoding(value, code(value));
                }
            }
            _ => {}
        }
        self.ctrl |= ctrl::BUSY;
        self.current = Some(value);
        self.run();
    }

    /// Advances the current command as far as the input allows.
    fn run(&mut self) {
        let Some(value) = self.current else { return };
        let finished = match code(value) {
            command::FDEC => self.fdec(),
            command::SETIQ => self.set_matrix(value & (1 << 27) != 0),
            command::SETVQ => self.set_vq(),
            command::CSC => self.convert(value, false),
            command::PACK => self.convert(value, true),
            command::IDEC => self.idec(value),
            command::BDEC => self.bdec(value),
            _ => self.vdec(value),
        };
        self.input.commit();
        if finished {
            self.finish();
        }
    }

    fn finish(&mut self) {
        self.current = None;
        self.data_busy = false;
        self.ctrl &= !ctrl::BUSY;
        self.interrupt = true;
    }

    /// `FDEC`: the next 32 bits into `DATA`, not consumed.
    fn fdec(&mut self) -> bool {
        if self.input.available() < 32 {
            return false;
        }
        self.data = self.input.peek(32);
        true
    }

    /// `SETIQ`: a 64-byte intra (`IQM` = 0) or non-intra quantiser matrix.
    fn set_matrix(&mut self, non_intra: bool) -> bool {
        if self.input.available() < 64 * 8 {
            return false;
        }
        let matrix = if non_intra { &mut self.non_intra_matrix } else { &mut self.intra_matrix };
        self.input.read_bytes(matrix);
        true
    }

    /// `SETVQ`: the 16-entry RGB16 palette for `PACK`.
    fn set_vq(&mut self) -> bool {
        if self.input.available() < 32 * 8 {
            return false;
        }
        let mut bytes = [0u8; 32];
        self.input.read_bytes(&mut bytes);
        self.vq_palette =
            std::array::from_fn(|k| u16::from_le_bytes([bytes[2 * k], bytes[2 * k + 1]]));
        true
    }

    /// `CSC` (YCbCr macroblocks → RGB32/RGB16) and `PACK` (RGB32 →
    /// RGB16/INDX4), `MBC` macroblocks; `OFM` selects RGB16 (CSC) or RGB16
    /// over INDX4 (PACK); `DTE` dithers RGB16.
    fn convert(&mut self, value: u32, pack: bool) -> bool {
        let count = value & 0x7ff;
        let dither = value & (1 << 26) != 0;
        let rgb16 = value & (1 << 27) != 0;
        let input_bytes = if pack { PIXELS * 4 } else { YCBCR_BYTES };
        while self.done < count {
            let wanted = input_bytes - self.gathered.len();
            let ready = (self.input.available() / 8) as usize;
            let mut chunk = vec![0u8; wanted.min(ready)];
            self.input.read_bytes(&mut chunk);
            self.gathered.extend(chunk);
            if self.gathered.len() < input_bytes {
                return false;
            }
            let bytes = std::mem::take(&mut self.gathered);
            let rgb32 = if pack {
                std::array::from_fn(|n| bytes[n * 4..n * 4 + 4].try_into().expect("4 bytes"))
            } else {
                let mb: &[u8; YCBCR_BYTES] = bytes.as_slice().try_into().expect("macroblock");
                colour::ycbcr_to_rgb32(mb, self.thresholds)
            };
            let bytes: Vec<u8> = match (pack, rgb16) {
                (false, false) => rgb32.iter().flatten().copied().collect(),
                (_, true) => {
                    let pixels = colour::rgb32_to_rgb16(&rgb32, dither);
                    pixels.iter().flat_map(|p| p.to_le_bytes()).collect()
                }
                (true, false) => {
                    let pixels = colour::rgb32_to_rgb16(&rgb32, dither);
                    colour::rgb16_to_indx4(&pixels, &self.vq_palette).to_vec()
                }
            };
            for chunk in bytes.chunks_exact(16) {
                self.output.push_back(u128::from_le_bytes(chunk.try_into().expect("16 bytes")));
            }
            self.done += 1;
        }
        true
    }
}

/// The command code of an `IPU_CMD` write.
fn code(value: u32) -> u32 {
    value >> 28
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(code: u32, low: u32) -> u32 {
        (code << 28) | low
    }

    fn feed(ipu: &mut Ipu, bytes: &[u8]) {
        for chunk in bytes.chunks(16) {
            let mut qword = [0u8; 16];
            qword[..chunk.len()].copy_from_slice(chunk);
            ipu.push_input(u128::from_le_bytes(qword));
        }
    }

    #[test]
    fn fdec_and_top_read_the_stream_after_skipping() {
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, cmd(command::FDEC, 8));
        assert!(ipu.busy() && ipu.read(reg::CMD) >> 63 == 1, "waits for data");
        feed(&mut ipu, &[0xff, 0x12, 0x34, 0x56, 0x78, 0x9a]);
        assert!(!ipu.busy() && ipu.take_interrupt());
        assert_eq!(ipu.read(reg::CMD), 0x1234_5678);
        assert_eq!(ipu.read(reg::TOP), 0x1234_5678);
        assert_eq!(ipu.read(reg::BP) & 0x7f, 8);
    }

    #[test]
    fn bclr_clears_input_and_sets_bp() {
        let mut ipu = Ipu::default();
        feed(&mut ipu, &[0xaa; 48]);
        assert_eq!(ipu.read(reg::BP), (1 << 8) | (2 << 16), "IFC 1, FP 2");
        ipu.write(reg::CMD, cmd(command::BCLR, 5));
        assert_eq!(ipu.read(reg::BP), 5);
        assert_eq!(ipu.read(reg::TOP) >> 63, 1, "no data: TOP busy");
    }

    #[test]
    fn setiq_setvq_and_setth_load_tables() {
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, cmd(command::SETIQ, 1 << 27));
        let matrix: Vec<u8> = (0..64).collect();
        feed(&mut ipu, &matrix);
        assert_eq!(ipu.non_intra_matrix[63], 63);
        ipu.write(reg::CMD, cmd(command::SETVQ, 0));
        let palette: Vec<u8> = (0..32).collect();
        feed(&mut ipu, &palette);
        assert_eq!(ipu.vq_palette[1], 0x0302);
        ipu.write(reg::CMD, cmd(command::SETTH, 0x10 | (0x20 << 16)));
        assert_eq!(ipu.thresholds, [0x10, 0x20]);
    }

    #[test]
    fn csc_converts_macroblocks_to_rgb32_and_rgb16() {
        let mut ipu = Ipu::default();
        let mut mb = [235u8; YCBCR_BYTES];
        mb[256..].fill(128);
        ipu.write(reg::CMD, cmd(command::CSC, 2));
        feed(&mut ipu, &mb);
        assert!(ipu.busy(), "one of two macroblocks");
        feed(&mut ipu, &mb);
        assert!(!ipu.busy());
        assert_eq!(ipu.output.len(), 128);
        assert_eq!(ipu.read(reg::CTRL) >> 4 & 0xf, 8, "OFC caps at 8");
        assert_eq!(
            ipu.pop_output(),
            Some(u128::from_le_bytes([255, 255, 255, 0x80].repeat(4).try_into().unwrap()))
        );

        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, cmd(command::CSC, 1 | (1 << 27)));
        feed(&mut ipu, &mb);
        assert_eq!(ipu.output.len(), 32);
        assert_eq!(ipu.pop_output().unwrap() as u16, 0x7fff);
    }

    #[test]
    fn pack_reduces_rgb32_to_indx4() {
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, cmd(command::SETVQ, 0));
        let mut palette = [0u8; 32];
        palette[2..4].copy_from_slice(&0x7fffu16.to_le_bytes()); // entry 1: white
        feed(&mut ipu, &palette);
        ipu.write(reg::CMD, cmd(command::PACK, 1));
        let mut rgb32 = [0u8; PIXELS * 4];
        rgb32[4..8].copy_from_slice(&[0xff; 4]); // pixel 1 white, the rest black
        feed(&mut ipu, &rgb32);
        assert_eq!(ipu.output.len(), 8);
        assert_eq!(ipu.pop_output().unwrap() as u8, 0x10);
    }

    #[test]
    fn reset_clears_state() {
        let mut ipu = Ipu::default();
        feed(&mut ipu, &[1; 16]);
        ipu.write(reg::CTRL, ctrl::RST | (3 << 16));
        assert_eq!(ipu.read(reg::BP), 0);
        assert_eq!((ipu.read(reg::CTRL) >> 16) & 3, 1, "IDP 3 becomes 1");
    }
}
