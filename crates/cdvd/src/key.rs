//! Disc keys returned by N-command `0x0c` (`CdReadKey`).
//!
//! A real drive reads the key from the disc's protected area. Disc images
//! don't carry it, so, like PCSX2, the key is derived from the disc serial
//! (`SCUS-97134`, from the boot executable's name). The BIOS checks it
//! before running a game; without a key it never reads the disc.

/// Key byte that marks which parts of the key are valid (register `0x38`).
const KEY_VALID: usize = 15;

/// The disc serial PCSX2 derives from a boot path, e.g.
/// `cdrom0:\SCUS_971.34;1` → `SCUS-97134`. `None` when the executable name
/// does not look like a serial.
pub(crate) fn disc_serial(boot_path: &str) -> Option<String> {
    let name = boot_path.rsplit(['\\', ':']).next().unwrap_or(boot_path);
    let name = name.rsplit_once(';').map_or(name, |(name, _)| name);
    let bytes = name.as_bytes();
    // `????_???.??*` or `????-???.??*`.
    let looks_like_serial = bytes.len() >= 11
        && matches!(bytes[4], b'_' | b'-')
        && bytes[8] == b'.'
        && name.is_char_boundary(11);
    looks_like_serial.then(|| {
        name.chars().filter(|&c| c != '.').map(|c| if c == '_' { '-' } else { c }).collect()
    })
}

/// The 16-byte key for `serial` (`None`: no recognisable serial). `mode` is
/// the command's 32-bit argument, which selects the valid key parts.
pub(crate) fn read_key(serial: Option<&str>, mode: u32) -> [u8; 16] {
    let (numbers, letters) = serial.map_or((0, 0), |serial| {
        let bytes = serial.as_bytes();
        let numbers = serial.get(5..10).and_then(|digits| digits.parse::<u32>().ok()).unwrap_or(0);
        let letter = |n: usize| u32::from(bytes.get(n).copied().unwrap_or(0) & 0x7f);
        (numbers, letter(3) | letter(2) << 7 | letter(1) << 14 | letter(0) << 21)
    });

    let mut key = [0u8; 16];
    let head = ((numbers & 0x1fc00) >> 10) | ((letters & 0x01ff_ffff) << 7);
    key[..4].copy_from_slice(&head.to_le_bytes());
    key[4] = (((numbers & 0x1f) << 3) | ((letters & 0x0e00_0000) >> 25)) as u8;
    match mode {
        75 => {
            key[14] = (((numbers & 0x3e0) >> 2) | 0x04) as u8;
            key[KEY_VALID] = 0x05;
        }
        // PCSX2's special case: a fixed sector number and decryption key.
        4246 => {
            key[..5].copy_from_slice(&[0x07, 0xf7, 0xf2, 0x01, 0x00]);
            key[KEY_VALID] = 0x01;
        }
        _ => key[KEY_VALID] = 0x01,
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_comes_from_the_boot_executable() {
        assert_eq!(disc_serial("cdrom0:\\SCUS_971.34;1").as_deref(), Some("SCUS-97134"));
        assert_eq!(disc_serial("cdrom0:SLES_123.45;1").as_deref(), Some("SLES-12345"));
        assert_eq!(disc_serial("cdrom0:\\GAME.ELF;1"), None);
    }

    #[test]
    fn key_encodes_the_serial_like_pcsx2() {
        // SCUS-97134: letters S, C, U, S and number 97134 (0x17b6e).
        let letters = b"SCUS".iter().fold(0u32, |acc, &c| acc << 7 | u32::from(c));
        let numbers: u32 = 97134;
        let key = read_key(Some("SCUS-97134"), 75);
        let head = (numbers & 0x1fc00) >> 10 | (letters & 0x01ff_ffff) << 7;
        assert_eq!(key[..4], head.to_le_bytes());
        assert_eq!(key[4], ((numbers & 0x1f) << 3 | (letters & 0x0e00_0000) >> 25) as u8);
        assert_eq!(key[14], ((numbers & 0x3e0) >> 2 | 4) as u8);
        assert_eq!(key[15], 0x05);
        assert_eq!(key[5..14], [0; 9]);
    }

    #[test]
    fn mode_selects_the_valid_parts() {
        let key = read_key(Some("SCUS-97134"), 3075);
        assert_eq!((key[14], key[15]), (0, 0x01));
        assert_eq!(read_key(None, 4246)[..5], [0x07, 0xf7, 0xf2, 0x01, 0x00]);
    }
}
