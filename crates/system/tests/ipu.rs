//! The IPU end to end: registers, FIFO stores and both DMA channels.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const D_CTRL: u32 = 0x1000_e000;
const IPU_CMD: u32 = 0x1000_2000;
const IPU_CTRL: u32 = 0x1000_2010;
const IPU_IN_FIFO: u32 = 0x1000_7010;
const IPU_FROM: u32 = 0x1000_b000;
const IPU_TO: u32 = 0x1000_b400;
const CHCR: u32 = 0x00;
const MADR: u32 = 0x10;
const QWC: u32 = 0x20;
const TADR: u32 = 0x30;
const STR: u32 = 1 << 8;
const CHAIN: u32 = 1 << 2;
const DIR_FROM_MEMORY: u32 = 1;

const FDEC: u32 = 4 << 28;
const CSC: u32 = 7 << 28;
const BUSY: u32 = 1 << 31;

fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    for (n, word) in [0x1000_ffffu32, 0].into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
    }
    system.ee.set_pc(0x8000_1000);
    system.bus.write32(D_CTRL, 1);
    system
}

/// A white YCbCr macroblock as 24 quadwords.
fn white_macroblock() -> Vec<u128> {
    let mut bytes = [235u8; 384];
    bytes[256..].fill(128);
    bytes.chunks(16).map(|c| u128::from_le_bytes(c.try_into().unwrap())).collect()
}

const WHITE_RGB32: u128 = 0x80ff_ffff_80ff_ffff_80ff_ffff_80ff_ffff;

#[test]
fn fdec_through_registers_and_the_input_fifo() {
    let mut system = system();
    system.bus.write32(IPU_CMD, FDEC | 4);
    assert_ne!(system.bus.read32(IPU_CTRL) & BUSY, 0);
    system.bus.write128(
        IPU_IN_FIFO,
        u128::from_le_bytes([0xf1, 0x23, 0x45, 0x67, 0x89, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    assert_eq!(system.bus.read32(IPU_CTRL) & BUSY, 0);
    assert_eq!(system.bus.read64(IPU_CMD), 0x1234_5678, "DATA, not busy");
    assert_ne!(system.bus.intc.stat() & (1 << Interrupt::Ipu as u32), 0);
}

#[test]
fn csc_runs_on_dma_in_both_directions() {
    let mut system = system();
    let input = white_macroblock();
    for (n, &q) in input.iter().enumerate() {
        system.bus.write128(0x2_0000 + 16 * n as u32, q);
    }
    system.bus.write32(IPU_CMD, CSC | 1);
    system.bus.write32(IPU_FROM + MADR, 0x3_0000);
    system.bus.write32(IPU_FROM + QWC, 64);
    system.bus.write32(IPU_FROM + CHCR, STR);
    system.bus.write32(IPU_TO + MADR, 0x2_0000);
    system.bus.write32(IPU_TO + QWC, input.len() as u32);
    system.bus.write32(IPU_TO + CHCR, STR | DIR_FROM_MEMORY);
    system.run(10).unwrap();

    assert_eq!(system.bus.read32(IPU_TO + CHCR) & STR, 0, "IPU_TO finished");
    assert_eq!(system.bus.read32(IPU_FROM + CHCR) & STR, 0, "IPU_FROM finished");
    assert_eq!(system.bus.read128(0x3_0000), WHITE_RGB32);
    assert_eq!(system.bus.read128(0x3_0000 + 63 * 16), WHITE_RGB32);
    assert_eq!(system.bus.read32(IPU_CTRL) & BUSY, 0);
}

#[test]
fn ipu_to_chain_mode_follows_tags() {
    let mut system = system();
    let input = white_macroblock();
    // CNT with 12 quadwords inline, then END with the other 12.
    let mut chain = vec![u128::from((1u32 << 28) | 12)];
    chain.extend(&input[..12]);
    chain.push(u128::from((7u32 << 28) | 12));
    chain.extend(&input[12..]);
    for (n, &q) in chain.iter().enumerate() {
        system.bus.write128(0x2_0000 + 16 * n as u32, q);
    }
    system.bus.write32(IPU_CMD, CSC | 1);
    system.bus.write32(IPU_TO + TADR, 0x2_0000);
    system.bus.write32(IPU_TO + CHCR, STR | CHAIN | DIR_FROM_MEMORY);
    system.run(10).unwrap();
    assert_eq!(system.bus.read32(IPU_TO + CHCR) & STR, 0);
    assert_eq!(system.bus.read128(0x1000_7000), WHITE_RGB32, "output FIFO read");
}

const IDEC: u32 = 1 << 28;

/// Bits (0/1 characters, spaces ignored) as stream quadwords.
fn bitstream(bits: &str) -> Vec<u128> {
    let bits: String = bits.chars().filter(|c| !c.is_whitespace()).collect();
    bits.as_bytes()
        .chunks(128)
        .map(|chunk| {
            let padded = format!("{:0<128}", std::str::from_utf8(chunk).unwrap());
            u128::from_le_bytes(u128::from_str_radix(&padded, 2).unwrap().to_be_bytes())
        })
        .collect()
}

#[test]
fn idec_decodes_an_mpeg_slice_over_dma() {
    let mut system = system();
    // One intra macroblock ("1"), each block DC diff 0 then EOB, the end
    // of the slice (no increment), a start code and data for IPU_TOP.
    let flat = "100 10 100 10 100 10 100 10 00 10 00 10";
    let input =
        bitstream(&format!("1 {flat} 000 00000000 00000000 00000001 10110011 {}", "1".repeat(32)));
    for (n, &q) in input.iter().enumerate() {
        system.bus.write128(0x2_0000 + 16 * n as u32, q);
    }
    system.bus.write32(IPU_CMD, IDEC | (1 << 16));
    system.bus.write32(IPU_FROM + MADR, 0x3_0000);
    system.bus.write32(IPU_FROM + QWC, 64);
    system.bus.write32(IPU_FROM + CHCR, STR);
    system.bus.write32(IPU_TO + MADR, 0x2_0000);
    system.bus.write32(IPU_TO + QWC, input.len() as u32);
    system.bus.write32(IPU_TO + CHCR, STR | DIR_FROM_MEMORY);
    system.run(10).unwrap();

    assert_eq!(system.bus.read32(IPU_CTRL) & BUSY, 0);
    assert_ne!(system.bus.read32(IPU_CTRL) & (1 << 15), 0, "SCD");
    assert_eq!(system.bus.read32(IPU_FROM + CHCR) & STR, 0, "64 quadwords of RGB32");
    let grey = u128::from_le_bytes([130, 130, 130, 0x80].repeat(4).try_into().unwrap());
    assert_eq!(system.bus.read128(0x3_0000), grey);
    assert_eq!(system.bus.read32(0x1000_2030), 0x0000_01b3, "IPU_TOP");
}
