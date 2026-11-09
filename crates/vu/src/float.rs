//! PS2 VU floating point: IEEE-754 single precision without infinities,
//! NaNs or denormals.
//!
//! Operands with exponent 0 read as signed zero and operands with exponent
//! 255 as the largest finite value of their sign. Results that overflow
//! clamp to ±max (setting the overflow flag) and results that underflow
//! flush to ±0 (setting the underflow and zero flags).

/// Largest finite magnitude (`0x7f7f_ffff`).
pub(crate) const MAX: u32 = 0x7f7f_ffff;

/// Converts register bits to an operand.
#[inline]
pub(crate) fn operand(bits: u32) -> f32 {
    match bits & 0x7f80_0000 {
        0 => f32::from_bits(bits & 0x8000_0000),
        0x7f80_0000 => f32::from_bits((bits & 0x8000_0000) | MAX),
        _ => f32::from_bits(bits),
    }
}

/// MAC flag bits for one result field (before shifting into position).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FieldFlags {
    pub(crate) zero: bool,
    pub(crate) sign: bool,
    pub(crate) underflow: bool,
    pub(crate) overflow: bool,
}

/// Rounds an exact result to VU format, returning its bits and flags.
#[inline]
pub(crate) fn result(value: f32) -> (u32, FieldFlags) {
    let bits = value.to_bits();
    let sign = bits & 0x8000_0000;
    let mut flags = FieldFlags { sign: sign != 0, ..FieldFlags::default() };
    if bits & 0x7fff_ffff == 0 {
        flags.zero = true;
        return (bits, flags);
    }
    match bits & 0x7f80_0000 {
        0 => {
            flags.zero = true;
            flags.underflow = true;
            (sign, flags)
        }
        0x7f80_0000 => {
            flags.overflow = true;
            (sign | MAX, flags)
        }
        _ => (bits, flags),
    }
}

/// Clamps without flags (`DIV`/`SQRT`/EFU results, conversions).
#[inline]
pub(crate) fn clamp(value: f32) -> u32 {
    result(value).0
}

/// Orders two values the way `MAX`/`MINI` do: as sign-magnitude integers,
/// so every bit pattern compares (no NaN special case).
#[inline]
pub(crate) fn as_ordered(bits: u32) -> i32 {
    if bits & 0x8000_0000 != 0 { -((bits & 0x7fff_ffff) as i32) - 1 } else { bits as i32 }
}

/// `FTOIn`: float to fixed point with `fraction` bits, saturating.
#[inline]
pub(crate) fn to_fixed(bits: u32, fraction: u32) -> u32 {
    let value = f64::from(operand(bits)) * f64::from(1u32 << fraction);
    if value >= 2_147_483_647.0 {
        i32::MAX as u32
    } else if value <= -2_147_483_648.0 {
        i32::MIN as u32
    } else {
        value as i32 as u32
    }
}

/// `ITOFn`: fixed point with `fraction` bits to float.
#[inline]
pub(crate) fn from_fixed(bits: u32, fraction: u32) -> u32 {
    clamp((f64::from(bits as i32) / f64::from(1u32 << fraction)) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operands_have_no_denormals_or_infinities() {
        assert_eq!(operand(0x0000_0001).to_bits(), 0);
        assert_eq!(operand(0x8000_0001).to_bits(), 0x8000_0000);
        assert_eq!(operand(0x7f80_0000).to_bits(), MAX);
        assert_eq!(operand(0xffc0_0000).to_bits(), 0x8000_0000 | MAX, "NaN pattern");
    }

    #[test]
    fn results_clamp_and_flush_with_flags() {
        let (bits, flags) = result(f32::MAX * 2.0);
        assert_eq!((bits, flags.overflow), (MAX, true));
        let (bits, flags) = result(-f32::MIN_POSITIVE / 2.0);
        assert_eq!(
            (bits, flags.zero, flags.underflow, flags.sign),
            (0x8000_0000, true, true, true)
        );
        assert_eq!(result(1.5).0, 1.5f32.to_bits());
    }

    #[test]
    fn ordering_and_fixed_point() {
        assert!(as_ordered((-1.0f32).to_bits()) < as_ordered(0.5f32.to_bits()));
        assert!(as_ordered((-2.0f32).to_bits()) < as_ordered((-1.0f32).to_bits()));
        assert_eq!(to_fixed(1.75f32.to_bits(), 4), 28);
        assert_eq!(to_fixed((-1.5f32).to_bits(), 0), -1i32 as u32, "truncates");
        assert_eq!(to_fixed(1e20f32.to_bits(), 0), i32::MAX as u32);
        assert_eq!(f32::from_bits(from_fixed(-24i32 as u32, 4)), -1.5);
    }
}
