use super::*;

/// Field masks.
const XYZW: u32 = 0xf;
const X: u32 = 8;

fn bits(value: f32) -> u32 {
    value.to_bits()
}

/// Upper FMAC operation (`function` < 0x3c) with dest, ft, fs, fd.
fn up(function: u32, dest: u32, ft: u32, fs: u32, fd: u32) -> u32 {
    (dest << 21) | (ft << 16) | (fs << 11) | (fd << 6) | function
}

/// Upper special-2 operation by table index.
fn up2(index: u32, dest: u32, ft: u32, fs: u32) -> u32 {
    (dest << 21) | (ft << 16) | (fs << 11) | ((index >> 2) << 6) | 0x3c | (index & 3)
}

/// Lower operation with the usual fields.
fn lo(opcode: u32, dest: u32, t: u32, s: u32, low11: u32) -> u32 {
    (opcode << 25) | (dest << 21) | (t << 16) | (s << 11) | (low11 & 0x7ff)
}

/// Lower special operation by table index.
fn lo2(index: u32, dest: u32, t: u32, s: u32) -> u32 {
    lo(0x40, dest, t, s, ((index >> 2) << 6) | 0x3c | (index & 3))
}

const NOP_UPPER: u32 = 0x0000_02ff;
const NOP_LOWER: u32 = 0x8000_033c;
const E_BIT: u32 = 1 << 30;
const I_BIT: u32 = 1 << 31;

/// Loads `(upper, lower)` pairs at PC 0, ends with an E-bit pair and runs.
fn run(vu: &mut Vu, memory: &mut VuMemory, program: &[(u32, u32)]) -> Vec<VuOutput> {
    let mut pairs = program.to_vec();
    pairs.push((NOP_UPPER | E_BIT, NOP_LOWER));
    pairs.push((NOP_UPPER, NOP_LOWER));
    for (n, (upper, lower)) in pairs.into_iter().enumerate() {
        memory.write_micro_word(n * 8, lower);
        memory.write_micro_word(n * 8 + 4, upper);
    }
    let mut out = Vec::new();
    vu.start(Some(0));
    for _ in 0..100 {
        let mut produced = Vec::new();
        vu.run(memory, 10_000, &mut produced);
        out.extend(produced);
    }
    assert!(!vu.running(), "program ended");
    out
}

fn setup() -> (Vu, VuMemory) {
    (Vu::default(), VuMemory::vu1())
}

fn floats(v: [u32; 4]) -> [f32; 4] {
    v.map(f32::from_bits)
}

#[test]
fn arithmetic_with_broadcast_q_and_the_i_bit() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.0, 2.0, 3.0, 4.0].map(bits);
    run(
        &mut vu,
        &mut memory,
        &[
            // LOI 1.5 (the I bit makes the lower word a float).
            (NOP_UPPER | I_BIT, bits(1.5)),
            (up(0x1e, XYZW, 0, 1, 2), NOP_LOWER), // MULi vf2 = vf1 * I
            (up(0x03, XYZW, 1, 1, 3), NOP_LOWER), // ADDw vf3 = vf1 + vf1.w
            (up(0x2c, 0b0101, 1, 2, 4), NOP_LOWER), // SUB.yw vf4 = vf2 - vf1
        ],
    );
    assert_eq!(floats(vu.vf[2]), [1.5, 3.0, 4.5, 6.0]);
    assert_eq!(floats(vu.vf[3]), [5.0, 6.0, 7.0, 8.0]);
    assert_eq!(floats(vu.vf[4]), [0.0, 1.0, 0.0, 2.0]);
    assert_eq!(vu.vf[0], [0, 0, 0, bits(1.0)], "VF0 is constant");
}

#[test]
fn accumulator_chains_compute_a_matrix_product() {
    let (mut vu, mut memory) = setup();
    // Rows of a scale-by-2 matrix and the vector (1, 2, 3, 1).
    vu.vf[1] = [2.0, 0.0, 0.0, 0.0].map(bits);
    vu.vf[2] = [0.0, 2.0, 0.0, 0.0].map(bits);
    vu.vf[3] = [0.0, 0.0, 2.0, 0.0].map(bits);
    vu.vf[4] = [0.0, 0.0, 0.0, 1.0].map(bits);
    vu.vf[5] = [1.0, 2.0, 3.0, 1.0].map(bits);
    // ACC = row1 * v.x + row2 * v.y + row3 * v.z, then vf6 = ACC + row4 * v.w.
    run(
        &mut vu,
        &mut memory,
        &[
            (up2(0x18, XYZW, 5, 1), NOP_LOWER),   // MULAx
            (up2(0x09, XYZW, 5, 2), NOP_LOWER),   // MADDAy
            (up2(0x0a, XYZW, 5, 3), NOP_LOWER),   // MADDAz
            (up(0x0b, XYZW, 5, 4, 6), NOP_LOWER), // MADDw vf6 = ACC + vf4 * vf5.w
        ],
    );
    assert_eq!(floats(vu.vf[6]), [2.0, 4.0, 6.0, 1.0]);
}

