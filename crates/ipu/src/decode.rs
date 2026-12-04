//! The MPEG decoding commands as resumable phases: `IDEC` (an intra slice
//! to RGB), `BDEC` (one macroblock to 16-bit samples) and `VDEC` (one
//! VLC symbol).
//!
//! Each phase runs as a checkpointed step: if it needed bits that have not
//! arrived, the stream and decoder state are rewound and the step runs
//! again once more data is pushed. Output is only produced by completed
//! steps. Sequencing follows PCSX2 (`mpeg2sliceIDEC`, `mpeg2_slice`,
//! `ipuVDEC`).

use crate::{
    Ipu, colour, ctrl,
    mpeg::{self, Ending, Params, mode, picture},
};

/// Where a decoding command stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Decode a macroblock (IDEC/BDEC) or the symbol (VDEC).
    #[default]
    Decode,
    /// IDEC: the address increment to the next macroblock.
    Address,
    /// The end-of-command start code scan.
    Ending,
    /// Wait for 32 bits for `IPU_TOP`.
    Top,
}

ps2_state::unit_enum!(Phase { Phase::Decode, Phase::Address, Phase::Ending, Phase::Top });

/// `IDEC`/`BDEC` command fields.
mod field {
    pub(super) const DT: u32 = 1 << 25;
    pub(super) const DCR: u32 = 1 << 26;
    pub(super) const MBI: u32 = 1 << 27;
    pub(super) const DTD: u32 = 1 << 24;
    pub(super) const SGN: u32 = 1 << 25;
    pub(super) const DTE: u32 = 1 << 26;
    pub(super) const OFM: u32 = 1 << 27;
}

impl Ipu {
    /// Picture parameters from `IPU_CTRL` and the command's `QSC`.
    fn decoding_params(&self, value: u32) -> Params {
        let mut params = Params {
            mpeg1: self.ctrl & (1 << 23) != 0,
            q_scale_type: self.ctrl & (1 << 22) != 0,
            intra_vlc_format: self.ctrl & (1 << 21) != 0,
            alternate_scan: self.ctrl & (1 << 20) != 0,
            intra_dc_precision: (self.ctrl >> 16) & 3,
            quantiser_scale: 0,
        };
        params.set_quantiser_scale(value >> 16);
        params
    }

    /// Sets up `IDEC`/`BDEC`/`VDEC` when the command is written.
    pub(crate) fn start_decoding(&mut self, value: u32, command: u32) {
        self.phase = Phase::Decode;
        self.params = self.decoding_params(value);
        match command {
            crate::command::IDEC => {
                self.ctrl = (self.ctrl & !(7 << 24)) | (picture::I << 24);
                self.dc.reset(self.params.intra_dc_precision);
            }
            crate::command::BDEC if value & field::DCR != 0 => {
                self.dc.reset(self.params.intra_dc_precision);
            }
            _ => {}
        }
    }

    /// Runs `step` as a checkpoint: if it ran out of data, undoes it and
    /// returns `None`.
    fn attempt<T>(&mut self, step: impl FnOnce(&mut Self) -> T) -> Option<T> {
        let (position, dc, params) = (self.input.position(), self.dc, self.params);
        self.input.clear_starved();
        let result = step(self);
        if self.input.starved() {
            self.input.rewind(position);
            (self.dc, self.params) = (dc, params);
            return None;
        }
        self.input.commit();
        Some(result)
    }

    /// The ending scan and `IPU_TOP` wait shared by `IDEC` and `BDEC`.
    /// Returns whether the command finished.
    fn finish_slice(&mut self) -> bool {
        if self.phase == Phase::Ending {
            let Some(ending) = self.attempt(|ipu| mpeg::scan_ending(&mut ipu.input)) else {
                return false;
            };
            match ending {
                Ending::StartCode => self.ctrl |= ctrl::SCD,
                Ending::Error => self.ctrl |= ctrl::ECD,
                Ending::Data => {}
            }
            self.phase = Phase::Top;
        }
        self.input.available() >= 32
    }

    /// `IDEC`: decodes intra macroblocks to RGB until the slice ends.
    pub(crate) fn idec(&mut self, value: u32) -> bool {
        let frame_dct = value & field::DTD == 0;
        loop {
            match self.phase {
                Phase::Decode => {
                    let Some(samples) = self.attempt(|ipu| {
                        let modes = mpeg::macroblock_modes(&mut ipu.input, picture::I, frame_dct);
                        if modes & mode::QUANT != 0 {
                            let code = ipu.input.read(5);
                            ipu.params.set_quantiser_scale(code);
                        }
                        let interlaced = modes & mode::INTERLACED != 0;
                        let (input, params) = (&mut ipu.input, &ipu.params);
                        mpeg::intra_macroblock(
                            input,
                            params,
                            &ipu.intra_matrix,
                            &mut ipu.dc,
                            interlaced,
                        )
                    }) else {
                        return false;
                    };
                    self.cbp = 0x3f;
                    self.output_rgb(&samples, value);
                    self.phase = Phase::Address;
                }
                Phase::Address => {
                    let Some(skip) = self.attempt(|ipu| mpeg::macroblock_skip(&mut ipu.input))
                    else {
                        return false;
                    };
                    match skip {
                        Some(skipped) => {
                            if skipped > 0 {
                                self.dc.reset(self.params.intra_dc_precision);
                            }
                            self.phase = Phase::Decode;
                        }
                        None => {
                            self.ctrl &= !ctrl::SCD;
                            self.phase = Phase::Ending;
                        }
                    }
                }
                Phase::Ending | Phase::Top => return self.finish_slice(),
            }
        }
    }

