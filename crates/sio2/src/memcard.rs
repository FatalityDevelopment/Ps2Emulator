//! PS2 memory card (8 MiB, NAND flash with per-page ECC).
//!
//! The card is addressed in sectors of 512 data bytes plus 16 ECC bytes;
//! the host's file system driver (MCMAN) computes ECC itself and transfers
//! whole 528-byte pages. Flash semantics apply: writes can only clear
//! bits, erases set a 16-sector block to `0xff`. Behaviour follows PCSX2's
//! `MemoryCardProtocol`.

use std::collections::{BTreeSet, VecDeque};

/// Data bytes per sector.
pub const SECTOR_DATA: usize = 512;
/// Bytes per sector including ECC.
pub const SECTOR_SIZE: usize = SECTOR_DATA + 16;
/// Sectors per erase block.
pub const ERASE_BLOCK_SECTORS: usize = 16;
/// Sectors on an 8 MiB card.
pub const SECTORS_8MB: usize = 0x4000;

/// Reply marker preceding the terminator.
const MARKER: u8 = 0x2b;

/// Terminator values.
mod terminator {
    /// Not authenticated yet: forces the host to re-probe the card.
    pub(super) const NOT_READY: u8 = 0x66;
    pub(super) const READY: u8 = 0x55;
}

/// Memory card commands.
mod command {
    pub(super) const PROBE: u8 = 0x11;
    pub(super) const WRITE_DELETE_END: u8 = 0x12;
    pub(super) const SET_ERASE_SECTOR: u8 = 0x21;
    pub(super) const SET_WRITE_SECTOR: u8 = 0x22;
    pub(super) const SET_READ_SECTOR: u8 = 0x23;
    pub(super) const GET_SPECS: u8 = 0x26;
    pub(super) const SET_TERMINATOR: u8 = 0x27;
    pub(super) const GET_TERMINATOR: u8 = 0x28;
    pub(super) const WRITE_DATA: u8 = 0x42;
    pub(super) const READ_DATA: u8 = 0x43;
    pub(super) const READ_WRITE_END: u8 = 0x81;
    pub(super) const ERASE_BLOCK: u8 = 0x82;
    pub(super) const UNKNOWN_BOOT: u8 = 0xbf;
    pub(super) const AUTH_XOR: u8 = 0xf0;
    pub(super) const AUTH_F3: u8 = 0xf3;
    pub(super) const AUTH_F7: u8 = 0xf7;
}

/// Error loading a memory card image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidImageSize(pub usize);

impl std::fmt::Display for InvalidImageSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "memory card image of {} bytes is not a whole number of erase blocks", self.0)
    }
}

impl std::error::Error for InvalidImageSize {}

/// A PS2 memory card.
#[derive(Debug, Clone)]
pub struct MemoryCard {
    data: Vec<u8>,
    terminator: u8,
    transfer_address: usize,
    /// For a folder card, the saves its folder holds (see [`crate::folder`]).
    folder_saves: Option<BTreeSet<String>>,
}

impl MemoryCard {
    /// The command state of the card (not its contents, which are the
    /// host's file), for a save state.
    pub(crate) fn protocol_state(&self) -> (u8, usize) {
        (self.terminator, self.transfer_address)
    }

    /// Mutable [`Self::protocol_state`].
    pub(crate) fn protocol(&mut self) -> (&mut u8, &mut usize) {
        (&mut self.terminator, &mut self.transfer_address)
    }

    /// A blank (erased, unformatted) 8 MiB card.
    pub fn blank() -> Self {
        Self::from_image(vec![0xff; SECTORS_8MB * SECTOR_SIZE]).expect("valid size")
    }

    /// A card backed by a raw image (`*.ps2`, sectors of 528 bytes).
    pub fn from_image(data: Vec<u8>) -> Result<Self, InvalidImageSize> {
        if data.is_empty() || data.len() % (SECTOR_SIZE * ERASE_BLOCK_SECTORS) != 0 {
            return Err(InvalidImageSize(data.len()));
        }
        Ok(Self {
            data,
            terminator: terminator::NOT_READY,
            transfer_address: 0,
            folder_saves: None,
        })
    }

    /// For a card built from a folder, the saves the folder holds; `None`
    /// for an image.
    pub fn folder_saves(&self) -> Option<&BTreeSet<String>> {
        self.folder_saves.as_ref()
    }