#[test]
fn lower_reads_old_values_and_loses_write_conflicts() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.0; 4].map(bits);
    memory.write_qword(0, [bits(9.0); 4]);
    run(
        &mut vu,
        &mut memory,
        &[
            // ADD vf1 = vf1 + vf1 | MOVE vf2 = vf1 (sees the old vf1).
            (up(0x28, XYZW, 1, 1, 1), lo2(0x30, XYZW, 2, 1)),
            // ADD vf3 = vf1 + vf1 | LQ vf3 (discarded: same destination).
            (up(0x28, XYZW, 1, 1, 3), lo(0x00, XYZW, 3, 0, 0)),
        ],
    );
    assert_eq!(floats(vu.vf[2]), [1.0; 4]);
    assert_eq!(floats(vu.vf[3]), [4.0; 4]);
}

#[test]
fn branches_have_a_delay_slot_and_e_runs_one_more_pair() {
    let (mut vu, mut memory) = setup();
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, lo(0x08, 0, 2, 0, 3)), // IADDIU vi2 = vi0 + 3
            (NOP_UPPER, lo(0x40, 0, 1, 1, (1 << 6) | 0x32)), // IADDI vi1 = vi1 + 1
            (NOP_UPPER, NOP_LOWER),
            (NOP_UPPER, lo(0x29, 0, 2, 1, (-3i32) as u32)), // IBNE vi1, vi2, back to pair 1
            (NOP_UPPER, lo(0x40, 0, 3, 3, (1 << 6) | 0x32)), // delay slot: vi3 += 1
        ],
    );
    assert_eq!((vu.vi[1], vu.vi[3]), (3, 3));

    // The pair after an E bit still executes.
    let (mut vu, mut memory) = setup();
    for (n, (upper, lower)) in [
        (NOP_UPPER | E_BIT, NOP_LOWER),
        (NOP_UPPER, lo(0x08, 0, 5, 0, 7)),
        (NOP_UPPER, lo(0x08, 0, 6, 0, 7)),
    ]
    .into_iter()
    .enumerate()
    {
        memory.write_micro_word(n * 8, lower);
        memory.write_micro_word(n * 8 + 4, upper);
    }
    vu.start(Some(0));
    vu.run(&mut memory, 100, &mut Vec::new());
    assert_eq!((vu.vi[5], vu.vi[6], vu.running()), (7, 0, false));
}

#[test]
fn a_branch_right_after_a_vi_write_tests_the_old_value() {
    let (mut vu, mut memory) = setup();
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, lo(0x08, 0, 2, 0, 3)), // IADDIU vi2 = vi0 + 3
            (NOP_UPPER, lo(0x40, 0, 1, 1, (1 << 6) | 0x32)), // IADDI vi1 = vi1 + 1
            (NOP_UPPER, lo(0x29, 0, 2, 1, (-2i32) as u32)), // IBNE vi1, vi2, back to pair 1
            (NOP_UPPER, lo(0x40, 0, 3, 3, (1 << 6) | 0x32)), // delay slot: vi3 += 1
        ],
    );
    // The branch compares vi1 from before the IADDI, so the loop runs
    // once more than the register values suggest.
    assert_eq!((vu.vi[1], vu.vi[3]), (4, 4));
}

#[test]
fn bal_and_jr_link_and_return() {
    let (mut vu, mut memory) = setup();
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, lo(0x21, 0, 15, 0, 4)), // BAL vi15 → pair 5
            (NOP_UPPER, NOP_LOWER),             // delay slot
            (NOP_UPPER, lo(0x08, 0, 4, 0, 1)),  // return lands here: vi4 = 1
            (NOP_UPPER, lo(0x20, 0, 0, 0, 3)),  // B → pair 7 (the E-bit pair)
            (NOP_UPPER, NOP_LOWER),             // delay slot
            (NOP_UPPER, lo(0x24, 0, 0, 15, 0)), // pair 5: JR vi15
            (NOP_UPPER, NOP_LOWER),             // delay slot
        ],
    );
    assert_eq!((vu.vi[15], vu.vi[4]), (2, 1));
}

#[test]
fn loads_and_stores_with_increment_and_integer_fields() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1, 2, 3, 4];
    vu.vi[1] = 10;
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, lo2(0x35, XYZW, 1, 1)),      // SQI vf1, (vi1++)
            (NOP_UPPER, lo2(0x34, 0b0011, 2, 1)),    // LQI.zw vf2, (vi1++) — reads qword 11
            (NOP_UPPER, lo(0x04, 0b0100, 3, 0, 10)), // ILW.y vi3, 10(vi0)
            (NOP_UPPER, lo(0x05, 0b0001, 3, 0, 20)), // ISW.w vi3, 20(vi0)
            (NOP_UPPER, lo(0x01, 0b1000, 0, 1, 30)), // SQ.x vf1, 30(vi0)
        ],
    );
    assert_eq!(memory.read_qword(10), [1, 2, 3, 4]);
    assert_eq!(vu.vi[1], 12);
    assert_eq!(vu.vf[2], [0; 4]);
    assert_eq!(vu.vi[3], 2);
    assert_eq!(memory.read_qword(20), [0, 0, 0, 2]);
    assert_eq!(memory.read_qword(30), [1, 0, 0, 0]);
}

