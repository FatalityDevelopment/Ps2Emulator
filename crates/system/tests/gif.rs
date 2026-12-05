//! End-to-end PATH3: GIF packets from EE memory to pixels on the display.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const D_CTRL: u32 = 0x1000_e000;
const GIF_CHCR: u32 = 0x1000_a000;
const GIF_MADR: u32 = 0x1000_a010;
const GIF_QWC: u32 = 0x1000_a020;
const GIF_TADR: u32 = 0x1000_a030;
const GIF_FIFO: u32 = 0x1000_6000;
const CHCR_STR: u32 = 1 << 8;
const CHCR_CHAIN: u32 = 1 << 2;

// GS general registers and PACKED descriptors.
const FRAME_1: u64 = 0x4c;
const SCISSOR_1: u64 = 0x40;
const PRMODECONT: u64 = 0x1a;
const FINISH: u64 = 0x61;
const AD: u64 = 0xe;
const RGBAQ: u64 = 0x1;
const XYZ2: u64 = 0x5;
const SPRITE: u64 = 6;

fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let spin = [0x1000_ffffu32, 0];
    for (n, word) in spin.into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
    }
    system.ee.set_pc(0x8000_1000);
    // Display circuit 1 (opaque: MMOD, ALP 0xff): 640×448 CT32 framebuffer
    // at 0; GS interrupts unmasked.
    system.bus.write64(0x1200_0000, 0xff21);
    system.bus.write64(0x1200_0070, 10 << 9);
    system.bus.write64(0x1200_0080, (639u64 << 32) | (447u64 << 44));
    system.bus.write64(0x1200_1010, 0);
    system
}

fn giftag(loops: u64, eop: bool, prim: Option<u64>, regs: &[u64]) -> u128 {
    let mut low = loops | (u64::from(eop) << 15) | ((regs.len() as u64) << 60);
    if let Some(prim) = prim {
        low |= (1 << 46) | (prim << 47);
    }
    let high = regs.iter().enumerate().fold(0, |acc, (n, &r)| acc | (r << (4 * n)));
    u128::from(low) | (u128::from(high) << 64)
}

fn ad(register: u64, value: u64) -> u128 {
    u128::from(value) | (u128::from(register) << 64)
}

/// A packet that sets up context 1 and draws a 4×2 sprite at (8, 8).
fn sprite_packet(color: u128) -> Vec<u128> {
    let xyz = |x: u128, y: u128| (x * 16) | ((y * 16) << 32);
    vec![
        giftag(4, false, None, &[AD]),
        ad(FRAME_1, 10 << 16),
        ad(SCISSOR_1, (639 << 16) | (447 << 48)),
        ad(PRMODECONT, 1),
        ad(FINISH, 0),
        giftag(1, true, Some(SPRITE), &[RGBAQ, XYZ2, XYZ2]),
        color,
        xyz(8, 8),
        xyz(12, 10),
    ]
}

fn store(system: &mut System, addr: u32, qwords: &[u128]) {
    for (n, &qword) in qwords.iter().enumerate() {
        system.bus.write128(addr + 16 * n as u32, qword);
    }
}

fn pixel(system: &mut System, x: usize, y: usize) -> [u8; 4] {
    let frame = system.bus.gs().frame().expect("display enabled");
    frame.rgba[(y * frame.width as usize + x) * 4..][..4].try_into().unwrap()
}

const RED: u128 = 0xff;

#[test]
fn gif_dma_normal_mode_draws_and_raises_finish() {
    // With the GS inline and on its own thread (where FINISH is predicted
    // from IMR).
    for threaded in [false, true] {
        let mut system = system();
        system.bus.graphics.set_threaded(threaded);
        let packet = sprite_packet(RED);
        store(&mut system, 0x10000, &packet);
        system.bus.write32(D_CTRL, 1);
        system.bus.write32(GIF_MADR, 0x10000);
        system.bus.write32(GIF_QWC, packet.len() as u32);
        system.bus.write32(GIF_CHCR, CHCR_STR);
        system.run(10).unwrap();

        assert_eq!(pixel(&mut system, 8, 8), [0xff, 0, 0, 0xff]);
        assert_eq!(pixel(&mut system, 11, 9), [0xff, 0, 0, 0xff]);
        assert_eq!(pixel(&mut system, 12, 9), [0, 0, 0, 0xff]);
        assert_eq!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "channel finished");
        assert_ne!(system.bus.intc.stat() & (1 << Interrupt::Gs as u32), 0, "FINISH");
    }
}

