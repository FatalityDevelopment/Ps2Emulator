//! End-to-end SIF DMA between the EE and the IOP.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System, iop_bus::IopBus, iop_intc::IopInterrupt};

const D_CTRL: u32 = 0x1000_e000;
const D_STAT: u32 = 0x1000_e010;
const EE_SIF0: u32 = 0x1000_c000;
const EE_SIF1: u32 = 0x1000_c400;
const CHCR_STR: u32 = 1 << 8;
const CHCR_CHAIN: u32 = 1 << 2;

const IOP_DPCR2: u32 = 0x1f80_1570;
const IOP_SIF0: u32 = 0x1f80_1520;
const IOP_SIF1: u32 = 0x1f80_1530;
const IOP_START: u32 = 1 << 24;
const IOP_TAG_END: u32 = 1 << 31;

/// A system whose CPUs spin, so only DMA touches memory.
fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let spin = [0x1000_ffffu32, 0]; // beq zero, zero, -1 ; nop
    for (n, word) in spin.into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
        system.bus.iop_ram.write(0x100 + 4 * n as u32, word.to_le_bytes());
    }
    system.ee.set_pc(0x8000_1000);
    system.iop.set_pc(0x8000_0100);
    system
}

fn iop_write(system: &mut System, addr: u32, value: u32) {
    ps2_iop::Bus::write32(&mut IopBus { bus: &mut system.bus, now: 0 }, addr, value);
}

fn iop_read(system: &mut System, addr: u32) -> u32 {
    ps2_iop::Bus::read32(&mut IopBus { bus: &mut system.bus, now: 0 }, addr)
}

fn ee_tag(qwc: u32, id: u32, addr: u32) -> [u32; 2] {
    [(id << 28) | qwc, addr]
}

/// Writes a SIF1 packet at `addr`: the IOP tag quadword (destination,
/// end flag, word count, two junk words) followed by `data`.
fn sif1_packet(system: &mut System, addr: u32, dest: u32, data: &[u32]) {
    let header = [dest | IOP_TAG_END, data.len() as u32, 0, 0];
    for (k, &word) in header.iter().chain(data).enumerate() {
        system.bus.write32(addr + 4 * k as u32, word);
    }
}

#[test]
fn sif1_moves_ee_chain_into_iop_ram() {
    let mut system = system();
    // EE tag at 0x10000: REFE, 3 qwords at 0x20000 = IOP tag + 8 words.
    let [lo, hi] = ee_tag(3, 0, 0x20000);
    system.bus.write32(0x10000, lo);
    system.bus.write32(0x10004, hi);
    sif1_packet(&mut system, 0x20000, 0x4000, &(0x100..0x108).collect::<Vec<_>>());

    system.bus.write32(D_CTRL, 1);
    system.bus.write32(EE_SIF1 + 0x30, 0x10000); // TADR
    system.bus.write32(EE_SIF1, CHCR_STR | CHCR_CHAIN);
    iop_write(&mut system, IOP_DPCR2, 1 << ((10 - 7) * 4 + 3));
    iop_write(&mut system, IOP_SIF1 + 0x8, IOP_START);

    system.run(1_000).unwrap();

    let received: Vec<u32> =
        (0..8).map(|k| u32::from_le_bytes(system.bus.iop_ram.read(0x4000 + 4 * k))).collect();
    assert_eq!(received, (0x100..0x108).collect::<Vec<_>>());
    assert_eq!(system.bus.read32(EE_SIF1) & CHCR_STR, 0, "EE channel finished");
    assert_ne!(system.bus.read32(D_STAT) & (1 << 6), 0, "EE CIS6");
    assert_eq!(iop_read(&mut system, IOP_SIF1 + 0x8) & IOP_START, 0, "IOP channel finished");
    assert_ne!(system.bus.iop_intc.stat() & (1 << IopInterrupt::Dma as u32), 0);
}