    /// Converts a decoded macroblock to RGB32 (with `SGN`) or dithered
    /// RGB16 (`OFM`, `DTE`) and queues it.
    fn output_rgb(&mut self, samples: &[u8; mpeg::SAMPLES], value: u32) {
        let mut rgb32 = colour::ycbcr_to_rgb32(samples, self.thresholds);
        if value & field::SGN != 0 {
            for pixel in &mut rgb32 {
                for channel in &mut pixel[..3] {
                    *channel ^= 0x80;
                }
            }
        }
        let bytes: Vec<u8> = if value & field::OFM != 0 {
            let rgb16 = colour::rgb32_to_rgb16(&rgb32, value & field::DTE != 0);
            rgb16.iter().flat_map(|p| p.to_le_bytes()).collect()
        } else {
            rgb32.iter().flatten().copied().collect()
        };
        self.queue_output(&bytes);
    }

    pub(crate) fn queue_output(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks_exact(16) {
            self.output.push_back(u128::from_le_bytes(chunk.try_into().expect("16 bytes")));
        }
    }

    /// `BDEC`: one macroblock (intra per `MBI`, field DCT per `DT`) to
    /// 16-bit samples: unsigned pixels (intra) or signed residuals.
    pub(crate) fn bdec(&mut self, value: u32) -> bool {
        if self.phase == Phase::Decode {
            let intra = value & field::MBI != 0;
            let interlaced = value & field::DT != 0;
            let Some((samples, cbp)) = self.attempt(|ipu| {
                let (input, params) = (&mut ipu.input, &ipu.params);
                if intra {
                    let mb = mpeg::intra_macroblock(
                        input,
                        params,
                        &ipu.intra_matrix,
                        &mut ipu.dc,
                        interlaced,
                    );
                    (mb.map(i16::from), 0x3f)
                } else {
                    let cbp = mpeg::coded_block_pattern(input);
                    (
                        mpeg::non_intra_macroblock(
                            input,
                            params,
                            &ipu.non_intra_matrix,
                            cbp,
                            interlaced,
                        ),
                        cbp,
                    )
                }
            }) else {
                return false;
            };
            self.cbp = cbp;
            self.ctrl &= !ctrl::SCD;
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            self.queue_output(&bytes);
            self.phase = Phase::Ending;
        }
        self.finish_slice()
    }

    /// `VDEC`: decodes one symbol of table `TBL` into `DATA` (`ECD` if it
    /// is invalid), then waits for `IPU_TOP`.
    pub(crate) fn vdec(&mut self, value: u32) -> bool {
        if self.phase == Phase::Decode {
            let mpeg1 = self.params.mpeg1;
            let pct = match (self.ctrl >> 24) & 7 {
                0 => picture::I, // as PCSX2: games may leave PCT unset
                pct => pct,
            };
            let Some(data) = self.attempt(|ipu| match (value >> 26) & 3 {
                0 => mpeg::address_increment_code(&mut ipu.input, mpeg1),
                1 => mpeg::macroblock_modes(&mut ipu.input, pct, true),
                2 => mpeg::motion_code(&mut ipu.input),
                _ => mpeg::dmvector(&mut ipu.input),
            }) else {
                return false;
            };
            self.data = data;
            if data == 0 {
                self.ctrl |= ctrl::ECD;
            }
            self.phase = Phase::Top;
        }
        self.input.available() >= 32
    }
}

#[cfg(test)]
mod tests {
    use crate::{Ipu, ctrl, reg, vlc};

    const IDEC: u32 = 1 << 28;
    const BDEC: u32 = 2 << 28;
    const VDEC: u32 = 3 << 28;
    const BCLR: u32 = 0;
    const QSC_1: u32 = 1 << 16;

    /// Bits (0/1 characters, spaces ignored) as stream quadwords.
    fn qwords(bits: &str) -> Vec<u128> {
        let bits: String = bits.chars().filter(|c| !c.is_whitespace()).collect();
        bits.as_bytes()
            .chunks(128)
            .map(|chunk| {
                let padded = format!("{:0<128}", std::str::from_utf8(chunk).unwrap());
                u128::from_le_bytes(u128::from_str_radix(&padded, 2).unwrap().to_be_bytes())
            })
            .collect()
    }

    /// DC size 0 and EOB for all six blocks of an intra macroblock.
    const FLAT_BLOCKS: &str = "100 10 100 10 100 10 100 10 00 10 00 10";
    /// A start code `00 00 01 B3` followed by data for `IPU_TOP`.
    const START_CODE: &str = "00000000 00000000 00000001 10110011 11111111";
    /// Y = Cb = Cr = 128 through `CSC`.
    const GREY_RGB32: [u8; 4] = [130, 130, 130, 0x80];