#[test]
fn fdiv_results_and_flags() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [6.0, 0.0, -4.0, 0.0].map(bits);
    vu.vf[2] = [3.0, 0.0, 16.0, 0.0].map(bits);
    // DIV Q = vf1.x / vf2.x
    let div = |fsf: u32, ftf: u32, t: u32, s: u32| lo2(0x38, (ftf << 2) | fsf, t, s);
    run(&mut vu, &mut memory, &[(NOP_UPPER, div(0, 0, 2, 1))]);
    assert_eq!((f32::from_bits(vu.q), vu.status & 0x30), (2.0, 0));
    run(&mut vu, &mut memory, &[(NOP_UPPER, div(0, 1, 2, 1))]); // 6 / 0
    assert_eq!((vu.q, vu.status & 0x30), (float::MAX, 0x20), "divide by zero");
    run(&mut vu, &mut memory, &[(NOP_UPPER, div(1, 1, 2, 1))]); // 0 / 0
    assert_eq!(vu.status & 0x30, 0x10, "invalid");
    assert_eq!(vu.status & 0xc00, 0xc00, "sticky I and D");
    // SQRT Q = sqrt(vf2.z); RSQRT Q = vf1.x / sqrt(vf2.z).
    run(&mut vu, &mut memory, &[(NOP_UPPER, lo2(0x39, 2 << 2, 2, 0))]);
    assert_eq!(f32::from_bits(vu.q), 4.0);
    run(&mut vu, &mut memory, &[(NOP_UPPER, lo2(0x3a, 2 << 2, 2, 1))]);
    assert_eq!(f32::from_bits(vu.q), 1.5);
    run(&mut vu, &mut memory, &[(NOP_UPPER, lo2(0x39, 2 << 2, 1, 0))]); // sqrt(-4)
    assert_eq!((f32::from_bits(vu.q), vu.status & 0x30), (2.0, 0x10));
}

#[test]
fn mac_and_status_flags_follow_fmac_results() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.0, -2.0, 0.0, 3.0].map(bits);
    vu.vf[2] = [1.0, 0.0, 0.0, 0.0].map(bits);
    run(
        &mut vu,
        &mut memory,
        &[
            (up(0x2c, XYZW, 2, 1, 3), NOP_LOWER), // SUB vf3 = vf1 - vf2: (0, -2, 0, 3)
            (NOP_UPPER, lo(0x1a, 0, 4, 5, 0)),    // FMAND vi4 = MAC & vi5
            (NOP_UPPER, lo(0x16, 0, 6, 0, 0x7ff)), // FSAND vi6 = status & 0x7ff
        ][..1],
    );
    assert_eq!(vu.mac, 0b1010 | (0b0100 << 4), "x and z zero, y negative");
    assert_eq!(vu.status & 0xf, 0b0011, "Z and S");
    assert_eq!(vu.status & 0xc0, 0xc0, "sticky");
    vu.vi[5] = 0xffff;
    run(
        &mut vu,
        &mut memory,
        &[(NOP_UPPER, lo(0x1a, 0, 4, 5, 0)), (NOP_UPPER, lo(0x16, 0, 6, 0, 0x7ff))],
    );
    assert_eq!((vu.vi[4], vu.vi[6]), (0x4a, 0xc3));
    // Overflow clamps with the O flag.
    vu.vf[7] = [f32::MAX; 4].map(bits);
    run(&mut vu, &mut memory, &[(up(0x28, X, 7, 7, 8), NOP_LOWER)]);
    assert_eq!((vu.vf[8][0], vu.mac >> 12), (float::MAX, 0b1000));
}

#[test]
fn clip_judgements_shift_and_fc_tests_read_them() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [2.0, -2.0, 0.5, 1.0].map(bits);
    run(
        &mut vu,
        &mut memory,
        &[
            (up2(0x1f, 0b1110, 1, 1), NOP_LOWER),   // CLIP vf1.xyz, vf1.w
            (NOP_UPPER, lo(0x12, 0, 0, 0, 0b0001)), // FCAND vi1 = clip & +x: not yet
            (NOP_UPPER, lo(0x08, 0, 3, 1, 0)),      // IADDIU vi3 = vi1
            (NOP_UPPER, NOP_LOWER),
            (NOP_UPPER, lo(0x12, 0, 0, 0, 0b0001)), // FCAND, four cycles after the CLIP
            (NOP_UPPER, lo(0x1c, 0, 2, 0, 0)),      // FCGET vi2
        ],
    );
    assert_eq!(vu.clip, 0b00_10_01);
    assert_eq!((vu.vi[3], vu.vi[1], vu.vi[2]), (0, 1, 0b1001));
    run(&mut vu, &mut memory, &[(up2(0x1f, 0b1110, 1, 1), NOP_LOWER)]);
    assert_eq!(vu.clip, 0b1001_001001, "previous judgement shifted up");
}

