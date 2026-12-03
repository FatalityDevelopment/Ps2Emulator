//! MechaCon S-commands.
//!
//! Each command consumes the bytes queued in `SDATAIN` and replaces the
//! result FIFO. Result byte 0 is usually a status: 0 = success,
//! 0x80 = error/unsupported. Behaviour follows PCSX2's MechaCon model.

use crate::{
    Cdvd,
    rtc::{DateTime, from_bcd, to_bcd},
};

/// MechaCon firmware version reported by `0x03/0x00` (a SCPH-5000x unit).
const MECHA_VERSION: u32 = 0x0002_0603;
/// Generic failure status.
const FAILED: u8 = 0x80;

impl Cdvd {
    /// Executes S-command `command` at EE cycle `now`.
    pub(crate) fn s_command(&mut self, command: u8, now: u64) {
        self.scmd = command;
        let params = std::mem::take(&mut self.scmd_params);
        let p = |n: usize| params.get(n).copied().unwrap_or(0);

        let results: Vec<u8> = match command {
            0x03 => self.mecha_subcommand(&params),
            // CdTrayReqState: acknowledge tray-open detection.
            0x05 => {
                self.status_sticky = self.status & crate::status::TRAY_OPEN;
                vec![0]
            }
            // CdTrayCtrl: open (0) / close (1). The drive stays empty.
            0x06 => vec![0],
            0x08 => {
                let t = self.rtc.now(now);
                let bcd = [t.second, t.minute, t.hour, 0, t.day, t.month, t.year].map(to_bcd);
                std::iter::once(0).chain(bcd).collect()
            }
            0x09 if params.len() >= 7 => {
                let n = params.len();
                let time = DateTime {
                    second: from_bcd(params[n - 7]) % 60,
                    minute: from_bcd(params[n - 6]) % 60,
                    hour: from_bcd(params[n - 5]) % 24,
                    day: from_bcd(params[n - 3]).clamp(1, 31),
                    month: from_bcd(params[n - 2] & 0x7f).clamp(1, 12),
                    year: from_bcd(params[n - 1]),
                };
                self.rtc.set(time, now);
                vec![0]
            }
            0x0a => self.read_nvm_word(u16::from_be_bytes([p(0), p(1)])),
            0x0b => {
                let address = usize::from(u16::from_be_bytes([p(0), p(1)]));
                if address < crate::NVRAM_SIZE / 2 {
                    // Words are stored little-endian; parameters are big-endian.
                    self.nvram.write(address * 2, &[p(3), p(2)]);
                    vec![0]
                } else {
                    vec![0xff]
                }
            }
            // CdPowerOff.
            0x0f => vec![0],
            0x12 => self.read_ilink_id(),
            0x13 | 0x18 => vec![0],
            0x14 | 0x16 | 0x1b | 0x1c | 0x24 => vec![0],
            // ForbidDVDP.
            0x15 => vec![5],
            0x17 => self.read_id(self.nvram.layout().model_number),
            // BootCertify: accept.
            0x1a => vec![1],
            0x1e => vec![0x00, 0x14, 0x00, 0x00, 0x00],
            0x20 => vec![0x00, 0x01, 0x00],
            // ReadWakeUpTime.
            0x22 => vec![0; 10],
            0x36 => self.read_region_params(),
            0x40 => {
                self.nvram.cursor = Some(crate::nvram::ConfigCursor {
                    write: p(0) == 1,
                    block: p(1),
                    count: p(2),
                    index: 0,
                });
                vec![0]
            }
            0x41 => self.read_config(),
            0x42 => self.write_config(&params),
            0x43 => {
                self.nvram.cursor = None;
                vec![0]
            }
            0x80..=0x88 | 0x8f => Self::card_auth(command),
            _ => vec![FAILED],
        };
        self.results = results;
        self.result_pos = 0;
    }

    /// `0x03`: MechaCon sub-commands selected by the first parameter.
    fn mecha_subcommand(&mut self, params: &[u8]) -> Vec<u8> {
        match params.first().copied().unwrap_or(0) {
            0x00 => MECHA_VERSION.to_le_bytes().to_vec(),
            0x30 => vec![self.status, if self.status & 1 != 0 { 8 } else { 0 }],
            0x44 => {
                let id: Vec<u8> = params.iter().skip(1).take(8).copied().collect();
                if id.len() == 8 {
                    self.nvram.write(self.nvram.layout().console_id, &id);
                }
                vec![0]
            }
            0x45 => self.read_id(self.nvram.layout().console_id),
            // Renewal date (BCD).
            0xfd => vec![0, 0x04, 0x12, 0x10, 0x01, 0x30],
            // Console temperature.
            0xef => vec![0, 0x0f, 0x05],
            _ => vec![0x81],
        }
    }

