use super::*;

/// A bitstream holding `bits` (a string of 0/1, spaces ignored).
pub(crate) fn stream(bits: &str) -> Bitstream {
    let bits: String = bits.chars().filter(|c| !c.is_whitespace()).collect();
    let mut stream = Bitstream::default();
    for chunk in bits.as_bytes().chunks(128) {
        let padded = format!("{:0<128}", std::str::from_utf8(chunk).unwrap());
        let value = u128::from_str_radix(&padded, 2).unwrap();
        stream.push(u128::from_le_bytes(value.to_be_bytes()));
    }
    stream
}

fn params() -> Params {
    let mut params = Params::default();
    params.set_quantiser_scale(1); // scale 2
    params
}

/// Floating-point reference IDCT (ISO/IEC 13818-2 Annex A).
fn reference_idct(block: &[i16; 64]) -> [f64; 64] {
    let c = |u: usize| if u == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
    let pi = std::f64::consts::PI;
    std::array::from_fn(|n| {
        let (y, x) = (n / 8, n % 8);
        let mut sum = 0.0;
        for v in 0..8 {
            for u in 0..8 {
                let coefficient = f64::from(block[v * 8 + u]);
                sum += c(u)
                    * c(v)
                    * coefficient
                    * ((2 * x + 1) as f64 * u as f64 * pi / 16.0).cos()
                    * ((2 * y + 1) as f64 * v as f64 * pi / 16.0).cos();
            }
        }
        sum / 4.0
    })
}

#[test]
fn idct_matches_the_reference_within_one() {
    let mut seed = 0x1234_5678u32;
    let mut random = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed >> 8
    };
    for _ in 0..200 {
        let mut block = [0i16; 64];
        for _ in 0..(random() % 12 + 1) {
            let index = (random() % 64) as usize;
            block[index] = (random() % 512) as i16 - 256;
        }
        let expected = reference_idct(&block);
        let mut actual = block;
        idct(&mut actual);
        for n in 0..64 {
            let error = (f64::from(actual[n]) - expected[n]).abs();
            assert!(error <= 1.0, "sample {n}: {} vs {:.2} for {block:?}", actual[n], expected[n]);
        }
    }
}

/// DC size 0 for each block (luma `100`, chroma `00`) then EOB (`10`).
const FLAT_INTRA_MACROBLOCK: &str = "100 10 100 10 100 10 100 10 00 10 00 10";

#[test]
fn flat_intra_macroblock_decodes_to_mid_grey() {
    let mut s = stream(FLAT_INTRA_MACROBLOCK);
    let mut predictors = DcPredictors::default();
    predictors.reset(0);
    let mb = intra_macroblock(&mut s, &params(), &[16; 64], &mut predictors, false);
    assert!(mb.iter().all(|&v| v == 128), "{mb:?}");
    assert_eq!(s.position(), 4 * 5 + 2 * 4);
}

#[test]
fn dc_differences_accumulate_per_component() {
    // Luma block 0: size 1 ("00"), diff "1" = +1; the others reuse it.
    let mut s = stream("00 1 10  100 10  100 10  100 10  00 10  00 10");
    let mut predictors = DcPredictors::default();
    predictors.reset(0);
    let mb = intra_macroblock(&mut s, &params(), &[16; 64], &mut predictors, false);
    assert_eq!(predictors.0, [129, 128, 128]);
    assert_eq!((mb[0], mb[255], mb[256]), (129, 129, 128));
}

#[test]
fn ac_coefficients_are_dequantised_in_scan_order() {
    // Luma block 0: DC 0 diff, then B-14 "11" (run 0, level 1) + sign 0 →
    // scan position 1 (natural index 1), value (1 × 2 × 255) >> 4 = 31.
    let mut s = stream("100 110 10  100 10  100 10  100 10  00 10  00 10");
    let mut predictors = DcPredictors::default();
    predictors.reset(0);
    let mb = intra_macroblock(&mut s, &params(), &[255; 64], &mut predictors, false);
    assert!(mb[0] > mb[7], "horizontal cosine: left brighter");
    assert_eq!(mb[0], mb[7 * 16], "constant down the column");
    assert_eq!(mb[8], 128, "block 1 untouched");
}