    /// Records the saves the card's folder holds.
    pub fn set_folder_saves(&mut self, saves: Option<BTreeSet<String>>) {
        self.folder_saves = saves;
    }

    /// Raw image contents (e.g. to save to disk).
    pub fn image(&self) -> &[u8] {
        &self.data
    }

    fn sectors(&self) -> u32 {
        (self.data.len() / SECTOR_SIZE) as u32
    }

    /// Handles one command packet. `input` excludes the SIO2 device byte;
    /// `length` is the packet length including it. Replies are appended to
    /// `out` and padded to exactly `length` bytes.
    pub(crate) fn respond(&mut self, input: &[u8], length: usize, out: &mut VecDeque<u8>) {
        let start = out.len();
        let mut bytes = input.iter().copied();
        let command = bytes.next().unwrap_or(0);
        // Replies to the device byte and the command byte.
        out.extend([0x00, 0x00]);

        // Finishes a reply as `00 .. 00 2b <terminator>`, `total` bytes long.
        let finish = |out: &mut VecDeque<u8>, terminator: u8, total: usize| {
            while out.len() - start < total.saturating_sub(2) {
                out.push_back(0x00);
            }
            out.extend([MARKER, terminator]);
        };

        match command {
            command::PROBE
            | command::WRITE_DELETE_END
            | command::READ_WRITE_END
            | command::AUTH_F7 => finish(out, self.terminator, length),
            command::SET_ERASE_SECTOR | command::SET_WRITE_SECTOR | command::SET_READ_SECTOR => {
                // Sector number (LE) followed by an XOR checksum, which PCSX2
                // only reports; a bad sector is still addressed.
                let mut sector = [0u8; 4];
                for (slot, byte) in sector.iter_mut().zip(bytes.by_ref()) {
                    *slot = byte;
                }
                self.transfer_address = u32::from_le_bytes(sector) as usize * SECTOR_SIZE;
                finish(out, self.terminator, length);
            }
            command::GET_SPECS => {
                let sectors = self.sectors().to_le_bytes();
                let specs =
                    [0x00, 0x02, 0x10, 0x00, sectors[0], sectors[1], sectors[2], sectors[3]];
                let checksum = specs.iter().fold(0, |acc, b| acc ^ b);
                out.push_back(MARKER);
                out.extend(specs);
                out.extend([checksum, self.terminator]);
            }
            command::SET_TERMINATOR => {
                self.terminator = bytes.next().unwrap_or(terminator::READY);
                out.extend([0x00, MARKER, self.terminator]);
            }
            command::GET_TERMINATOR => out.extend([MARKER, self.terminator, self.terminator]),
            command::WRITE_DATA => {
                let count = usize::from(bytes.next().unwrap_or(0));
                let data: Vec<u8> = bytes.by_ref().take(count).collect();
                out.extend([0x00, MARKER]);
                out.extend(std::iter::repeat_n(0x00, data.len()));
                let checksum = data.iter().fold(0, |acc, b| acc ^ b);
                self.program(&data);
                out.extend([checksum, self.terminator]);
            }
            command::READ_DATA => {
                let count = usize::from(bytes.next().unwrap_or(0));
                out.extend([0x00, MARKER]);
                let mut checksum = 0;
                for k in 0..count {
                    let byte = self.data.get(self.transfer_address + k).copied().unwrap_or(0xff);
                    checksum ^= byte;
                    out.push_back(byte);
                }
                self.transfer_address += count;
                out.extend([checksum, self.terminator]);
            }
            command::ERASE_BLOCK => {
                let block = SECTOR_SIZE * ERASE_BLOCK_SECTORS;
                let start_byte = self.transfer_address.min(self.data.len());
                let end_byte = (start_byte + block).min(self.data.len());
                self.data[start_byte..end_byte].fill(0xff);
                finish(out, self.terminator, length);
            }
            command::UNKNOWN_BOOT => finish(out, self.terminator, 5),
            command::AUTH_XOR => self.auth_xor(&mut bytes, out, start),
            command::AUTH_F3 => {
                self.terminator = terminator::READY;
                finish(out, self.terminator, 5);
            }
            _ => {}
        }
        // Keep the reply exactly as long as the packet.
        while out.len() - start < length {
            out.push_back(0xff);
        }
        out.truncate(start + length);
    }

