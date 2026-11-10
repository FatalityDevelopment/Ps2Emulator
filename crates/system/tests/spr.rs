//! Scratchpad DMA (channels 8 and 9): normal, chain and interleave modes.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System};

const D_CTRL: u32 = 0x1000_e000;
const D_SQWC: u32 = 0x1000_e030;
const FROM_SPR: u32 = 0x1000_d000;
const TO_SPR: u32 = 0x1000_d400;
const CHCR: u32 = 0x00;
const MADR: u32 = 0x10;
const QWC: u32 = 0x20;
const TADR: u32 = 0x30;
const SADR: u32 = 0x80;
const STR: u32 = 1 << 8;
const CHAIN: u32 = 1 << 2;
const INTERLEAVE: u32 = 2 << 2;
const TTE: u32 = 1 << 6;

fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    for (n, word) in [0x1000_ffffu32, 0].into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
    }
    system.ee.set_pc(0x8000_1000);
    system.bus.write32(D_CTRL, 1);
    system
}

fn spr(system: &System, offset: usize) -> u128 {
    u128::from_le_bytes(system.ee.scratchpad()[offset..offset + 16].try_into().unwrap())
}

fn set_spr(system: &mut System, offset: usize, value: u128) {
    system.ee.scratchpad_mut()[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
}

/// A DMA tag quadword with `qwc`, `id` and `addr` in its low half.
fn tag(qwc: u32, id: u32, addr: u32) -> u128 {
    u128::from(qwc | (id << 28)) | (u128::from(addr) << 32)
}

fn start(system: &mut System, channel: u32, chcr: u32) {
    system.bus.write32(channel + CHCR, chcr | STR);
    system.run(4).unwrap();
    assert_eq!(system.bus.read32(channel + CHCR) & STR, 0, "finished");
}

#[test]
fn normal_mode_copies_both_ways() {
    let mut system = system();
    system.bus.write128(0x2_0000, 0x1111);
    system.bus.write128(0x2_0010, 0x2222);
    system.bus.write32(TO_SPR + MADR, 0x2_0000);
    system.bus.write32(TO_SPR + QWC, 2);
    system.bus.write32(TO_SPR + SADR, 0x100);
    start(&mut system, TO_SPR, 0);
    assert_eq!((spr(&system, 0x100), spr(&system, 0x110)), (0x1111, 0x2222));

    system.bus.write32(FROM_SPR + MADR, 0x3_0000);
    system.bus.write32(FROM_SPR + QWC, 2);
    system.bus.write32(FROM_SPR + SADR, 0x100);
    start(&mut system, FROM_SPR, 0);
    assert_eq!(system.bus.read128(0x3_0010), 0x2222);
}

#[test]
fn to_spr_source_chain_transfers_tags_with_tte() {
    let mut system = system();
    // CNT (1 qword inline), then END (1 qword inline).
    let chain = [tag(1, 1, 0), 0xaaaa, tag(1, 7, 0), 0xbbbb];
    for (n, &q) in chain.iter().enumerate() {
        system.bus.write128(0x2_0000 + 16 * n as u32, q);
    }
    system.bus.write32(TO_SPR + TADR, 0x2_0000);
    system.bus.write32(TO_SPR + SADR, 0);
    start(&mut system, TO_SPR, CHAIN | TTE);
    let copied: Vec<u128> = (0..4).map(|n| spr(&system, 16 * n)).collect();
    assert_eq!(copied, chain);
}

#[test]
fn from_spr_destination_chain_scatters_by_tag_address() {
    let mut system = system();
    set_spr(&mut system, 0x00, tag(1, 1, 0x4_0000)); // CNT → 0x40000
    set_spr(&mut system, 0x10, 0xcccc);
    set_spr(&mut system, 0x20, tag(1, 7, 0x5_0000)); // END → 0x50000
    set_spr(&mut system, 0x30, 0xdddd);
    system.bus.write32(FROM_SPR + SADR, 0);
    start(&mut system, FROM_SPR, CHAIN);
    assert_eq!(system.bus.read128(0x4_0000), 0xcccc);
    assert_eq!(system.bus.read128(0x5_0000), 0xdddd);
}

#[test]
fn interleave_skips_memory_between_blocks() {
    let mut system = system();
    for (n, value) in [1u128, 2, 3, 4].into_iter().enumerate() {
        system.bus.write128(0x2_0000 + 16 * n as u32, value);
    }
    system.bus.write32(D_SQWC, 1 | (1 << 16)); // skip 1, transfer 1
    system.bus.write32(TO_SPR + MADR, 0x2_0000);
    system.bus.write32(TO_SPR + QWC, 2);
    system.bus.write32(TO_SPR + SADR, 0);
    start(&mut system, TO_SPR, INTERLEAVE);
    assert_eq!((spr(&system, 0), spr(&system, 16)), (1, 3));
}

#[test]
fn from_spr_wraps_inside_the_mfifo_ring() {
    let mut system = system();
    system.bus.write32(0x1000_e050, 0x10_0000); // D_RBOR
    system.bus.write32(0x1000_e040, 0x0ff0); // D_RBSR: 4 KiB ring
    system.bus.write32(D_CTRL, 1 | (2 << 2)); // MFD = VIF1
    set_spr(&mut system, 0, 0x1111);
    set_spr(&mut system, 0x10, 0x2222);
    system.bus.write32(FROM_SPR + MADR, 0x10_0ff0);
    system.bus.write32(FROM_SPR + QWC, 2);
    system.bus.write32(FROM_SPR + SADR, 0);
    start(&mut system, FROM_SPR, 0);
    assert_eq!(system.bus.read128(0x10_0ff0), 0x1111);
    assert_eq!(system.bus.read128(0x10_0000), 0x2222, "wrapped to the ring base");
    assert_eq!(system.bus.read32(FROM_SPR + MADR), 0x10_0010);
}