#[test]
fn conversions_abs_min_max_and_cross_product() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.5, -2.25, 100.0, -0.5].map(bits);
    vu.vf[2] = [0.0, 0.0, 1.0, 0.0].map(bits); // z
    vu.vf[3] = [1.0, 0.0, 0.0, 0.0].map(bits); // x
    run(
        &mut vu,
        &mut memory,
        &[
            (up2(0x15, XYZW, 4, 1), NOP_LOWER),     // FTOI4 vf4
            (up2(0x10, XYZW, 5, 4), NOP_LOWER),     // ITOF0 vf5 = vf4 as integers
            (up2(0x1d, XYZW, 6, 1), NOP_LOWER),     // ABS vf6
            (up(0x2b, XYZW, 3, 1, 7), NOP_LOWER),   // MAX vf7 = max(vf1, vf3)
            (up(0x1f, XYZW, 0, 1, 8), NOP_LOWER),   // MINIi vf8 = min(vf1, I=0)
            (up2(0x2e, 0b1110, 3, 2), NOP_LOWER),   // OPMULA ACC = vf2 × vf3 terms
            (up(0x2e, 0b1110, 2, 3, 9), NOP_LOWER), // OPMSUB vf9 = z × x = y
        ],
    );
    assert_eq!(vu.vf[4], [24, (-36i32) as u32, 1600, (-8i32) as u32]);
    assert_eq!(floats(vu.vf[5]), [24.0, -36.0, 1600.0, -8.0]);
    assert_eq!(floats(vu.vf[6]), [1.5, 2.25, 100.0, 0.5]);
    assert_eq!(floats(vu.vf[7]), [1.5, 0.0, 100.0, 0.0]);
    assert_eq!(floats(vu.vf[8]), [0.0, -2.25, 0.0, -0.5]);
    assert_eq!(floats(vu.vf[9])[..3], [0.0, 1.0, 0.0]);
}

/// Native code skips the clamp of operands the block computed itself
/// (`native::Builder::clean`); operands from anywhere else, and results
/// that may carry them through (MAX, MOVE, ABS, a partial load), must
/// still be clamped. Special values everywhere else check both.
#[test]
fn native_operands_computed_in_the_block_match_the_interpreter() {
    let (mut vu, mut memory) = setup();
    // A denormal, an exponent of 255 below the largest value, a negative
    // denormal, and normal numbers.
    vu.vf[1] = [0x0000_0001, 0x7f80_0001, 0x8000_0005, bits(2.0)];
    vu.vf[2] = [bits(1.0), bits(0.5), bits(-3.0), 0x0040_0000];
    memory.write_qword(0, [1, 0x7f80_0010, 5, 0x8000_0001]);
    vu.i = 0x7fc0_0000;
    let program = [
        (up(0x28, XYZW, 2, 1, 3), NOP_LOWER), // ADD vf3 = vf1 + vf2
        (up(0x2a, XYZW, 3, 3, 4), NOP_LOWER), // MUL vf4 = vf3 × vf3
        (up(0x2b, XYZW, 2, 1, 5), NOP_LOWER), // MAX vf5 = max(vf1, vf2)
        (up(0x28, XYZW, 4, 5, 6), lo2(0x31, XYZW, 7, 3)), // ADD vf6 = vf5 + vf4; MR32 vf7
        (up(0x2a, XYZW, 1, 7, 8), lo(0x00, 0b1100, 3, 0, 0)), // MUL vf8 = vf7 × vf1; LQ.xy vf3
        (up(0x28, XYZW, 4, 3, 9), lo2(0x30, XYZW, 10, 4)), // ADD vf9 = vf3 + vf4; MOVE vf10
        (up(0x18, XYZW, 1, 10, 11), NOP_LOWER), // MULx vf11 = vf10 × vf1.x
        (up(0x19, XYZW, 4, 1, 12), NOP_LOWER), // MULy vf12 = vf1 × vf4.y
        (up2(0x10, XYZW, 13, 1), NOP_LOWER),  // ITOF0 vf13 = vf1
        (up(0x28, XYZW, 13, 13, 14), NOP_LOWER), // ADD vf14 = vf13 + vf13
        (up2(0x14, XYZW, 15, 4), NOP_LOWER),  // FTOI0 vf15 = vf4
        (up(0x28, XYZW, 2, 15, 16), NOP_LOWER), // ADD vf16 = vf15 + vf2
        (up2(0x1d, XYZW, 17, 1), NOP_LOWER),  // ABS vf17 = |vf1|
        (up(0x28, XYZW, 4, 17, 18), NOP_LOWER), // ADD vf18 = vf17 + vf4
        (up2(0x2a, XYZW, 2, 1), NOP_LOWER),   // MULA ACC = vf1 × vf2
        (up(0x29, XYZW, 4, 3, 19), NOP_LOWER), // MADD vf19 = ACC + vf3 × vf4
        (up(0x29, XYZW, 4, 4, 20), NOP_LOWER), // MADD vf20 = ACC + vf4 × vf4
        (up(0x22, XYZW, 0, 19, 21), NOP_LOWER), // ADDi vf21 = vf19 + I
    ];
    let (mut reference, mut reference_memory) = (vu.clone(), memory.clone());
    reference.set_native(false);
    run(&mut vu, &mut memory, &program);
    run(&mut reference, &mut reference_memory, &program);
    for register in 0..32 {
        assert_eq!(vu.vf[register], reference.vf[register], "vf{register}");
    }
    assert_eq!(vu.acc, reference.acc, "acc");
    assert_eq!((vu.mac, vu.status, vu.clip), (reference.mac, reference.status, reference.clip));
}

