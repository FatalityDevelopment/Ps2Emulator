//! The one address form the index (and the debugger's symbol map) uses:
//! aliases folded together, so references to `0x80100000`, `0xa0100000`
//! and `0x00100000` are references to the same place.
//!
//! - KSEG0/KSEG1 (`0x8000_0000..0xc000_0000`) and the EE's uncached RAM
//!   mirrors (`0x2000_0000`, `0x3000_0000`) fold to physical.
//! - IOP RAM is `0x1c00_0000 + offset`, where the EE sees it; IOP code
//!   addresses (`0x0000_0000..0x0020_0000`) fold there when the code
//!   being indexed is the IOP's.

/// Base of IOP RAM in the normalized form.
pub const IOP_RAM: u32 = 0x1c00_0000;
/// Size of IOP RAM.
pub const IOP_RAM_SIZE: u32 = 0x0020_0000;

/// `address` with its aliases folded (see the module docs); `iop` when it
/// was seen in IOP code.
pub const fn normalize(address: u32, iop: bool) -> u32 {
    let a = match address {
        0x8000_0000..=0xbfff_ffff => address & 0x1fff_ffff,
        0x2000_0000..=0x21ff_ffff => address - 0x2000_0000,
        0x3000_0000..=0x31ff_ffff => address - 0x3000_0000,
        _ => address,
    };
    if iop && a < IOP_RAM_SIZE { a | IOP_RAM } else { a }
}

/// Whether a normalized `target` can be something code refers to: main
/// RAM above the low page, IOP RAM, the boot ROM or the scratchpad. Data
/// words (`pointer`) need a higher floor, since small integers are
/// everywhere.
pub const fn plausible(target: u32, pointer: bool) -> bool {
    let ee_floor = if pointer { 0x0010_0000 } else { 0x0000_1000 };
    let iop_floor = IOP_RAM + if pointer { 0x1_0000 } else { 0 };
    (target >= ee_floor && target < 0x0200_0000)
        || (target >= iop_floor && target < IOP_RAM + IOP_RAM_SIZE)
        || (target >= 0x1fc0_0000 && target < 0x2000_0000)
        || (target >= 0x7000_0000 && target < 0x7000_4000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_fold() {
        assert_eq!(normalize(0x8012_3450, false), 0x0012_3450);
        assert_eq!(normalize(0xbfc0_0000, false), 0x1fc0_0000);
        assert_eq!(normalize(0x3010_0000, false), 0x0010_0000);
        assert_eq!(normalize(0x0001_2340, true), 0x1c01_2340);
        assert_eq!(normalize(0x0001_2340, false), 0x0001_2340);
    }

    #[test]
    fn small_integers_are_not_pointers() {
        assert!(!plausible(0x400, true));
        assert!(!plausible(0x1000, true));
        assert!(plausible(0x1000, false));
        assert!(plausible(0x0012_3450, true));
    }
}