    /// `0x80..=0x88` and `0x8f`: the MechaCon half of SECRMAN's memory card
    /// authentication (`__mechacon_auth_0x80` and so on). SECRMAN relays
    /// the card's `0xf0` challenge bytes through these commands and treats
    /// any failure as "no PS2 card", after which MCMAN only probes for PS1
    /// cards. Like PCSX2, the input is ignored: every step succeeds, and
    /// `0x84`/`0x85` return PCSX2's fixed response blocks.
    ///
    /// `0x8f` also finishes MagicGate header decryption (after `0x90`),
    /// which is not implemented; for card data it only reports success.
    fn card_auth(command: u8) -> Vec<u8> {
        match command {
            0x84 => vec![0, 0x21, 0xdc, 0x31, 0x96, 0xce, 0x72, 0xe0, 0xc8, 0x69, 0xda, 0x34, 0x9b],
            0x85 => vec![0, 0xeb, 0x01, 0xc7, 0xa9, 0x3f, 0x9c, 0x5b, 0x19, 0x31, 0xa0, 0xb3, 0xa3],
            _ => vec![0],
        }
    }

    /// `0x0a` CdReadNVM: one 16-bit word, returned big-endian.
    fn read_nvm_word(&self, address: u16) -> Vec<u8> {
        let address = usize::from(address);
        if address >= crate::NVRAM_SIZE / 2 {
            return vec![0xff];
        }
        let mut word = [0u8; 2];
        self.nvram.read(address * 2, &mut word);
        vec![0, word[1], word[0]]
    }

    /// `0x36` (cdvdman export 189; PCSX2 calls it `sceCdReadRegionParams`):
    /// status, the encryption zone as a bit mask, a zero byte, the first 8
    /// bytes of the PStwo region parameters, then 4 zero bytes.
    ///
    /// The zone number is the low byte of the MechaCon version, which is
    /// where PCSX2 leaves it (it copies the version to byte 1 before the
    /// parameters overwrite bytes 3 onwards).
    fn read_region_params(&self) -> Vec<u8> {
        let mut out = vec![0u8; 15];
        let zone = MECHA_VERSION.to_le_bytes()[0];
        out[1] = 1u8.checked_shl(u32::from(zone)).unwrap_or(0);
        self.nvram.read(self.nvram.layout().region_params, &mut out[3..11]);
        out
    }

    /// `0x12` CdReadILinkId. An NVRAM without one (its bytes 2 and 3 zero)
    /// answers with the ID a new NVRAM gets, as PCSX2 does: games that key
    /// data to the console (SOCOM II reads it for its saves) then see the
    /// same ID as on PCSX2 (SOCOM II reads it several times as it loads).
    fn read_ilink_id(&self) -> Vec<u8> {
        let mut out = self.read_id(self.nvram.layout().ilink_id);
        if out[3] == 0 && out[4] == 0 {
            out[1..].copy_from_slice(&crate::nvram::DEFAULT_ILINK_ID);
        }
        out
    }

    /// Status byte followed by an 8-byte NVRAM area.
    fn read_id(&self, offset: usize) -> Vec<u8> {
        let mut out = vec![0u8; 9];
        self.nvram.read(offset, &mut out[1..]);
        out
    }

    /// `0x41` CdReadConfig: the next 16-byte block of the open config area.
    fn read_config(&mut self) -> Vec<u8> {
        let mut out = vec![0u8; 16];
        let Some(cursor) = self.nvram.cursor.as_mut() else {
            out[0] = FAILED;
            return out;
        };
        if cursor.write {
            out[0] = FAILED;
            return out;
        }
        if cursor.index >= cursor.count {
            return out;
        }
        let (block, index) = (cursor.block, cursor.index);
        cursor.index += 1;
        if let Some(offset) = self.nvram.config_offset(block, index) {
            self.nvram.read(offset, &mut out);
        }
        out
    }

    /// `0x42` CdWriteConfig: stores the next 16-byte block.
    fn write_config(&mut self, params: &[u8]) -> Vec<u8> {
        let Some(cursor) = self.nvram.cursor.as_mut() else { return vec![1] };
        if !cursor.write || cursor.index >= cursor.count || params.len() < 16 {
            return vec![1];
        }
        let (block, index) = (cursor.block, cursor.index);
        cursor.index += 1;
        if let Some(offset) = self.nvram.config_offset(block, index) {
            self.nvram.write(offset, &params[..16]);
        }
        vec![0]
    }
}

#[cfg(test)]
mod tests {
    use crate::{Cdvd, DateTime, EE_CLOCK_HZ, NvmLayout};

    const SCMD: u8 = 0x16;
    const SDATAIN: u8 = 0x17;
    const SDATAOUT: u8 = 0x18;

    fn cdvd() -> Cdvd {
        let start = DateTime { year: 26, month: 11, day: 9, hour: 12, minute: 34, second: 56 };
        Cdvd::new(NvmLayout::V1, start)
    }

    /// Issues an S-command and drains its results.
    fn s_command(cdvd: &mut Cdvd, command: u8, params: &[u8], now: u64) -> Vec<u8> {
        for &byte in params {
            cdvd.write(SDATAIN, byte, now);
        }
        cdvd.write(SCMD, command, now);
        let mut out = Vec::new();
        while cdvd.read(SDATAIN).unwrap() & crate::SREADY_EMPTY == 0 {
            out.push(cdvd.read(SDATAOUT).unwrap());
        }
        out
    }