#[test]
fn sif0_moves_iop_chain_into_ee_ram_with_padding() {
    let mut system = system();
    // IOP tag at 0x1000: 3 words from 0x2000, end; then the EE tag
    // (END, 1 qword to 0x30000) and two junk words.
    let [lo, hi] = ee_tag(1, 7, 0x30000);
    for (k, word) in [0x2000 | IOP_TAG_END, 3, lo, hi, 0, 0].into_iter().enumerate() {
        system.bus.iop_ram.write(0x1000 + 4 * k as u32, word.to_le_bytes());
    }
    for k in 0..3u32 {
        system.bus.iop_ram.write(0x2000 + 4 * k, (0xa0 + k).to_le_bytes());
    }
    system.bus.write32(0x30000 + 12, 0xdead_beef);

    iop_write(&mut system, IOP_DPCR2, 1 << ((9 - 7) * 4 + 3));
    iop_write(&mut system, IOP_SIF0 + 0xc, 0x1000); // TADR
    iop_write(&mut system, IOP_SIF0 + 0x8, IOP_START);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(EE_SIF0, CHCR_STR | CHCR_CHAIN);

    system.run(1_000).unwrap();

    let received: Vec<u32> = (0..4).map(|k| system.bus.read32(0x30000 + 4 * k)).collect();
    assert_eq!(received, [0xa0, 0xa1, 0xa2, 0], "3 words padded to a quadword");
    assert_eq!(system.bus.read32(EE_SIF0) & CHCR_STR, 0);
    assert_ne!(system.bus.read32(D_STAT) & (1 << 5), 0, "EE CIS5");
    assert_eq!(iop_read(&mut system, IOP_SIF0 + 0x8) & IOP_START, 0);
}

#[test]
fn nothing_moves_while_ee_dma_is_disabled() {
    let mut system = system();
    let [lo, hi] = ee_tag(2, 0, 0x20000);
    system.bus.write32(0x10000, lo);
    system.bus.write32(0x10004, hi);
    sif1_packet(&mut system, 0x20000, 0x4000, &[0x55, 0, 0, 0]);
    system.bus.write32(EE_SIF1 + 0x30, 0x10000);
    system.bus.write32(EE_SIF1, CHCR_STR | CHCR_CHAIN);
    iop_write(&mut system, IOP_DPCR2, 1 << ((10 - 7) * 4 + 3));
    iop_write(&mut system, IOP_SIF1 + 0x8, IOP_START);

    system.run(1_000).unwrap();
    assert_ne!(system.bus.read32(EE_SIF1) & CHCR_STR, 0, "D_CTRL.DMAE clear");
    system.bus.write32(D_CTRL, 1);
    system.run(1_000).unwrap();
    assert_eq!(u32::from_le_bytes(system.bus.iop_ram.read(0x4000)), 0x55);
}

#[test]
fn restarted_iop_channel_begins_a_fresh_transfer() {
    let mut system = system();
    iop_write(&mut system, IOP_DPCR2, 1 << ((10 - 7) * 4 + 3));
    // Start IOP SIF1 with nothing to receive, then stop it from software.
    iop_write(&mut system, IOP_SIF1 + 0x8, IOP_START);
    system.run(300).unwrap();
    iop_write(&mut system, IOP_SIF1 + 0x8, 0);
    system.run(300).unwrap();

    // A new transfer after the restart must parse a fresh IOP tag.
    let [lo, hi] = ee_tag(2, 0, 0x20000);
    system.bus.write32(0x10000, lo);
    system.bus.write32(0x10004, hi);
    sif1_packet(&mut system, 0x20000, 0x4000, &[7, 8, 9, 10]);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(EE_SIF1 + 0x30, 0x10000);
    system.bus.write32(EE_SIF1, CHCR_STR | CHCR_CHAIN);
    iop_write(&mut system, IOP_SIF1 + 0x8, IOP_START);
    system.run(1_000).unwrap();
    assert_eq!(u32::from_le_bytes(system.bus.iop_ram.read(0x4000)), 7);
    assert_eq!(iop_read(&mut system, IOP_SIF1 + 0x8) & IOP_START, 0);
}

