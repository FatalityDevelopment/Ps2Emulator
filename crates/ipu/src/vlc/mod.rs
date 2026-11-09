//! Variable-length code decoding: the MPEG-2 code tables and lookup
//! arrays built from them on first use.

mod tables;

use std::sync::OnceLock;

use crate::bitstream::Bitstream;
pub(crate) use tables::*;

/// One code of a table: `len` bits, MSB first, in the low bits of `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Code<T> {
    pub(crate) code: u16,
    pub(crate) len: u8,
    pub(crate) value: T,
}

/// Table B-1 symbols.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Mba {
    /// A macroblock address increment of 1..=33.
    Increment(u8),
    /// `macroblock_escape`: add 33 and read another code.
    Escape,
    /// `macroblock_stuffing` (MPEG-1): ignore.
    #[default]
    Stuffing,
}

/// Table B-14/B-15 symbols.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Dct {
    /// `run` zero coefficients, then one of magnitude `level` (a sign bit
    /// follows).
    Coefficient { run: u8, level: u8 },
    #[default]
    EndOfBlock,
    /// Run (6 bits) and level follow explicitly.
    Escape,
}

/// A decoding array indexed by the next `bits` stream bits.
#[derive(Debug)]
pub(crate) struct Lookup<T> {
    bits: u32,
    /// Code length (0: no code) and value for every prefix.
    entries: Vec<(u8, T)>,
}

impl<T: Copy + Default> Lookup<T> {
    fn new(codes: &[Code<T>]) -> Self {
        let bits = codes.iter().map(|c| u32::from(c.len)).max().unwrap_or(0);
        let mut entries = vec![(0, T::default()); 1 << bits];
        for code in codes {
            let spare = bits - u32::from(code.len);
            let first = usize::from(code.code) << spare;
            for entry in &mut entries[first..first + (1 << spare)] {
                *entry = (code.len, code.value);
            }
        }
        Self { bits, entries }
    }

    /// Decodes and consumes one code, or returns `None` (consuming nothing)
    /// if the bits match no code.
    pub(crate) fn decode(&self, stream: &mut Bitstream) -> Option<T> {
        let (len, value) = self.entries[stream.peek(self.bits) as usize];
        if len == 0 {
            return None;
        }
        stream.advance(u32::from(len));
        Some(value)
    }

    /// Like [`Lookup::decode`], also returning the code length.
    pub(crate) fn decode_with_length(&self, stream: &mut Bitstream) -> Option<(T, u32)> {
        let (len, value) = self.entries[stream.peek(self.bits) as usize];
        if len == 0 {
            return None;
        }
        stream.advance(u32::from(len));
        Some((value, u32::from(len)))
    }
}

macro_rules! lookups {
    ($($name:ident: $ty:ty = $table:ident;)*) => {
        $(
            #[doc = concat!("Lookup for [`", stringify!($table), "`].")]
            pub(crate) fn $name() -> &'static Lookup<$ty> {
                static LOOKUP: OnceLock<Lookup<$ty>> = OnceLock::new();
                LOOKUP.get_or_init(|| Lookup::new($table))
            }
        )*
    };
}

lookups! {
    macroblock_address_increment: Mba = MACROBLOCK_ADDRESS_INCREMENT;
    macroblock_type_i: u8 = MACROBLOCK_TYPE_I;
    macroblock_type_p: u8 = MACROBLOCK_TYPE_P;
    macroblock_type_b: u8 = MACROBLOCK_TYPE_B;
    coded_block_pattern: u8 = CODED_BLOCK_PATTERN;
    motion_code: u8 = MOTION_CODE;
    dmvector: i8 = DMVECTOR;
    dc_size_luminance: u8 = DC_SIZE_LUMINANCE;
    dc_size_chrominance: u8 = DC_SIZE_CHROMINANCE;
    dct_b14_first: Dct = DCT_B14_FIRST;
    dct_b14: Dct = DCT_B14;
    dct_b15: Dct = DCT_B15;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(bits: &str) -> Bitstream {
        let padded = format!("{bits:0<128}");
        let value = u128::from_str_radix(&padded, 2).unwrap();
        let mut stream = Bitstream::default();
        // MSB-first stream order is big-endian byte order.
        stream.push(u128::from_le_bytes(value.to_be_bytes()));
        stream
    }

    #[test]
    fn decodes_codes_of_every_length_and_reports_unknown_bits() {
        let mut s = stream("1" /* B-1: 1 */);
        assert_eq!(macroblock_address_increment().decode(&mut s), Some(Mba::Increment(1)));
        let mut s = stream("00000001000");
        assert_eq!(macroblock_address_increment().decode(&mut s), Some(Mba::Escape));
        assert_eq!(s.position(), 11);
        let mut s = stream("0000000000000000");
        assert_eq!(macroblock_address_increment().decode(&mut s), None);
        assert_eq!(s.position(), 0, "nothing consumed");
        let mut s = stream("0000000000010000"); // B-14: run 1, level 18 (16 bits)
        assert_eq!(dct_b14().decode(&mut s), Some(Dct::Coefficient { run: 1, level: 18 }));
        let mut s = stream("0000000000");
        assert_eq!(motion_code().decode(&mut s), None, "no such motion code");
        let mut s = stream("0110");
        assert_eq!(dct_b15().decode(&mut s), Some(Dct::EndOfBlock));
    }

    #[test]
    fn tables_are_complete() {
        assert_eq!(MACROBLOCK_ADDRESS_INCREMENT.len(), 35, "33 increments, escape, stuffing");
        assert_eq!(CODED_BLOCK_PATTERN.len(), 64);
        assert_eq!(DCT_B14.len(), 113, "111 coefficients, EOB, escape");
        assert_eq!(DC_SIZE_LUMINANCE.len(), 12);
        assert_eq!(MOTION_CODE.len(), 17);
    }
}
