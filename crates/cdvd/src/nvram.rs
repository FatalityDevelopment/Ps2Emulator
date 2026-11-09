//! MechaCon EEPROM ("NVRAM"): 1 KiB holding OSD settings, IDs and model
//! number. Where each area lives depends on the BIOS version.

/// NVRAM size in bytes.
pub const NVRAM_SIZE: usize = 1024;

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
    };

    /// Layout for BIOS 1.70 and later.
    pub const V1: Self = Self {
        config0: 0x270,
        config1: 0x2b0,
        config2: 0x200,
        console_id: 0x1f0,
        ilink_id: 0x1e0,
        model_number: 0x1b0,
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

/// Config block selected by `CdOpenConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}