/// A jump to a register leaves native code through the dispatch table
/// for the block at its target and the pipeline it leaves, with FMAC
/// results still in flight on both sides of the call and the return.
#[test]
fn native_register_jumps_match_the_interpreter() {
    let (mut vu, mut memory) = setup();
    vu.vf[2] = [1.5, -2.0, 0.25, 3.0].map(bits);
    vu.vf[3] = [1.0, 2.0, 3.0, 4.0].map(bits);
    let program = [
        (NOP_UPPER, lo(0x08, 0, 1, 0, 20)),   // IADDIU vi1 = 20
        (NOP_UPPER, lo(0x21, 0, 15, 0, 6)),   // loop: BAL vi15 → pair 8
        (up(0x28, XYZW, 2, 3, 3), NOP_LOWER), // delay slot: ADD vf3 += vf2
        (up(0x28, XYZW, 3, 4, 4), lo(0x40, 0, 1, 1, (0x1f << 6) | 0x32)), // ADD vf4 += vf3; vi1 -= 1
        (NOP_UPPER, lo(0x29, 0, 0, 1, (-4i32) as u32)),                   // IBNE vi1, vi0 → loop
        (NOP_UPPER, NOP_LOWER),                                           // delay slot
        (NOP_UPPER, lo(0x20, 0, 0, 0, 4)), // B → pair 11 (the E-bit pair)
        (NOP_UPPER, NOP_LOWER),            // delay slot
        (up(0x2a, XYZW, 2, 3, 5), lo(0x40, 0, 2, 2, (1 << 6) | 0x32)), // pair 8: MUL vf5; vi2 += 1
        (NOP_UPPER, lo(0x24, 0, 0, 15, 0)), // JR vi15
        (up(0x28, XYZW, 5, 6, 6), NOP_LOWER), // delay slot: ADD vf6 += vf5
    ];
    let (mut reference, mut reference_memory) = (vu.clone(), memory.clone());
    reference.set_native(false);
    for _ in 0..2 {
        run(&mut vu, &mut memory, &program);
        run(&mut reference, &mut reference_memory, &program);
    }
    assert_eq!(vu.vi, reference.vi);
    // (IBNE reads vi1 from before the decrement: 21 calls a run.)
    assert_eq!(vu.vi[2], 42);
    for register in 0..32 {
        assert_eq!(vu.vf[register], reference.vf[register], "vf{register}");
    }
    assert_eq!((vu.mac, vu.status, vu.clip), (reference.mac, reference.status, reference.clip));
}

/// A branch sees the value an integer register had before the pair in
/// front of it wrote it, also when that pair is the delay slot ending the
/// block before, and when it wrote the register twice in a row.
#[test]
fn native_branches_after_late_integer_writes_match_the_interpreter() {
    let (vu, memory) = setup();
    let add = |register: u32, value: u32| lo(0x08, 0, register, register, value); // IADDIU
    let branch = |register: u32| lo(0x29, 0, 0, register, 2); // IBNE → past the next two pairs
    for first in 1..3 {
        for second in 1..3 {
            for tested in 1..3 {
                for gap in 0..2 {
                    let mut program = vec![
                        (NOP_UPPER, lo(0x20, 0, 0, 0, 1)), // B → pair 2
                        (NOP_UPPER, add(first, 1)),        // delay slot
                        (NOP_UPPER, add(second, 0xffff & 0x7ff)),
                    ];
                    program.extend(std::iter::repeat_n((NOP_UPPER, NOP_LOWER), gap));
                    program.extend([
                        (NOP_UPPER, branch(tested)),
                        (NOP_UPPER, NOP_LOWER),
                        (NOP_UPPER, add(3, 1)), // skipped if taken
                        (NOP_UPPER, lo(0x20, 0, 0, 0, 1)),
                        (NOP_UPPER, add(tested, 5)),
                        (NOP_UPPER, branch(tested)), // first pair of its block
                        (NOP_UPPER, NOP_LOWER),
                        (NOP_UPPER, add(4, 1)),
                    ]);
                    let (mut native, mut native_memory) = (vu.clone(), memory.clone());
                    let (mut reference, mut reference_memory) = (vu.clone(), memory.clone());
                    reference.set_native(false);
                    for _ in 0..2 {
                        run(&mut native, &mut native_memory, &program);
                        run(&mut reference, &mut reference_memory, &program);
                        assert_eq!(native.vi, reference.vi, "{first} {second} {tested} {gap}");
                    }
                }
            }
        }
    }
}