#[test]
fn gif_dma_source_chain_follows_tags() {
    let mut system = system();
    let packet = sprite_packet(0xff << 64); // blue
    // CNT tag with the packet inline, then END.
    let cnt = u128::from((1u64 << 28) | packet.len() as u64);
    let end = u128::from(7u64 << 28);
    let mut chain = vec![cnt];
    chain.extend(&packet);
    chain.push(end);
    store(&mut system, 0x20000, &chain);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_TADR, 0x20000);
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_CHAIN);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0xff, 0xff]);
}

#[test]
fn a_chain_started_with_a_count_and_an_ending_tag_sends_only_that_block() {
    // SOCOM II's network setup utility: CHCR = chain mode with a zero tag
    // (REFE) and QWC already set. The block is all; TADR (here pointing at
    // a tag that would draw red over it) is not followed.
    let mut system = system();
    let packet = sprite_packet(0xff << 64); // blue
    store(&mut system, 0x10000, &packet);
    let mut red = vec![u128::from((1u64 << 28) | 9)];
    red.extend(sprite_packet(RED));
    red.push(u128::from(7u64 << 28));
    store(&mut system, 0x20000, &red);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_MADR, 0x10000);
    system.bus.write32(GIF_QWC, packet.len() as u32);
    system.bus.write32(GIF_TADR, 0x20000);
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_CHAIN);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0xff, 0xff], "only the block was sent");
    assert_eq!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "channel finished");

    // With a tag that continues the chain left in CHCR.TAG (CNT, the last
    // tag read before the chain paused), TADR is followed. CHCR.TAG is
    // read-only: the restart writes zeros there, as SOCOM II's VIF1
    // restarts do, and the tag stays.
    let mut system = system_with(&packet, &red);
    system.bus.dmac.channels[2].chcr = 1 << 28;
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_CHAIN);
    assert_eq!(system.bus.read32(GIF_CHCR) >> 16, 1 << 12, "the tag is kept");
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0xff, 0, 0, 0xff], "then the chain at TADR");
}

/// A system with `block` at 0x10000 (MADR/QWC) and `chain` at 0x20000 (TADR).
fn system_with(block: &[u128], chain: &[u128]) -> System {
    let mut system = system();
    store(&mut system, 0x10000, block);
    store(&mut system, 0x20000, chain);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_MADR, 0x10000);
    system.bus.write32(GIF_QWC, block.len() as u32);
    system.bus.write32(GIF_TADR, 0x20000);
    system
}

#[test]
fn quadword_stores_to_the_gif_fifo_draw_directly() {
    let mut system = system();
    for qword in sprite_packet(0xff << 32) {
        system.bus.write128(GIF_FIFO, qword); // green
    }
    assert_eq!(pixel(&mut system, 10, 9), [0, 0xff, 0, 0xff]);
}

const D_STAT: u32 = 0x1000_e010;
const D_RBSR: u32 = 0x1000_e040;
const D_RBOR: u32 = 0x1000_e050;
const D_STAT_MEIS: u32 = 1 << 14;
const SPR_FROM_CHCR: u32 = 0x1000_d000;
const SPR_FROM_MADR: u32 = 0x1000_d010;
const SPR_FROM_QWC: u32 = 0x1000_d020;
const SPR_FROM_SADR: u32 = 0x1000_d080;
const GIF_MODE: u32 = 0x1000_3010;
const GIF_STAT: u32 = 0x1000_3020;

