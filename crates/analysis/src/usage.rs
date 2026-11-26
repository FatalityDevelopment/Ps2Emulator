//! What one R5900 instruction does to the GPRs and to control flow, as far
//! as static analysis needs: [`usage`].

/// How an instruction changes control flow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flow {
    /// Falls through to the next instruction.
    #[default]
    None,
    /// Conditional branch with a delay slot (`beq`, `bgez`, `bc1t`, ...).
    Branch,
    /// Conditional branch-likely: the delay slot runs only when taken.
    BranchLikely,
    /// Never falls through: `j`, `jr`, `b` (`beq zero, zero`).
    Jump,
    /// Returns after the delay slot: `jal`, `jalr`, `bal`.
    Call,
}

/// The GPRs an instruction reads and writes (bit `n` for GPR `n`; `zero`
/// never appears), and its control flow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// GPRs read.
    pub reads: u32,
    /// GPRs written.
    pub writes: u32,
    /// Control flow.
    pub flow: Flow,
}

const fn bit(reg: u32) -> u32 {
    if reg == 0 { 0 } else { 1 << reg }
}

const fn alu(reads: u32, dest: u32) -> Usage {
    Usage { reads, writes: bit(dest), flow: Flow::None }
}

const fn reads(reads: u32) -> Usage {
    Usage { reads, writes: 0, flow: Flow::None }
}

const fn writes(dest: u32) -> Usage {
    Usage { reads: 0, writes: bit(dest), flow: Flow::None }
}

const fn flow(reads: u32, flow: Flow) -> Usage {
    Usage { reads, writes: 0, flow }
}

/// Classifies `word`. Unknown or reserved encodings read and write nothing.
pub const fn usage(word: u32) -> Usage {
    let op = word >> 26;
    let rs = (word >> 21) & 0x1f;
    let rt = (word >> 16) & 0x1f;
    let rd = (word >> 11) & 0x1f;
    let funct = word & 0x3f;
    match op {
        0x00 => match funct {
            // sll, srl, sra, dsll, dsrl, dsra, dsll32, dsrl32, dsra32
            0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => alu(bit(rt), rd),
            // variable shifts; add, sub, logic, set-less-than, doubleword add/sub
            0x04 | 0x06 | 0x07 | 0x14 | 0x16 | 0x17 | 0x20..=0x27 | 0x2a..=0x2f => {
                alu(bit(rs) | bit(rt), rd)
            }
            0x08 => flow(bit(rs), Flow::Jump), // jr
            0x09 => Usage { reads: bit(rs), writes: bit(rd), flow: Flow::Call }, // jalr
            0x0a | 0x0b => alu(bit(rs) | bit(rt) | bit(rd), rd), // movz, movn
            0x10 | 0x12 | 0x28 => writes(rd),  // mfhi, mflo, mfsa
            0x11 | 0x13 | 0x29 => reads(bit(rs)), // mthi, mtlo, mtsa
            0x18 | 0x19 => alu(bit(rs) | bit(rt), rd), // mult, multu (rd = LO)
            // div, divu, traps
            0x1a | 0x1b | 0x30..=0x34 | 0x36 => reads(bit(rs) | bit(rt)),
            _ => Usage { reads: 0, writes: 0, flow: Flow::None }, // syscall, break, sync
        },
        0x01 => match rt {
            // bltz, bgez (bgez zero: b)
            0x00 | 0x01 => {
                flow(bit(rs), if rs == 0 && rt == 0x01 { Flow::Jump } else { Flow::Branch })
            }
            0x02 | 0x03 => flow(bit(rs), Flow::BranchLikely), // bltzl, bgezl
            // bltzal, bgezal, bltzall, bgezall (bgezal zero: bal)
            0x10..=0x13 => Usage {
                reads: bit(rs),
                writes: bit(31),
                flow: if rs == 0 && rt == 0x11 { Flow::Call } else { Flow::Branch },
            },
            _ => reads(bit(rs)), // trap-immediates, mtsab, mtsah
        },
        0x02 => flow(0, Flow::Jump), // j
        0x03 => Usage { reads: 0, writes: bit(31), flow: Flow::Call }, // jal
        // beq, bne (beq zero, zero: b)
        0x04 | 0x05 => flow(
            bit(rs) | bit(rt),
            if op == 0x04 && rs == 0 && rt == 0 { Flow::Jump } else { Flow::Branch },
        ),
        0x06 | 0x07 => flow(bit(rs), Flow::Branch), // blez, bgtz
        0x14 | 0x15 => flow(bit(rs) | bit(rt), Flow::BranchLikely), // beql, bnel
        0x16 | 0x17 => flow(bit(rs), Flow::BranchLikely), // blezl, bgtzl
        // addi, addiu, slti, sltiu, andi, ori, xori, daddi, daddiu
        0x08..=0x0e | 0x18 | 0x19 => alu(bit(rs), rt),
        0x0f => alu(0, rt), // lui
        0x10..=0x12 => {
            if rs == 0x08 {
                // bc0f, bc0t, bc1f, bc1t, bc2f, bc2t and their likely forms
                flow(0, if rt & 2 != 0 { Flow::BranchLikely } else { Flow::Branch })
            } else if rs <= 0x03 {
                writes(rt) // mfc, cfc, qmfc2
            } else if rs <= 0x07 {
                reads(bit(rt)) // mtc, ctc, qmtc2
            } else {
                Usage { reads: 0, writes: 0, flow: Flow::None }
            }
        }
        0x1c => match funct {
            0x10 | 0x12 | 0x30 => writes(rd),        // mfhi1, mflo1, pmfhl
            0x11 | 0x13 => reads(bit(rs)),           // mthi1, mtlo1
            0x1a | 0x1b => reads(bit(rs) | bit(rt)), // div1, divu1
            0x09 if matches!((word >> 6) & 0x1f, 0x08 | 0x09) => writes(rd), // pmfhi, pmflo
            _ => alu(bit(rs) | bit(rt), rd),         // madd and the parallel ops
        },
        // ldl, ldr, lwl, lwr merge into rt
        0x1a | 0x1b | 0x22 | 0x26 => alu(bit(rs) | bit(rt), rt),
        // lq, lb, lh, lw, lbu, lhu, lwu, ld
        0x1e | 0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27 | 0x37 => alu(bit(rs), rt),
        // sq, sb, sh, swl, sw, sdl, sdr, swr, sd
        0x1f | 0x28..=0x2e | 0x3f => reads(bit(rs) | bit(rt)),
        // cache, lwc1, pref, lqc2, swc1, sqc2
        0x2f | 0x31 | 0x33 | 0x36 | 0x39 | 0x3e => reads(bit(rs)),
        _ => Usage { reads: 0, writes: 0, flow: Flow::None },
    }
}