#[test]
fn flag_words_keep_mac_and_status_flags() {
    use super::pipeline::{flag_word, group_flags, split_flag_word};
    for mac in [0, 1, 0x8421, 0x00f0, 0x1000, 0xffff, 0x0800] {
        for status in 0..0x1000 {
            assert_eq!(split_flag_word(flag_word(mac, status)), (mac, status), "{mac:#x}");
        }
        // An FMAC result's word is its MAC flags.
        assert_eq!(flag_word(mac, group_flags(mac)), u64::from(mac));
    }
    assert_eq!(group_flags(0x4020), 0b1010);
}

/// Blocks run one after another, each linking the exit it left through
/// to the next, in an arena that fills every few blocks: the exit the
/// block before left through goes with the arena when compiling the next
/// one empties it, and is not linked.
#[test]
fn native_links_survive_the_arena_filling_up() {
    let (mut vu, mut memory) = setup();
    vu.native = Some(Box::new(native::Native::with_arena_size(4096)));
    vu.vf[2] = [1.5, -2.0, 0.25, 3.0].map(bits);
    let mut program = Vec::new();
    for _ in 0..40 {
        program.push((up(0x28, XYZW, 2, 3, 3), NOP_LOWER)); // ADD vf3 += vf2
        program.push((NOP_UPPER, lo(0x20, 0, 0, 0, 1))); // B → the next block
        program.push((NOP_UPPER, lo(0x40, 0, 1, 1, (0x1f << 6) | 0x32))); // vi1 -= 1
    }
    let (mut reference, mut reference_memory) = (vu.clone(), memory.clone());
    reference.set_native(false);
    for _ in 0..2 {
        run(&mut vu, &mut memory, &program);
        run(&mut reference, &mut reference_memory, &program);
    }
    assert_eq!(vu.vi, reference.vi);
    assert_eq!(vu.vi[1], (-80i16) as u16);
    assert_eq!(vu.vf[3], reference.vf[3]);
}

#[test]
fn integer_ops_flags_random_efu_and_xgkick() {
    let (mut vu, mut memory) = setup();
    vu.vi[1] = 0x00f0;
    vu.vi[2] = 0x0f0f;
    vu.vf[1] = [3.0, 4.0, 0.0, 0.0].map(bits);
    let out = run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, lo(0x40, 0, 2, 1, (3 << 6) | 0x34)), // IAND vi3 = vi1 & vi2
            (NOP_UPPER, lo(0x40, 0, 2, 1, (4 << 6) | 0x35)), // IOR vi4
            (NOP_UPPER, lo(0x40, 0, 2, 1, (5 << 6) | 0x31)), // ISUB vi5 = vi1 - vi2
            (NOP_UPPER, lo(0x09, 0, 6, 0, 1)),               // ISUBIU vi6 = 0 - 1
            (NOP_UPPER, lo2(0x72, 0b1110, 0, 1)),            // ELENG P = |vf1.xyz|
            (NOP_UPPER, lo2(0x64, XYZW, 10, 0)),             // MFP vf10: P is not ready
            (NOP_UPPER, lo2(0x7b, 0, 0, 0)),                 // WAITP
            (NOP_UPPER, lo2(0x64, XYZW, 7, 0)),              // MFP vf7
            (NOP_UPPER, lo2(0x3d, XYZW, 8, 6)),              // MFIR vf8 = vi6 sign-extended
            (NOP_UPPER, lo2(0x40, XYZW, 9, 0)),              // RNEXT vf9
            (NOP_UPPER, lo2(0x6c, 0, 0, 1)),                 // XGKICK vi1
        ],
    );
    assert_eq!((vu.vi[3], vu.vi[4], vu.vi[5], vu.vi[6]), (0x0000, 0x0fff, 0xf1e1, 0xffff));
    assert_eq!((floats(vu.vf[10]), floats(vu.vf[7])), ([0.0; 4], [5.0; 4]));
    assert_eq!(vu.vf[8], [u32::MAX; 4]);
    assert_eq!(vu.vf[9][0] & 0xff80_0000, 0x3f80_0000, "random in [1, 2)");
    assert_eq!(out, [VuOutput::Kick(0xf0)]);
}

#[test]
fn q_keeps_its_old_value_until_the_divide_finishes() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [6.0, 3.0, 2.0, 1.0].map(bits);
    let div = |fsf: u32, ftf: u32| lo2(0x38, (ftf << 2) | fsf, 1, 1);
    run(&mut vu, &mut memory, &[(NOP_UPPER, div(0, 1))]); // Q = 6 / 3
    assert_eq!(f32::from_bits(vu.q), 2.0);
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, div(0, 2)),                     // Q = 6 / 2, seven cycles from now
            (up(0x1c, X, 0, 1, 2), NOP_LOWER),          // MULq vf2.x = vf1.x * Q: still 2
            (up(0x1c, X, 0, 1, 3), lo2(0x3b, 0, 0, 0)), // MULq vf3.x | WAITQ: the new Q
        ],
    );
    assert_eq!((floats(vu.vf[2])[0], floats(vu.vf[3])[0]), (12.0, 18.0));

    // A second divide waits for the first, which is then visible.
    run(
        &mut vu,
        &mut memory,
        &[
            (NOP_UPPER, div(0, 1)),            // Q = 2
            (NOP_UPPER, div(0, 3)),            // Q = 6, after the first completes
            (up(0x1c, X, 0, 1, 4), NOP_LOWER), // MULq vf4.x: the first quotient
        ],
    );
    assert_eq!(floats(vu.vf[4])[0], 12.0);
}