/// Copies `qwords` to `SPR_FROM.MADR` (the MFIFO, if enabled) through the
/// scratchpad and `SPR_FROM`.
fn send_from_scratchpad(system: &mut System, qwords: &[u128]) {
    for (n, q) in qwords.iter().enumerate() {
        system.ee.scratchpad_mut()[16 * n..][..16].copy_from_slice(&q.to_le_bytes());
    }
    system.bus.write32(SPR_FROM_SADR, 0);
    system.bus.write32(SPR_FROM_QWC, qwords.len() as u32);
    system.bus.write32(SPR_FROM_CHCR, CHCR_STR);
    system.run(10).unwrap();
}

#[test]
fn gif_mfifo_drains_the_ring_as_spr_fills_it() {
    let mut system = system();
    let start = 0x10_0fd0; // three quadwords before the end of a 4 KiB ring
    system.bus.write32(D_RBOR, 0x10_0000);
    system.bus.write32(D_RBSR, 0x0ff0);
    system.bus.write32(D_CTRL, 1 | (3 << 2)); // DMAE, MFD = GIF
    system.bus.write32(SPR_FROM_MADR, start);
    system.bus.write32(GIF_TADR, start);
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_CHAIN);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "waiting for a tag");
    assert_ne!(system.bus.read32(D_STAT) & D_STAT_MEIS, 0, "MFIFO empty");

    // An END tag carrying the packet, written in two parts across the end.
    let packet = sprite_packet(0xff << 64); // blue
    let mut chain = vec![u128::from((7u64 << 28) | packet.len() as u64)];
    chain.extend(&packet);
    let (first, rest) = chain.split_at(5);
    send_from_scratchpad(&mut system, first);
    assert_ne!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "waiting for data");
    send_from_scratchpad(&mut system, rest);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0xff, 0xff]);
    assert_eq!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "channel finished");
    assert_eq!(system.bus.read32(GIF_TADR), system.bus.read32(SPR_FROM_MADR), "ring drained");
}

#[test]
fn gif_mode_m3r_holds_path3_and_shows_in_stat() {
    let mut system = system();
    let packet = sprite_packet(RED);
    store(&mut system, 0x10000, &packet);
    system.bus.write32(D_CTRL, 1);
    system.bus.write32(GIF_MODE, 1); // M3R
    system.bus.write32(GIF_MADR, 0x10000);
    system.bus.write32(GIF_QWC, packet.len() as u32);
    system.bus.write32(GIF_CHCR, CHCR_STR);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "held by M3R");
    assert_eq!(system.bus.read32(GIF_STAT) & 0x41, 0x41, "M3R and P3Q");

    system.bus.write32(GIF_MODE, 0);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0xff, 0, 0, 0xff]);
    assert_eq!(system.bus.read32(GIF_STAT), 0);
}

#[test]
fn stall_control_holds_a_refs_tag_until_spr_from_passes_it() {
    let mut system = system();
    const STADR: u32 = 0x1000_e060;
    const D_STAT_SIS: u32 = 1 << 13;
    let packet = sprite_packet(0xff << 32); // green
    let data = 0x3_0000;
    // REFS → the packet at `data`, then END.
    let refs = u128::from((4u64 << 28) | packet.len() as u64) | (u128::from(data) << 32);
    store(&mut system, 0x2_0000, &[refs, u128::from(7u64 << 28)]);
    system.bus.write32(D_CTRL, 1 | (2 << 4) | (2 << 6)); // STS = SPR_FROM, STD = GIF
    system.bus.write32(GIF_TADR, 0x2_0000);
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_CHAIN);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "stalled");
    assert_ne!(system.bus.read32(D_STAT) & D_STAT_SIS, 0);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0, 0xff]);

    // SPR_FROM writes the packet; STADR moves past it and the GIF resumes.
    system.bus.write32(SPR_FROM_MADR, data);
    send_from_scratchpad(&mut system, &packet);
    assert_eq!(system.bus.read32(STADR), data + 16 * packet.len() as u32);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0xff, 0, 0xff]);
    assert_eq!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "channel finished");
}