/// Target of a `j`/`jal` at `pc`.
pub const fn jump_target(pc: u32, word: u32) -> u32 {
    (pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2)
}

/// Target of a PC-relative branch at `pc`.
pub const fn branch_target(pc: u32, word: u32) -> u32 {
    let offset = (word as u16 as i16 as i32) << 2;
    pc.wrapping_add(4).wrapping_add(offset as u32)
}

/// The static target of a jump, call or branch at `pc` (not `jr`/`jalr`).
pub const fn static_target(pc: u32, word: u32) -> Option<u32> {
    let op = word >> 26;
    if op == 0x02 || op == 0x03 {
        return Some(jump_target(pc, word));
    }
    if op != 0x00 && !matches!(usage(word).flow, Flow::None) {
        return Some(branch_target(pc, word));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_jumps_and_branches() {
        assert_eq!(usage(0x0c00_0400).flow, Flow::Call); // jal
        assert_eq!(usage(0x0c00_0400).writes, 1 << 31);
        assert_eq!(usage(0x03e0_0008).flow, Flow::Jump); // jr ra
        assert_eq!(usage(0x1000_fffe).flow, Flow::Jump); // b
        assert_eq!(usage(0x1440_fffe).flow, Flow::Branch); // bne v0, zero
        assert_eq!(usage(0x0411_0004).flow, Flow::Call); // bal
        assert_eq!(usage(0x4501_0002).flow, Flow::Branch); // bc1t
        assert_eq!(usage(0x4503_0002).flow, Flow::BranchLikely); // bc1tl
    }

    #[test]
    fn register_writes() {
        assert_eq!(usage(0x3c04_0030).writes, 1 << 4); // lui a0
        assert_eq!(usage(0x0005_2025).writes, 1 << 4); // or a0, zero, a1 (move)
        assert_eq!(usage(0x8c82_0008).writes, 1 << 2); // lw v0, 8(a0)
        assert_eq!(usage(0xac82_0008).writes, 0); // sw v0, 8(a0)
        assert_eq!(usage(0x3c00_0030).writes, 0, "writes to zero are dropped");
    }

    #[test]
    fn targets() {
        assert_eq!(static_target(0x8000_0000, 0x0c00_0400), Some(0x8000_1000));
        assert_eq!(static_target(0x8000_1000, 0x1440_fffe), Some(0x8000_0ffc));
        assert_eq!(static_target(0x8000_1000, 0x03e0_0008), None);
    }
}