#[test]
fn flags_arrive_four_cycles_late_and_hazards_stall() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.0; 4].map(bits);
    vu.vi[5] = 0xffff;
    let fmand = |t: u32| lo(0x1a, 0, t, 5, 0); // FMAND vi<t> = MAC & vi5
    let zero = up(0x2c, XYZW, 1, 1, 2); // SUB vf2 = vf1 - vf1: all four Z flags
    run(
        &mut vu,
        &mut memory,
        &[
            (zero, NOP_LOWER),
            (NOP_UPPER, fmand(1)),
            (NOP_UPPER, fmand(2)),
            (NOP_UPPER, fmand(3)),
            (NOP_UPPER, fmand(4)),
        ],
    );
    assert_eq!((vu.vi[1], vu.vi[2], vu.vi[3], vu.vi[4]), (0, 0, 0, 0xf));

    // Reading vf2 right after it is written stalls the pair until the
    // result is there, by which time its flags are too.
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1.0; 4].map(bits);
    vu.vi[5] = 0xffff;
    let max = up(0x2b, XYZW, 2, 2, 3); // MAX vf3 = max(vf2, vf2): no flags of its own
    run(&mut vu, &mut memory, &[(zero, NOP_LOWER), (max, fmand(1))]);
    assert_eq!(vu.vi[1], 0xf);
}

#[test]
fn xgkick_is_handed_over_after_the_next_pair_and_before_later_stores() {
    let (mut vu, mut memory) = setup();
    vu.vf[1] = [1; 4];
    vu.vf[2] = [2; 4];
    let store = |fs: u32| lo(0x01, XYZW, 0, fs, 0); // SQ vf<fs>, 0(vi0)
    for (n, (upper, lower)) in [
        (NOP_UPPER, lo2(0x6c, 0, 0, 0)), // XGKICK vi0
        (NOP_UPPER, store(1)),           // still part of the packet
        (NOP_UPPER, store(2)),           // the next packet being built
        (NOP_UPPER | E_BIT, NOP_LOWER),
        (NOP_UPPER, NOP_LOWER),
    ]
    .into_iter()
    .enumerate()
    {
        memory.write_micro_word(n * 8, lower);
        memory.write_micro_word(n * 8 + 4, upper);
    }
    vu.start(Some(0));
    let mut out = Vec::new();
    vu.run(&mut memory, 100, &mut out);
    assert_eq!(out, [VuOutput::Kick(0)]);
    assert!(vu.running(), "the program waits for the packet to be read");
    assert_eq!(memory.read_qword(0), [1; 4]);
    out.clear();
    vu.run(&mut memory, 100, &mut out);
    assert!(out.is_empty() && !vu.running());
    assert_eq!(memory.read_qword(0), [2; 4]);
}

/// What an FMAC code computes, for [`reference_fmac`].
#[derive(Clone, Copy)]
enum Arith {
    Add,
    Sub,
    Mul,
    Madd,
    Msub,
    Max,
    Min,
}

/// Where its second operand comes from.
#[derive(Clone, Copy)]
enum Second {
    Vector,
    Broadcast,
    Q,
    I,
}

/// Every FMAC arithmetic code: table index (`special` for the accumulator
/// forms), arithmetic and second operand.
fn fmac_codes() -> Vec<(u32, bool, Arith, Second)> {
    use Arith::{Add, Madd, Max, Min, Msub, Mul, Sub};
    use Second::{Broadcast, I, Q, Vector};
    let mut codes = Vec::new();
    for special in [false, true] {
        let broadcast: &[(u32, Arith)] = if special {
            &[(0x00, Add), (0x04, Sub), (0x08, Madd), (0x0c, Msub), (0x18, Mul)]
        } else {
            &[
                (0x00, Add),
                (0x04, Sub),
                (0x08, Madd),
                (0x0c, Msub),
                (0x10, Max),
                (0x14, Min),
                (0x18, Mul),
            ]
        };
        for &(base, arith) in broadcast {
            codes.extend((0..4).map(|field| (base + field, special, arith, Broadcast)));
        }
        codes.extend([
            (0x1c, special, Mul, Q),
            (0x1e, special, Mul, I),
            (0x20, special, Add, Q),
            (0x21, special, Madd, Q),
            (0x22, special, Add, I),
            (0x23, special, Madd, I),
            (0x24, special, Sub, Q),
            (0x25, special, Msub, Q),
            (0x26, special, Sub, I),
            (0x27, special, Msub, I),
            (0x28, special, Add, Vector),
            (0x29, special, Madd, Vector),
            (0x2a, special, Mul, Vector),
            (0x2c, special, Sub, Vector),
            (0x2d, special, Msub, Vector),
        ]);
    }
    codes.extend([
        (0x1d, false, Max, I),
        (0x1f, false, Min, I),
        (0x2b, false, Max, Vector),
        (0x2f, false, Min, Vector),
    ]);
    codes
}

