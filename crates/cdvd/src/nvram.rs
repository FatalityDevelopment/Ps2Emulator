//! MechaCon EEPROM ("NVRAM"): 1 KiB holding OSD settings, IDs and model
//! number. Where each area lives depends on the BIOS version.

/// NVRAM size in bytes.
pub const NVRAM_SIZE: usize = 1024;
/// Size of the PStwo region parameters area.
pub const REGION_PARAMS_SIZE: usize = 12;
/// The i.LINK ID a new NVRAM gets (PCSX2's), and the one CdReadILinkId
/// reports when the NVRAM has none.
pub(crate) const DEFAULT_ILINK_ID: [u8; 8] = [0x00, 0xac, 0xff, 0xff, 0xff, 0xff, 0xb9, 0x86];
/// The checksum stored after the ID from BIOS 1.70 on.
const DEFAULT_ILINK_CHECKSUM: [u8; 2] = [0x00, 0x18];

/// Byte offsets of the NVRAM areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmLayout {
    /// Config block 0 (4 × 16 bytes).
    pub config0: usize,
    /// Config block 1 (2 × 16 bytes): OSD settings.
    pub config1: usize,
    /// Config block 2 (7 × 16 bytes).
    pub config2: usize,
    /// Console ID (8 bytes).
    pub console_id: usize,
    /// i.LINK ID (8 bytes).
    pub ilink_id: usize,
    /// Model number string (8 bytes).
    pub model_number: usize,
    /// PStwo region parameters ([`REGION_PARAMS_SIZE`] bytes).
    pub region_params: usize,
}

impl NvmLayout {
    /// Layout for BIOS versions before 1.70.
    pub const V0: Self = Self {
        config0: 0x280,
        config1: 0x300,
        config2: 0x200,
        console_id: 0x1c8,
        ilink_id: 0x1c0,
        model_number: 0x1a0,
        region_params: 0x180,
    };

    /// Layout for BIOS 1.70 and later.
    pub const V1: Self = Self {
        config0: 0x270,
        config1: 0x2b0,
        config2: 0x200,
        console_id: 0x1f0,
        ilink_id: 0x1e0,
        model_number: 0x1b0,
        region_params: 0x180,
    };

    /// Picks the layout from a `ROMVER` string such as `0170EC20030227`.
    pub fn for_romver(romver: Option<&str>) -> Self {
        let version = romver
            .and_then(|v| v.get(..4))
            .and_then(|v| Some((v[..2].parse::<u32>().ok()?, v[2..].parse::<u32>().ok()?)));
        match version {
            Some(version) if version >= (1, 70) => Self::V1,
            _ => Self::V0,
        }
    }
}

/// Region parameters a new NVRAM gets for a `ROMVER` such as
/// `0200AC20040614`, from PCSX2's `PStwoRegionDefaults`.
///
/// Only BIOS 2.xx (except 2.10, the PSX DESR) uses them. The region comes
/// from `ROMVER[4]` as in PCSX2: regions told apart only by ROM1 (Oceania,
/// Russia, Mexico) are not detected, an unknown letter counts as Japan, and
/// the T10K/test/free regions have none.
fn default_region_params(romver: &str) -> Option<[u8; REGION_PARAMS_SIZE]> {
    let version = romver.get(..4)?;
    if !version.starts_with("02") || version == "0210" {
        return None;
    }
    let text: &[u8; 7] = match romver.as_bytes().get(4)? {
        b'A' => b"AAengAU",
        b'E' => b"EEengEE",
        b'H' => b"HHengJA",
        b'C' => b"CCschJC",
        b'T' | b'X' | b'P' => return None,
        _ => b"JJjpnJJ",
    };
    let mut params = [0; REGION_PARAMS_SIZE];
    params[..text.len()].copy_from_slice(text);
    Some(params)
}

/// Config block selected by `CdOpenConfig`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConfigCursor {
    pub(crate) write: bool,
    pub(crate) block: u8,
    pub(crate) count: u8,
    pub(crate) index: u8,
}

/// NVRAM contents and the open config block, if any.
#[derive(Debug, Clone)]
pub struct Nvram {
    data: Box<[u8; NVRAM_SIZE]>,
    layout: NvmLayout,
    pub(crate) cursor: Option<ConfigCursor>,
}

ps2_state::fields!(ConfigCursor { write, block, count, index });
// The layout follows the BIOS, which is not part of a state.
ps2_state::fields!(Nvram { data, cursor });