#[test]
fn field_dct_interleaves_luma_rows() {
    let mut s = stream("00 1 10  100 10  100 10  100 10  00 10  00 10");
    let mut predictors = DcPredictors::default();
    predictors.reset(0);
    let mb = intra_macroblock(&mut s, &params(), &[16; 64], &mut predictors, true);
    // Block 0 (129) covers even rows of the left half only.
    assert_eq!((mb[0], mb[2 * 16], mb[16]), (129, 129, 129), "blocks 0 and 2 both 129");
}

#[test]
fn non_intra_blocks_follow_the_coded_block_pattern() {
    // Only block 5 (Cr) coded: first coefficient "1" (run 0, level 1),
    // sign 1 → -((3 × 2 × 16) >> 5) = -3, then EOB.
    let mut s = stream("1 1 10");
    let mb = non_intra_macroblock(&mut s, &params(), &[16; 64], 0x01, false);
    assert!(mb[..320].iter().all(|&v| v == 0));
    assert!(mb[320..].iter().all(|&v| v == 0), "DC -3 rounds to 0 after the IDCT");
    let mut s = stream("0000 0001 1101 0  10"); // B-14 (0, 8) + sign 0, EOB
    let mb = non_intra_macroblock(&mut s, &params(), &[16; 64], 0x20, false);
    // (17 × 2 × 16) >> 5 = 17 at DC → 17 / 8 ≈ 2 per sample.
    assert!(mb[..8].iter().all(|&v| v == 2), "{:?}", &mb[..8]);
}

#[test]
fn escapes_and_saturation() {
    // Intra escape: "000001", run 0 (6 bits), level 2047 (12 bits).
    let mut s = stream("100 000001 000000 011111111111 10");
    let mut p = params();
    p.set_quantiser_scale(31); // 62
    let mut predictor = 128;
    let block = intra_block(&mut s, &p, &[255; 64], &mut predictor, false);
    assert_eq!(block[1], 2047, "saturated");
}

#[test]
fn macroblock_modes_by_picture_type() {
    assert_eq!(macroblock_modes(&mut stream("1"), picture::I, true), mode::INTRA);
    // I with field/frame DCT choice: "01" (intra quant) then dct_type 1.
    let modes = macroblock_modes(&mut stream("01 1"), picture::I, false);
    assert_eq!(modes, mode::INTRA | mode::QUANT | mode::INTERLACED);
    // P "1": forward + pattern; frame motion forced.
    assert_eq!(macroblock_modes(&mut stream("1"), picture::P, true), 10 | MOTION_FRAME);
    // B "10": interpolated, length 2 in bits 16+.
    assert_eq!(
        macroblock_modes(&mut stream("10"), picture::B, true),
        12 | MOTION_FRAME | (2 << 16)
    );
    assert_eq!(macroblock_modes(&mut stream("00"), picture::I, true), 0, "invalid");
}

#[test]
fn vdec_symbols() {
    assert_eq!(address_increment_code(&mut stream("011"), false), 2 | (3 << 16));
    assert_eq!(address_increment_code(&mut stream("00000001000"), false), 0x23 | (11 << 16));
    assert_eq!(
        address_increment_code(&mut stream("00000001111"), false),
        0,
        "stuffing: MPEG-1 only"
    );
    assert_eq!(address_increment_code(&mut stream("00000001111"), true), 0x22 | (11 << 16));
    assert_eq!(motion_code(&mut stream("1")), 1 << 16);
    assert_eq!(motion_code(&mut stream("01 1")), 0xffff | (2 << 16), "-1");
    assert_eq!(dmvector(&mut stream("11")), 0xffff | (2 << 16));
    let mut s = stream("00000001000 0010 1");
    assert_eq!(macroblock_skip(&mut s), Some(33 + 4));
    assert_eq!(macroblock_skip(&mut stream("0000000000000000")), None);
}

#[test]
fn ending_scan_finds_start_codes() {
    let mut s = stream("11111111");
    assert_eq!(scan_ending(&mut s), Ending::Data);
    // 3 bits in, then zero bytes and 00 00 01 B3.
    let mut s = stream("101 00000  00000000 00000000 00000000 00000001 10110011");
    s.advance(3);
    assert_eq!(scan_ending(&mut s), Ending::StartCode);
    assert_eq!(s.position(), 16, "aligned, at the 00 00 01");
    let mut s = stream("00000000 00000000 00000010");
    assert_eq!(scan_ending(&mut s), Ending::Error);
}