#[test]
fn sio2_dma_polls_the_pad_through_iop_ram() {
    const SIO2: u32 = 0x1f80_8200;
    const DMA11: u32 = 0x1f80_1540;
    const DMA12: u32 = 0x1f80_1550;
    let mut system = system();
    system.bus.sio2.pad_mut(0).unwrap().input.set(ps2_sio2::Button::Start, true);

    // One 5-byte poll in an 8-byte (2-word) block at IOP RAM 0x3000.
    let command = [0x01, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    for (k, &byte) in command.iter().enumerate() {
        system.bus.iop_ram.write(0x3000 + k as u32, [byte]);
    }
    iop_write(&mut system, SIO2, 5 << 8); // SEND3[0]: port 0, 5 bytes
    // Enable channels 11 and 12 in DPCR2 (slots 4 and 5).
    iop_write(&mut system, IOP_DPCR2, (1 << (4 * 4 + 3)) | (1 << (5 * 4 + 3)));
    for (base, madr, chcr) in [(DMA12, 0x3100, 0x4100_0200), (DMA11, 0x3000, 0x0100_0201)] {
        iop_write(&mut system, base, madr);
        iop_write(&mut system, base + 4, (1 << 16) | 2); // 1 block of 2 words
        iop_write(&mut system, base + 8, chcr);
    }
    system.run(1_000).unwrap();

    let reply: Vec<u8> = (0..8).map(|k| system.bus.iop_ram.read::<1>(0x3100 + k)[0]).collect();
    assert_eq!(reply[..5], [0xff, 0x41, 0x5a, !(1 << 3), 0xff], "Start pressed (active low)");
    assert_eq!(iop_read(&mut system, DMA11 + 8) & IOP_START, 0);
    assert_eq!(iop_read(&mut system, DMA12 + 8) & IOP_START, 0);
}

#[test]
fn cdvd_read_lands_in_iop_ram_through_dma() {
    use ps2_cdvd::{Disc, MemoryImage, SECTOR_SIZE};
    const CDVD: u32 = 0x1f40_2000;
    const DMA3: u32 = 0x1f80_10b0;
    const DPCR: u32 = 0x1f80_10f0;

    let mut system = system();
    // A tiny non-PlayStation "disc": sector n is filled with n.
    let image: Vec<u8> = (0..32u8).flat_map(|n| [n; SECTOR_SIZE]).collect();
    system.bus.cdvd.insert_disc(Disc::new(Box::new(MemoryImage(image))));

    // DMA3: 2 sectors into IOP RAM 0x8000, in 512-byte (128-word) blocks.
    iop_write(&mut system, DPCR, 1 << (3 * 4 + 3));
    iop_write(&mut system, DMA3, 0x8000);
    iop_write(&mut system, DMA3 + 4, (8 << 16) | 128);
    iop_write(&mut system, DMA3 + 8, 0x0100_0000);

    // CdRead: LSN 5, 2 sectors, mode 0 (2048-byte blocks).
    let mut iop = IopBus { bus: &mut system.bus, now: 0 };
    let params = [5u32.to_le_bytes(), 2u32.to_le_bytes()].concat();
    for byte in params.into_iter().chain([0, 0, 0]) {
        ps2_iop::Bus::write8(&mut iop, CDVD + 0x05, byte);
    }
    ps2_iop::Bus::write8(&mut iop, CDVD + 0x04, 0x06);
    system.run(1_000).unwrap();

    let sector = |system: &System, n: u32| system.bus.iop_ram.read::<4>(0x8000 + n * 2048);
    assert_eq!(sector(&system, 0), [5; 4]);
    assert_eq!(sector(&system, 1), [6; 4]);
    let cdvd_bit = 1 << IopInterrupt::Cdvd as u32;
    assert_eq!(system.bus.iop_intc.stat() & cdvd_bit, cdvd_bit);
    assert_eq!(iop_read(&mut system, DMA3 + 8) & IOP_START, 0, "DMA released");
}