    #[test]
    fn reports_mecha_version() {
        assert_eq!(s_command(&mut cdvd(), 0x03, &[0x00], 0), [0x03, 0x06, 0x02, 0x00]);
    }

    #[test]
    fn rtc_reads_bcd_and_advances_in_emulated_time() {
        let mut cdvd = cdvd();
        assert_eq!(s_command(&mut cdvd, 0x08, &[], 0), [0, 0x56, 0x34, 0x12, 0, 0x09, 0x11, 0x26]);
        let later = s_command(&mut cdvd, 0x08, &[], 4 * EE_CLOCK_HZ);
        assert_eq!(later[1], 0x00, "56 + 4 seconds wraps the minute");
        assert_eq!(later[2], 0x35);

        // CdWriteRTC: sec, min, hour, pad, day, month, year (BCD).
        s_command(&mut cdvd, 0x09, &[0x00, 0x00, 0x08, 0, 0x01, 0x02, 0x27], 0);
        assert_eq!(s_command(&mut cdvd, 0x08, &[], 0)[3..8], [0x08, 0, 0x01, 0x02, 0x27]);
    }

    #[test]
    fn nvm_words_round_trip_big_endian() {
        let mut cdvd = cdvd();
        assert_eq!(s_command(&mut cdvd, 0x0b, &[0x00, 0x10, 0xab, 0xcd], 0), [0]);
        assert_eq!(s_command(&mut cdvd, 0x0a, &[0x00, 0x10], 0), [0, 0xab, 0xcd]);
        assert_eq!(cdvd.nvram.data()[0x20..0x22], [0xcd, 0xab]);
        assert_eq!(s_command(&mut cdvd, 0x0a, &[0x02, 0x00], 0), [0xff], "out of range");
    }

    #[test]
    fn config_blocks_open_write_read_close() {
        let mut cdvd = cdvd();
        let block: Vec<u8> = (1..=16).collect();
        assert_eq!(s_command(&mut cdvd, 0x40, &[1, 1, 2], 0), [0]);
        assert_eq!(s_command(&mut cdvd, 0x42, &block, 0), [0]);
        assert_eq!(s_command(&mut cdvd, 0x43, &[], 0), [0]);

        s_command(&mut cdvd, 0x40, &[0, 1, 2], 0);
        assert_eq!(s_command(&mut cdvd, 0x41, &[], 0), block);
        assert_eq!(s_command(&mut cdvd, 0x41, &[], 0), [0; 16]);
        assert_eq!(s_command(&mut cdvd, 0x41, &[], 0), [0; 16], "past the opened count");
        let offset = NvmLayout::V1.config1;
        assert_eq!(cdvd.nvram.data()[offset..offset + 16], block[..]);

        // Reading while opened for write fails.
        s_command(&mut cdvd, 0x40, &[1, 0, 1], 0);
        assert_eq!(s_command(&mut cdvd, 0x41, &[], 0)[0], 0x80);
    }

    #[test]
    fn region_params_report_zone_and_nvram_parameters() {
        let mut cdvd = cdvd();
        assert_eq!(
            s_command(&mut cdvd, 0x36, &[], 0),
            [0, 0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        cdvd.nvram.write_defaults(Some("0200AC20040614"));
        let out = s_command(&mut cdvd, 0x36, &[], 0);
        assert_eq!(out[..3], [0, 0x08, 0]);
        assert_eq!(&out[3..11], b"AAengAU\0");
        assert_eq!(out[11..], [0; 4]);
    }

    #[test]
    fn memory_card_authentication_steps_succeed() {
        let mut cdvd = cdvd();
        for command in [0x80, 0x81, 0x82, 0x83, 0x86, 0x87, 0x88, 0x8f] {
            assert_eq!(s_command(&mut cdvd, command, &[0; 8], 0), [0], "command {command:#x}");
        }
        let nonce = s_command(&mut cdvd, 0x84, &[], 0);
        assert_eq!((nonce.len(), nonce[0], nonce[1]), (13, 0, 0x21));
        let response = s_command(&mut cdvd, 0x85, &[], 0);
        assert_eq!((response.len(), response[0], response[12]), (13, 0, 0xa3));
    }

    #[test]
    fn the_ilink_id_comes_from_nvram_or_the_default_when_blank() {
        let mut cdvd = cdvd();
        let default = [0, 0x00, 0xac, 0xff, 0xff, 0xff, 0xff, 0xb9, 0x86];
        assert_eq!(s_command(&mut cdvd, 0x12, &[], 0), default);
        let id = [0x08, 0x00, 0x46, 0x02, 0x11, 0x22, 0x33, 0x44];
        cdvd.nvram.write(NvmLayout::V1.ilink_id, &id);
        assert_eq!(s_command(&mut cdvd, 0x12, &[], 0)[1..], id);
    }

    #[test]
    fn unknown_commands_fail() {
        assert_eq!(s_command(&mut cdvd(), 0x7f, &[], 0), [0x80]);
        assert_eq!(s_command(&mut cdvd(), 0x03, &[0x99], 0), [0x81]);
    }
}
