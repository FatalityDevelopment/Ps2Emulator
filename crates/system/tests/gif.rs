//! End-to-end PATH3: GIF packets reaching the GS through EE DMA channel 2
//! and the GIF FIFO.

use ps2_ee::Bus;
use ps2_gs::{Psm, gp};
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const D_CTRL: u32 = 0x1000_e000;
const D_STAT: u32 = 0x1000_e010;
const GIF_CHCR: u32 = 0x1000_a000;
const GIF_MADR: u32 = 0x1000_a010;
const GIF_QWC: u32 = 0x1000_a020;
const GIF_TADR: u32 = 0x1000_a030;
const GIF_MODE: u32 = 0x1000_3010;
const GIF_FIFO: u32 = 0x1000_6000;
const GS_IMR: u32 = 0x1200_1010;
const STR: u32 = 1 << 8;
const CHAIN: u32 = 1 << 2;

/// A system whose EE spins at 0x1000.
fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    system.bus.write32(0x1000, 0x1000_ffff); // beq zero, zero, -1
    system.bus.write32(0x1004, 0);
    system.ee.set_pc(0x8000_1000);
    system
}

fn write_qwords(system: &mut System, addr: u32, qwords: &[u128]) {
    for (k, &qword) in qwords.iter().enumerate() {
        system.bus.write128(addr + 16 * k as u32, qword);
    }
}

/// GIFtag: `nloop` loops, end of packet, `format`, one descriptor `reg`.
fn gif_tag(nloop: u32, format: u64, reg: u64) -> u128 {
    let low = u64::from(nloop) | 1 << 15 | format << 58 | 1 << 60;
    u128::from(low) | u128::from(reg) << 64
}

/// A+D quadword writing `value` to GS register `addr`.
fn a_d(addr: u8, value: u64) -> u128 {
    u128::from(addr) << 64 | u128::from(value)
}

/// A packet uploading a 4×1 PSMCT32 image of `pixels` to block 0, then
/// `extra` A+D writes.
fn upload_packet(pixels: [u32; 4], extra: &[(u8, u64)]) -> Vec<u128> {
    let mut packet = vec![gif_tag(4 + extra.len() as u32, 0, 0xe)];
    packet.extend([
        a_d(gp::BITBLTBUF, 1 << 48),
        a_d(gp::TRXPOS, 0),
        a_d(gp::TRXREG, 1 << 32 | 4),
        a_d(gp::TRXDIR, 0),
    ]);
    packet.extend(extra.iter().map(|&(addr, value)| a_d(addr, value)));
    let data =
        pixels.iter().enumerate().fold(0u128, |acc, (k, &p)| acc | u128::from(p) << (32 * k));
    packet.extend([gif_tag(1, 2, 0), data]);
    packet
}

fn pixel(system: &System, x: u32) -> u32 {
    system.bus.gs.vram().read_pixel(Psm::Ct32, 0, 1, x, 0)
}

#[test]
fn normal_mode_dma_uploads_an_image() {
    let mut system = system();
    let packet = upload_packet([1, 2, 3, 4], &[]);
    write_qwords(&mut system, 0x2_0000, &packet);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_MADR, 0x2_0000);
    system.bus.write32(GIF_QWC, packet.len() as u32);
    system.bus.write32(GIF_CHCR, STR);
    system.run(10).unwrap();

    assert_eq!([pixel(&system, 0), pixel(&system, 3)], [1, 4]);
    assert_eq!(system.bus.read32(GIF_CHCR) & STR, 0);
    assert_eq!(system.bus.read32(D_STAT) & (1 << 2), 1 << 2, "channel 2 interrupt status");
    assert_eq!(system.bus.read32(GIF_QWC), 0);
}

#[test]
fn chain_mode_follows_tags_and_finish_raises_the_gs_interrupt() {
    let mut system = system();
    let packet = upload_packet([5, 6, 7, 8], &[(gp::FINISH, 0)]);
    // CNT tag carrying the packet, then an END tag with no data.
    let cnt = u128::from((1u32 << 28) | packet.len() as u32);
    write_qwords(&mut system, 0x3_0000, &[cnt]);
    write_qwords(&mut system, 0x3_0010, &packet);
    let end_at = 0x3_0010 + 16 * packet.len() as u32;
    write_qwords(&mut system, end_at, &[u128::from(7u32 << 28)]);

    system.bus.write64(GS_IMR, 0);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_TADR, 0x3_0000);
    system.bus.write32(GIF_QWC, 0);
    system.bus.write32(GIF_CHCR, STR | CHAIN);
    system.run(10).unwrap();

    assert_eq!(pixel(&system, 2), 7);
    assert_eq!(system.bus.read32(GIF_CHCR) & STR, 0);
    assert_eq!(system.bus.read32(GIF_TADR), end_at, "END leaves TADR on the tag");
    assert_ne!(system.bus.intc.stat() & (1 << Interrupt::Gs as u32), 0);
}

#[test]
fn masked_path3_waits_until_unmasked() {
    let mut system = system();
    let packet = upload_packet([9, 9, 9, 9], &[]);
    write_qwords(&mut system, 0x2_0000, &packet);
    system.bus.write32(GIF_MODE, 1); // M3R
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_MADR, 0x2_0000);
    system.bus.write32(GIF_QWC, packet.len() as u32);
    system.bus.write32(GIF_CHCR, STR);
    system.run(10).unwrap();
    assert_eq!(pixel(&system, 0), 0, "PATH3 masked");
    assert_eq!(system.bus.read32(GIF_CHCR) & STR, STR);

    system.bus.write32(GIF_MODE, 0);
    system.run(10).unwrap();
    assert_eq!(pixel(&system, 0), 9);
    assert_eq!(system.bus.read32(GIF_CHCR) & STR, 0);
}

#[test]
fn fifo_writes_feed_the_gif_directly() {
    let mut system = system();
    for qword in upload_packet([0xa, 0xb, 0xc, 0xd], &[]) {
        system.bus.write128(GIF_FIFO, qword);
    }
    assert_eq!(pixel(&system, 3), 0xd);
    assert!(system.bus.gif.idle());
}