/// One field of an FMAC operation, written out the slow and obvious way:
/// the value and its zero, sign, underflow and overflow flags.
fn reference_fmac(arith: Arith, acc: u32, a: u32, b: u32) -> (u32, [bool; 4]) {
    // Operands have no denormals, infinities or NaNs.
    let operand = |bits: u32| match (bits >> 23) & 0xff {
        0 => f32::from_bits(bits & 0x8000_0000),
        0xff => f32::from_bits((bits & 0x8000_0000) | 0x7f7f_ffff),
        _ => f32::from_bits(bits),
    };
    let ordered = |bits: u32| {
        let magnitude = i64::from(bits & 0x7fff_ffff);
        if bits >> 31 == 1 { -magnitude - 1 } else { magnitude }
    };
    let exact = match arith {
        Arith::Max => return (if ordered(a) > ordered(b) { a } else { b }, [false; 4]),
        Arith::Min => return (if ordered(a) < ordered(b) { a } else { b }, [false; 4]),
        Arith::Add => operand(a) + operand(b),
        Arith::Sub => operand(a) - operand(b),
        Arith::Mul => operand(a) * operand(b),
        Arith::Madd => operand(acc) + operand(a) * operand(b),
        Arith::Msub => operand(acc) - operand(a) * operand(b),
    };
    let bits = exact.to_bits();
    let (sign, magnitude) = (bits & 0x8000_0000, bits & 0x7fff_ffff);
    let negative = sign != 0;
    match magnitude >> 23 {
        _ if magnitude == 0 => (bits, [true, negative, false, false]),
        0 => (sign, [true, negative, true, false]),
        0xff => (sign | 0x7f7f_ffff, [false, negative, false, true]),
        _ => (bits, [false, negative, false, false]),
    }
}

#[test]
fn specialised_fmac_handlers_match_the_reference_arithmetic() {
    // Values at and around every special case, then pseudo-random bits.
    let special: [u32; 12] = [
        0,
        0x8000_0000,
        0x0000_0001,
        0x807f_ffff,
        0x0080_0000,
        0x7f7f_ffff,
        0xff7f_ffff,
        0x7f80_0000,
        0xffc0_0000,
        0x3f80_0000,
        0xbf80_0000,
        0x7e80_0000,
    ];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let pick = (seed >> 40) as usize;
        if pick % 3 == 0 { special[(pick / 3) % special.len()] } else { (seed >> 8) as u32 }
    };
    let mut vu = Vu::default();
    for (code, to_acc, arith, second) in fmac_codes() {
        for round in 0..400u32 {
            for register in &mut vu.vf[1..] {
                *register = std::array::from_fn(|_| next());
            }
            vu.acc = std::array::from_fn(|_| next());
            (vu.q, vu.i) = (next(), next());
            let (dest, ft, fs, fd) =
                (round % 16, 1 + round % 31, 1 + (round / 3) % 31, 1 + round % 7);
            let op = if to_acc { up2(code, dest, ft, fs) } else { up(code, dest, ft, fs, fd) };
            let result = vu.upper(op);

            let (target, mask, value) = match (to_acc, result.vf, result.acc) {
                (false, Some((register, mask, value)), None) => (Some(register), mask, value),
                (true, None, Some((mask, value))) => (None, mask, value),
                _ => panic!("code {code:#x} (acc {to_acc}) wrote to the wrong place"),
            };
            assert_eq!((target, u32::from(mask)), ((!to_acc).then_some(fd as usize), dest));
            let mut mac = 0u16;
            for (k, &actual) in value.iter().enumerate() {
                if dest & (8 >> k) == 0 {
                    continue;
                }
                let b = match second {
                    Second::Vector => vu.vf[ft as usize][k],
                    Second::Broadcast => vu.vf[ft as usize][(code & 3) as usize],
                    Second::Q => vu.q,
                    Second::I => vu.i,
                };
                let a = vu.vf[fs as usize][k];
                let (expected, flags) = reference_fmac(arith, vu.acc[k], a, b);
                assert_eq!(
                    actual, expected,
                    "code {code:#x} acc {to_acc} field {k}: {a:#010x} op {b:#010x}, ACC {:#010x}",
                    vu.acc[k]
                );
                for (group, &flag) in flags.iter().enumerate() {
                    mac |= u16::from(flag) << (4 * group + 3 - k);
                }
            }
            let flagless = matches!(arith, Arith::Max | Arith::Min);
            assert_eq!(result.mac, (!flagless).then_some(mac), "code {code:#x} acc {to_acc}");
        }
    }
}