    fn slice(bits_before: &str) -> String {
        // Two intra macroblocks ("1" = intra), increment 1 between them,
        // then zero bits to the byte boundary and the start code.
        let body = format!("{bits_before} 1 {FLAT_BLOCKS} 1 1 {FLAT_BLOCKS}");
        let used = body.chars().filter(|c| !c.is_whitespace()).count();
        let padding = "0".repeat((8 - used % 8) % 8);
        format!("{body} {padding} {START_CODE}")
    }

    fn assert_grey_slice(ipu: &mut Ipu) {
        assert!(!ipu.busy(), "finished");
        assert_eq!(ipu.output.len(), 2 * 64);
        let first = ipu.pop_output().unwrap().to_le_bytes();
        assert_eq!(&first[..4], &GREY_RGB32);
        assert_ne!(ipu.read(reg::CTRL) as u32 & ctrl::SCD, 0, "start code detected");
        assert_eq!(ipu.read(reg::TOP), 0x0000_01b3, "TOP shows the start code");
        assert_eq!((ipu.read(reg::CTRL) >> 8) & 0x3f, 0x3f, "CBP");
        assert!(ipu.take_interrupt());
    }

    #[test]
    fn idec_decodes_a_slice_to_rgb_and_stops_at_the_start_code() {
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, IDEC | QSC_1);
        for q in qwords(&slice("")) {
            ipu.push_input(q);
        }
        assert_grey_slice(&mut ipu);
    }

    #[test]
    fn idec_resumes_when_a_macroblock_straddles_the_data() {
        let mut ipu = Ipu::default();
        // Start at bit 100 so the first macroblock crosses into the second
        // quadword, then feed one quadword at a time.
        let input = qwords(&slice(&"1".repeat(100)));
        ipu.write(reg::CMD, IDEC | QSC_1);
        ipu.push_input(input[0]);
        ipu.write(reg::CMD, BCLR | 100);
        ipu.push_input(input[0]);
        ipu.write(reg::CMD, IDEC | QSC_1);
        assert!(ipu.busy() && ipu.output.is_empty(), "waits mid-macroblock");
        assert!(ipu.input_space(), "a starved command takes more data");
        for &q in &input[1..] {
            ipu.push_input(q);
        }
        assert_grey_slice(&mut ipu);
    }

    #[test]
    fn bdec_outputs_16_bit_samples() {
        let mut ipu = Ipu::default();
        // Intra (MBI) with DC reset (DCR): unsigned samples.
        ipu.write(reg::CMD, BDEC | (1 << 27) | (1 << 26) | QSC_1);
        for q in qwords(&format!("{FLAT_BLOCKS} 11111111 {}", "1".repeat(32))) {
            ipu.push_input(q);
        }
        assert!(!ipu.busy());
        assert_eq!(ipu.output.len(), 48);
        assert_eq!(ipu.pop_output().unwrap().to_le_bytes()[..4], [128, 0, 128, 0]);

        // Non-intra: coded_block_pattern 32 (block 0 only) with one
        // coefficient (B-14 first "1", sign 0, EOB "10").
        let cbp_32 = vlc::CODED_BLOCK_PATTERN.iter().find(|c| c.value == 32).unwrap();
        let code = format!("{:0width$b}", cbp_32.code, width = usize::from(cbp_32.len));
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, BDEC | QSC_1);
        for q in qwords(&format!("{code} 1 0 10 11111111 {}", "1".repeat(32))) {
            ipu.push_input(q);
        }
        assert_eq!(ipu.output.len(), 48);
        let first = ipu.pop_output().unwrap().to_le_bytes();
        // DC (3 × 2 × 16) >> 5 = 3 → 3/8 rounds to 0 in every sample.
        assert_eq!(&first[..4], &[0, 0, 0, 0]);
        assert_eq!((ipu.read(reg::CTRL) >> 8) & 0x3f, 32, "CBP");
    }

    #[test]
    fn vdec_reports_symbols_and_their_lengths() {
        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, VDEC); // TBL 0: address increment
        assert_eq!(ipu.read(reg::CMD) >> 63, 1, "busy without data");
        for q in qwords(&format!("011 {}", "1".repeat(40))) {
            ipu.push_input(q);
        }
        assert_eq!(ipu.read(reg::CMD), 2 | (3 << 16), "increment 2, 3 bits");
        assert_eq!(ipu.read(reg::BP) & 0x7f, 3, "consumed");

        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, VDEC | (2 << 26)); // motion code
        for q in qwords(&format!("01 1 {}", "1".repeat(40))) {
            ipu.push_input(q);
        }
        assert_eq!(ipu.read(reg::CMD), 0xffff | (2 << 16), "-1");

        let mut ipu = Ipu::default();
        ipu.write(reg::CMD, VDEC);
        for q in qwords(&"0".repeat(64)) {
            ipu.push_input(q);
        }
        assert_eq!(ipu.read(reg::CMD), 0);
        assert_ne!(ipu.read(reg::CTRL) as u32 & ctrl::ECD, 0, "invalid code: ECD");
    }
}
