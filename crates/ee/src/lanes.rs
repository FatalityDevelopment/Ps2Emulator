//! Helpers for viewing a 128-bit register as packed SIMD lanes.
//!
//! Lane 0 is always the least significant lane, matching the R5900 manual's
//! numbering (e.g. `rs.h[0]` is bits 15..0).

macro_rules! lane_conversions {
    ($split:ident, $join:ident, $ty:ty, $count:literal) => {
        /// Splits a quadword into little-endian lanes.
        #[inline]
        pub(crate) fn $split(value: u128) -> [$ty; $count] {
            let bytes = value.to_le_bytes();
            std::array::from_fn(|i| {
                const SIZE: usize = size_of::<$ty>();
                <$ty>::from_le_bytes(bytes[i * SIZE..(i + 1) * SIZE].try_into().unwrap())
            })
        }

        /// Joins little-endian lanes into a quadword.
        #[inline]
        pub(crate) fn $join(lanes: [$ty; $count]) -> u128 {
            const SIZE: usize = size_of::<$ty>();
            let mut bytes = [0u8; 16];
            for (chunk, lane) in bytes.chunks_exact_mut(SIZE).zip(lanes) {
                chunk.copy_from_slice(&lane.to_le_bytes());
            }
            u128::from_le_bytes(bytes)
        }
    };
}

lane_conversions!(bytes, from_bytes, u8, 16);
lane_conversions!(halves, from_halves, u16, 8);
lane_conversions!(words, from_words, u32, 4);
lane_conversions!(doubles, from_doubles, u64, 2);

/// Applies `f` lane-wise to two quadwords viewed as 16 bytes.
#[inline]
pub(crate) fn map_bytes(a: u128, b: u128, f: impl Fn(u8, u8) -> u8) -> u128 {
    let (a, b) = (bytes(a), bytes(b));
    from_bytes(std::array::from_fn(|i| f(a[i], b[i])))
}

/// Applies `f` lane-wise to two quadwords viewed as 8 halfwords.
#[inline]
pub(crate) fn map_halves(a: u128, b: u128, f: impl Fn(u16, u16) -> u16) -> u128 {
    let (a, b) = (halves(a), halves(b));
    from_halves(std::array::from_fn(|i| f(a[i], b[i])))
}

/// Applies `f` lane-wise to two quadwords viewed as 4 words.
#[inline]
pub(crate) fn map_words(a: u128, b: u128, f: impl Fn(u32, u32) -> u32) -> u128 {
    let (a, b) = (words(a), words(b));
    from_words(std::array::from_fn(|i| f(a[i], b[i])))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: u128 = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;

    #[test]
    fn lanes_are_little_endian() {
        assert_eq!(bytes(VALUE)[0], 0x00);
        assert_eq!(bytes(VALUE)[15], 0x0f);
        assert_eq!(halves(VALUE)[1], 0x0302);
        assert_eq!(words(VALUE)[3], 0x0f0e_0d0c);
        assert_eq!(doubles(VALUE)[0], 0x0706_0504_0302_0100);
    }

    #[test]
    fn split_join_round_trips() {
        assert_eq!(from_bytes(bytes(VALUE)), VALUE);
        assert_eq!(from_halves(halves(VALUE)), VALUE);
        assert_eq!(from_words(words(VALUE)), VALUE);
        assert_eq!(from_doubles(doubles(VALUE)), VALUE);
    }
}