impl Nvram {
    /// Blank NVRAM using `layout`.
    pub fn new(layout: NvmLayout) -> Self {
        Self { data: Box::new([0; NVRAM_SIZE]), layout, cursor: None }
    }

    /// Raw contents (e.g. to persist to disk).
    pub fn data(&self) -> &[u8; NVRAM_SIZE] {
        &self.data
    }

    /// Mutable raw contents (e.g. to load from disk).
    pub fn data_mut(&mut self) -> &mut [u8; NVRAM_SIZE] {
        &mut self.data
    }

    /// Writes the factory contents of a new NVRAM for the BIOS with this
    /// `ROMVER`, as PCSX2's `cdvdCreateNewNVM` does: the PStwo region
    /// parameters and the i.LINK ID (the language is left to the BIOS's
    /// first-run setup).
    pub fn write_defaults(&mut self, romver: Option<&str>) {
        if let Some(params) = romver.and_then(default_region_params) {
            self.write(self.layout.region_params, &params);
        }
        self.write(self.layout.ilink_id, &DEFAULT_ILINK_ID);
        if self.layout == NvmLayout::V1 {
            self.write(self.layout.ilink_id + 8, &DEFAULT_ILINK_CHECKSUM);
        }
    }

    /// The active layout.
    pub fn layout(&self) -> NvmLayout {
        self.layout
    }

    pub(crate) fn read(&self, offset: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.data[offset..offset + out.len()]);
    }

    pub(crate) fn write(&mut self, offset: usize, bytes: &[u8]) {
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Byte offset of 16-byte block `index` in config block `block`, if the
    /// block exists and `index` is in range.
    pub(crate) fn config_offset(&self, block: u8, index: u8) -> Option<usize> {
        let (base, blocks) = match block {
            0 => (self.layout.config0, 4),
            2 => (self.layout.config2, 7),
            _ => (self.layout.config1, 2),
        };
        (index < blocks).then(|| base + usize::from(index) * 16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_layout_from_romver() {
        assert_eq!(NvmLayout::for_romver(Some("0160EC20010704")), NvmLayout::V0);
        assert_eq!(NvmLayout::for_romver(Some("0170EC20030227")), NvmLayout::V1);
        assert_eq!(NvmLayout::for_romver(Some("0250EC20040614")), NvmLayout::V1);
        assert_eq!(NvmLayout::for_romver(None), NvmLayout::V0);
    }

    fn region_params_after_defaults(romver: &str) -> Vec<u8> {
        let mut nvram = Nvram::new(NvmLayout::for_romver(Some(romver)));
        nvram.write_defaults(Some(romver));
        let offset = nvram.layout().region_params;
        nvram.data()[offset..offset + REGION_PARAMS_SIZE].to_vec()
    }

    #[test]
    fn bios_2xx_gets_region_parameters_for_its_region() {
        assert_eq!(region_params_after_defaults("0200AC20040614"), b"AAengAU\0\0\0\0\0");
        assert_eq!(region_params_after_defaults("0220EC20060905"), b"EEengEE\0\0\0\0\0");
        assert_eq!(region_params_after_defaults("0250JC20100430"), b"JJjpnJJ\0\0\0\0\0");
        assert_eq!(region_params_after_defaults("0230HC20080220"), b"HHengJA\0\0\0\0\0");
        assert_eq!(region_params_after_defaults("0250CC20100430"), b"CCschJC\0\0\0\0\0");
    }

    #[test]
    fn older_bios_desr_and_special_regions_get_none() {
        for romver in ["0170AC20030227", "0210JC20040917", "0200TC20040614", "0200XD20040614"] {
            assert_eq!(region_params_after_defaults(romver), [0; REGION_PARAMS_SIZE], "{romver}");
        }
        let mut nvram = Nvram::new(NvmLayout::V0);
        nvram.write_defaults(None);
        let ilink = NvmLayout::V0.ilink_id;
        assert_eq!(nvram.data()[ilink..ilink + 8], DEFAULT_ILINK_ID, "only the i.LINK ID");
        assert_eq!(nvram.data().iter().filter(|&&b| b != 0).count(), 7);
    }

    #[test]
    fn new_nvram_gets_the_ilink_id_and_from_1_70_its_checksum() {
        let mut nvram = Nvram::new(NvmLayout::V1);
        nvram.write_defaults(Some("0200AC20040614"));
        assert_eq!(
            nvram.data()[0x1e0..0x1ea],
            [0x00, 0xac, 0xff, 0xff, 0xff, 0xff, 0xb9, 0x86, 0x00, 0x18]
        );
    }
}