    /// Programs `data` at the transfer address: flash can only clear bits.
    fn program(&mut self, data: &[u8]) {
        let start = self.transfer_address.min(self.data.len());
        let end = (start + data.len()).min(self.data.len());
        for (cell, &byte) in self.data[start..end].iter_mut().zip(data) {
            *cell &= byte;
        }
        self.transfer_address += data.len();
    }

    /// `0xf0`: the authentication exchange. Only the XOR sub-modes carry
    /// data; the others acknowledge with a fixed-length reply.
    fn auth_xor(
        &mut self,
        bytes: &mut impl Iterator<Item = u8>,
        out: &mut VecDeque<u8>,
        start: usize,
    ) {
        let finish = |out: &mut VecDeque<u8>, terminator: u8, total: usize| {
            while out.len() - start < total - 2 {
                out.push_back(0x00);
            }
            out.extend([MARKER, terminator]);
        };
        match bytes.next().unwrap_or(0) {
            0x01 | 0x02 | 0x04 | 0x0f | 0x11 | 0x13 => {
                out.extend([0x00, MARKER]);
                let mut xor = 0;
                for byte in bytes.take(8) {
                    xor ^= byte;
                    out.push_back(0x00);
                }
                out.extend([xor, self.terminator]);
            }
            0x06 | 0x07 | 0x0b => finish(out, self.terminator, 14),
            _ => finish(out, self.terminator, 5),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs one packet (device byte 0x81 implied) and returns the reply.
    fn packet(card: &mut MemoryCard, input: &[u8]) -> Vec<u8> {
        let mut out = VecDeque::new();
        card.respond(input, input.len() + 1, &mut out);
        out.into()
    }

    fn set_sector(card: &mut MemoryCard, command: u8, sector: u32) {
        let s = sector.to_le_bytes();
        packet(card, &[command, s[0], s[1], s[2], s[3], s[0] ^ s[1] ^ s[2] ^ s[3], 0, 0]);
    }

    #[test]
    fn probe_and_authentication_set_the_terminator() {
        let mut card = MemoryCard::blank();
        assert_eq!(packet(&mut card, &[0x11, 0, 0]), [0, 0, 0x2b, 0x66]);
        assert_eq!(packet(&mut card, &[0xf3, 0, 0, 0]), [0, 0, 0, 0x2b, 0x55]);
        assert_eq!(packet(&mut card, &[0x11, 0, 0]), [0, 0, 0x2b, 0x55]);
    }

    #[test]
    fn specs_describe_an_8mb_card() {
        let reply = packet(&mut MemoryCard::blank(), &[0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(reply[2..11], [0x2b, 0x00, 0x02, 0x10, 0x00, 0x00, 0x40, 0x00, 0x00]);
        assert_eq!(reply[11], 0x02 ^ 0x10 ^ 0x40, "XOR checksum");
    }

    #[test]
    fn write_ands_into_flash_and_reads_back() {
        let mut card = MemoryCard::blank();
        set_sector(&mut card, 0x22, 3);
        let data = [0x0f, 0xf0, 0x55, 0xaa];
        let mut write = vec![0x42, data.len() as u8];
        write.extend(data);
        write.extend([0, 0]);
        let reply = packet(&mut card, &write);
        assert_eq!(reply[reply.len() - 2], data.iter().fold(0, |a, b| a ^ b));

        set_sector(&mut card, 0x23, 3);
        let reply = packet(&mut card, &[0x43, 4, 0, 0, 0, 0, 0, 0]);
        assert_eq!(reply[4..8], data);

        // A second write can only clear more bits.
        set_sector(&mut card, 0x22, 3);
        packet(&mut card, &[0x42, 1, 0xff, 0, 0]);
        assert_eq!(card.image()[3 * SECTOR_SIZE], 0x0f);
    }

    #[test]
    fn erase_resets_a_whole_block() {
        let mut card = MemoryCard::blank();
        set_sector(&mut card, 0x22, 16);
        packet(&mut card, &[0x42, 2, 0x00, 0x00, 0, 0]);
        set_sector(&mut card, 0x21, 16);
        packet(&mut card, &[0x82, 0, 0]);
        let block = 16 * SECTOR_SIZE..32 * SECTOR_SIZE;
        assert!(card.image()[block].iter().all(|&b| b == 0xff));
    }

    #[test]
    fn rejects_odd_image_sizes() {
        assert_eq!(MemoryCard::from_image(vec![0; 1000]).unwrap_err(), InvalidImageSize(1000));
    }
}
