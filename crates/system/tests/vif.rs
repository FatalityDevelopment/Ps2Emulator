//! VIF0/VIF1 end to end: VU memory, FIFO stores, DMA (with tag transfer
//! and stalls), the VIF1 MFIFO, PATH2 drawing and PATH3 masking.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const D_CTRL: u32 = 0x1000_e000;
const D_STAT: u32 = 0x1000_e010;
const D_RBSR: u32 = 0x1000_e040;
const D_RBOR: u32 = 0x1000_e050;
const D_STAT_MEIS: u32 = 1 << 14;
const SPR_FROM_CHCR: u32 = 0x1000_d000;
const SPR_FROM_MADR: u32 = 0x1000_d010;
const SPR_FROM_QWC: u32 = 0x1000_d020;
const SPR_FROM_SADR: u32 = 0x1000_d080;
const VIF0_CHCR: u32 = 0x1000_8000;
const VIF0_MADR: u32 = 0x1000_8010;
const VIF0_QWC: u32 = 0x1000_8020;
const VIF1_CHCR: u32 = 0x1000_9000;
const VIF1_MADR: u32 = 0x1000_9010;
const VIF1_QWC: u32 = 0x1000_9020;
const VIF1_TADR: u32 = 0x1000_9030;
const GIF_CHCR: u32 = 0x1000_a000;
const GIF_MADR: u32 = 0x1000_a010;
const GIF_QWC: u32 = 0x1000_a020;
const VIF1_STAT: u32 = 0x1000_3c00;
const VIF1_FBRST: u32 = 0x1000_3c10;
const VIF1_FIFO: u32 = 0x1000_5000;
const VU0_DATA: u32 = 0x1100_4000;
const VU1_DATA: u32 = 0x1100_c000;
const CHCR_DIR: u32 = 1;
const CHCR_CHAIN: u32 = 1 << 2;
const CHCR_TTE: u32 = 1 << 6;
const CHCR_STR: u32 = 1 << 8;

const NOP: u32 = 0;
const fn direct(qwords: u32) -> u32 {
    (0x50 << 24) | qwords
}
const fn unpack_v4_32(num: u32, addr: u32) -> u32 {
    (0x6c << 24) | (num << 16) | addr
}
const STCYCL_1_1: u32 = (0x01 << 24) | 0x0101;
const fn mskpath3(masked: bool) -> u32 {
    (0x06 << 24) | ((masked as u32) << 15)
}

fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let spin = [0x1000_ffffu32, 0];
    for (n, word) in spin.into_iter().enumerate() {
        system.bus.write32(0x1000 + 4 * n as u32, word);
    }
    system.ee.set_pc(0x8000_1000);
    // Display circuit 1 (opaque: MMOD, ALP 0xff): 640×448 CT32 framebuffer
    // at 0.
    system.bus.write64(0x1200_0000, 0xff21);
    system.bus.write64(0x1200_0070, 10 << 9);
    system.bus.write64(0x1200_0080, (639u64 << 32) | (447u64 << 44));
    system.bus.write32(D_CTRL, 1);
    system
}

fn qword(words: [u32; 4]) -> u128 {
    words.iter().rev().fold(0, |q, &w| (q << 32) | u128::from(w))
}

/// A GIF packet drawing a 4×2 sprite of `color` at (8, 8).
fn sprite_packet(color: u128) -> Vec<u128> {
    let ad = |register: u64, value: u64| u128::from(value) | (u128::from(register) << 64);
    let tag = |loops: u64, eop: bool, prim: Option<u64>, regs: &[u64]| {
        let mut low = loops | (u64::from(eop) << 15) | ((regs.len() as u64) << 60);
        if let Some(prim) = prim {
            low |= (1 << 46) | (prim << 47);
        }
        let high = regs.iter().enumerate().fold(0, |acc, (n, &r)| acc | (r << (4 * n)));
        u128::from(low) | (u128::from(high) << 64)
    };
    let xyz = |x: u128, y: u128| (x * 16) | ((y * 16) << 32);
    vec![
        tag(3, false, None, &[0xe]),
        ad(0x4c, 10 << 16),
        ad(0x40, (639 << 16) | (447 << 48)),
        ad(0x1a, 1),
        tag(1, true, Some(6), &[0x1, 0x5, 0x5]),
        color,
        xyz(8, 8),
        xyz(12, 10),
    ]
}

fn store(system: &mut System, addr: u32, qwords: &[u128]) {
    for (n, &q) in qwords.iter().enumerate() {
        system.bus.write128(addr + 16 * n as u32, q);
    }
}

fn pixel(system: &mut System, x: usize, y: usize) -> [u8; 4] {
    let frame = system.bus.gs().frame().expect("display enabled");
    frame.rgba[(y * frame.width as usize + x) * 4..][..4].try_into().unwrap()
}

#[test]
fn vu_memory_is_mapped_and_vu0_mirrors() {
    let mut system = system();
    system.bus.write32(VU1_DATA + 0x10, 0x1234_5678);
    assert_eq!(system.bus.vu_memory(1).read_qword(1)[0], 0x1234_5678);
    system.bus.write32(VU0_DATA, 0xabcd);
    assert_eq!(system.bus.read32(VU0_DATA + 0x1000), 0xabcd, "4 KiB mirror");
    system.bus.write64(0x1100_8000, 0x1111_2222_3333_4444);
    assert_eq!(system.bus.read64(0x1100_8000), 0x1111_2222_3333_4444, "VU1 micro");
}

#[test]
fn direct_through_the_vif1_fifo_draws_on_path2() {
    let mut system = system();
    let packet = sprite_packet(0xff);
    system.bus.write128(VIF1_FIFO, qword([NOP, NOP, NOP, direct(packet.len() as u32)]));
    for q in packet {
        system.bus.write128(VIF1_FIFO, q);
    }
    assert_eq!(pixel(&mut system, 9, 9), [0xff, 0, 0, 0xff]);
}

#[test]
fn vif1_chain_dma_transfers_tag_vifcodes() {
    let mut system = system();
    let packet = sprite_packet(0xff << 64); // blue
    // CNT tag whose upper half carries NOP + DIRECT, then END.
    let cnt = qword([(1 << 28) | packet.len() as u32, 0, NOP, direct(packet.len() as u32)]);
    let mut chain = vec![cnt];
    chain.extend(&packet);
    chain.push(qword([7 << 28, 0, NOP, NOP]));
    store(&mut system, 0x20000, &chain);
    system.bus.write32(VIF1_TADR, 0x20000);
    system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_CHAIN | CHCR_TTE | CHCR_DIR);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0xff, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
}

/// Sets up a 4 KiB MFIFO at 0x100000 drained by VIF1, with the drain and
/// `SPR_FROM` both at `start`, and starts the VIF1 chain.
fn start_vif1_mfifo(system: &mut System, start: u32) {
    system.bus.write32(D_RBOR, 0x10_0000);
    system.bus.write32(D_RBSR, 0x0ff0);
    system.bus.write32(D_CTRL, 1 | (2 << 2)); // DMAE, MFD = VIF1
    system.bus.write32(SPR_FROM_MADR, start);
    system.bus.write32(VIF1_TADR, start);
    system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_CHAIN | CHCR_TTE | CHCR_DIR);
}

/// Copies `qwords` into the ring through the scratchpad and `SPR_FROM`.
fn fill_mfifo(system: &mut System, qwords: &[u128]) {
    for (n, q) in qwords.iter().enumerate() {
        system.ee.scratchpad_mut()[16 * n..][..16].copy_from_slice(&q.to_le_bytes());
    }
    system.bus.write32(SPR_FROM_SADR, 0);
    system.bus.write32(SPR_FROM_QWC, qwords.len() as u32);
    system.bus.write32(SPR_FROM_CHCR, CHCR_STR);
    system.run(10).unwrap();
}

/// An END tag whose `DIRECT` (sent with `TTE`) covers `packet`, then the
/// packet. In the MFIFO, `TADR` follows END-tag data.
fn direct_chain(packet: &[u128]) -> Vec<u128> {
    let end = qword([(7 << 28) | packet.len() as u32, 0, NOP, direct(packet.len() as u32)]);
    let mut chain = vec![end];
    chain.extend(packet);
    chain
}

#[test]
fn vif1_mfifo_waits_for_spr_data_and_reports_empty() {
    let mut system = system();
    start_vif1_mfifo(&mut system, 0x10_0000);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "waiting for a tag");
    assert_ne!(system.bus.read32(D_STAT) & D_STAT_MEIS, 0, "MFIFO empty");
    system.bus.write32(D_STAT, D_STAT_MEIS);

    // Half the block arrives: the drain stops inside it.
    let chain = direct_chain(&sprite_packet(0xff << 64)); // blue
    let (first, rest) = chain.split_at(4);
    fill_mfifo(&mut system, first);
    assert_ne!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "waiting for data");
    assert_ne!(system.bus.read32(D_STAT) & D_STAT_MEIS, 0);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0, 0xff], "not drawn yet");

    fill_mfifo(&mut system, rest);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0xff, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
    assert_eq!(system.bus.read32(VIF1_TADR), system.bus.read32(SPR_FROM_MADR), "ring drained");
}

#[test]
fn vif1_mfifo_reads_tags_and_data_across_the_ring_end() {
    let mut system = system();
    start_vif1_mfifo(&mut system, 0x10_0fe0); // two quadwords before the end
    let chain =
        [&[qword([1 << 28, 0, NOP, NOP])][..], &direct_chain(&sprite_packet(0xff << 32))].concat(); // an empty CNT, then the green sprite
    fill_mfifo(&mut system, &chain);
    let filled = 0x10_0000 + 16 * (chain.len() as u32 - 2);
    assert_eq!(system.bus.read32(SPR_FROM_MADR), filled);
    assert_eq!(pixel(&mut system, 9, 9), [0, 0xff, 0, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
    assert_eq!(system.bus.read32(VIF1_TADR), filled);
}

#[test]
fn vif1_normal_dma_is_one_block_while_the_mfifo_is_enabled() {
    let mut system = system();
    system.bus.write32(D_RBOR, 0x10_0000);
    system.bus.write32(D_RBSR, 0x0ff0);
    system.bus.write32(D_CTRL, 1 | (2 << 2)); // DMAE, MFD = VIF1
    // The ring holds what looks like queued tags; a normal transfer with
    // a count must not go on to read them.
    store(&mut system, 0x10_0000, &[qword([(1 << 28) | 0xffff, 0, NOP, NOP]); 4]);
    system.bus.write32(SPR_FROM_MADR, 0x10_0040);
    system.bus.write32(VIF1_TADR, 0x10_0000);

    let packet = sprite_packet(0xff); // red
    let mut data = vec![qword([NOP, NOP, NOP, direct(packet.len() as u32)])];
    data.extend(&packet);
    store(&mut system, 0x30000, &data);
    system.bus.write32(VIF1_MADR, 0x30000);
    system.bus.write32(VIF1_QWC, data.len() as u32);
    system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_DIR);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0xff, 0, 0, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
    assert_eq!(system.bus.read32(VIF1_TADR), 0x10_0000, "ring untouched");
    assert_eq!(system.bus.read32(D_STAT) & D_STAT_MEIS, 0);
}

#[test]
fn a_new_transfer_does_not_inherit_an_aborted_mfifo_drain() {
    let mut system = system();
    // The drain finds the ring empty and waits.
    start_vif1_mfifo(&mut system, 0x10_0000);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "waiting for a tag");
    // Stale quadwords past the fill pointer look like endless CNT tags.
    store(&mut system, 0x10_0000, &[qword([(1 << 28) | 0xffff, 0, NOP, NOP]); 4]);

    // Software gives up on the drain, turns the MFIFO off and sends a
    // normal packet (SOCOM II does this when a mission starts).
    system.bus.write32(VIF1_CHCR, 0);
    system.bus.write32(D_CTRL, 1);
    let packet = sprite_packet(0xff << 32); // green
    let mut data = vec![qword([NOP, NOP, NOP, direct(packet.len() as u32)])];
    data.extend(&packet);
    store(&mut system, 0x30000, &data);
    system.bus.write32(VIF1_MADR, 0x30000);
    system.bus.write32(VIF1_QWC, data.len() as u32);
    system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_DIR);
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0, 0xff, 0, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "one block, then done");
    assert_eq!(system.bus.read32(VIF1_TADR), 0x10_0000, "no tag was read");
}

#[test]
fn vif0_normal_dma_unpacks_into_vu0() {
    let mut system = system();
    let data = [qword([NOP, NOP, STCYCL_1_1, unpack_v4_32(1, 3)]), qword([1, 2, 3, 4])];
    store(&mut system, 0x30000, &data);
    system.bus.write32(VIF0_MADR, 0x30000);
    system.bus.write32(VIF0_QWC, 2);
    system.bus.write32(VIF0_CHCR, CHCR_STR | CHCR_DIR);
    system.run(10).unwrap();
    assert_eq!(system.bus.vu_memory(0).read_qword(3), [1, 2, 3, 4]);
}

#[test]
fn interrupt_bit_pauses_dma_until_fbrst_stc() {
    let mut system = system();
    let mark = (0x07 << 24) | (1 << 31);
    let data =
        [qword([mark, NOP, STCYCL_1_1, unpack_v4_32(1, 0)]), qword([5, 6, 7, 8]), qword([NOP; 4])];
    store(&mut system, 0x40000, &data);
    system.bus.write32(VIF1_MADR, 0x40000);
    system.bus.write32(VIF1_QWC, 3);
    system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_DIR);
    system.run(10).unwrap();
    assert_ne!(system.bus.intc.stat() & (1 << Interrupt::Vif1 as u32), 0);
    assert_ne!(system.bus.read32(VIF1_STAT) & (1 << 11), 0, "STAT.INT");
    assert_ne!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "paused, not finished");
    assert_eq!(system.bus.vu_memory(1).read_qword(0), [0; 4]);

    system.bus.write32(VIF1_FBRST, 8); // STC
    system.run(10).unwrap();
    assert_eq!(system.bus.vu_memory(1).read_qword(0), [5, 6, 7, 8]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0);
}

#[test]
fn mskpath3_holds_gif_dma_back() {
    let mut system = system();
    system.bus.write128(VIF1_FIFO, qword([mskpath3(true), NOP, NOP, NOP]));
    let packet = sprite_packet(0xff << 32); // green
    store(&mut system, 0x50000, &packet);
    system.bus.write32(GIF_MADR, 0x50000);
    system.bus.write32(GIF_QWC, packet.len() as u32);
    system.bus.write32(GIF_CHCR, CHCR_STR | CHCR_DIR);
    system.run(10).unwrap();
    assert_ne!(system.bus.read32(GIF_CHCR) & CHCR_STR, 0, "waiting on the mask");
    assert_eq!(pixel(&mut system, 9, 9), [0, 0, 0, 0xff]);

    system.bus.write128(VIF1_FIFO, qword([mskpath3(false), NOP, NOP, NOP]));
    system.run(10).unwrap();
    assert_eq!(pixel(&mut system, 9, 9), [0, 0xff, 0, 0xff]);
}

/// Upper NOP / lower NOP / E bit.
const VU_NOP_UPPER: u32 = 0x0000_02ff;
const VU_NOP_LOWER: u32 = 0x8000_033c;
const VU_E_BIT: u32 = 1 << 30;

#[test]
fn vu1_microprogram_transforms_a_vertex_and_xgkicks_it() {
    // With VU1 and the GS inline and on their own thread.
    for threaded in [false, true] {
        let mut system = system();
        system.bus.graphics.set_threaded(threaded);
        let xyzw = 0xf << 21;
        // LQ vf1, 10(vi0); FTOI4 vf2, vf1; SQ.xy vf2, 6(vi0); XGKICK vi0 (E).
        let lq = xyzw | (1 << 16) | 10;
        let ftoi4 = xyzw | (2 << 16) | (1 << 11) | (5 << 6) | 0x3c | 1;
        let sq_xy = (0x01 << 25) | (0xc << 21) | (2 << 11) | 6;
        let xgkick = (0x40 << 25) | (27 << 6) | 0x3c;
        let program = [
            (VU_NOP_UPPER, lq),
            (ftoi4, VU_NOP_LOWER),
            (VU_NOP_UPPER, sq_xy),
            (VU_NOP_UPPER | VU_E_BIT, xgkick),
            (VU_NOP_UPPER, VU_NOP_LOWER),
        ];
        // The packet's first vertex is patched by the program; (4, 4) would
        // draw elsewhere if the transform did not happen.
        let mut packet = sprite_packet(0xff); // red
        packet[6] = (4 * 16) | ((4 * 16) << 32);

        let mut stream = vec![(0x4a << 24) | ((program.len() as u32) << 16)]; // MPG at 0
        for (upper, lower) in program {
            stream.extend([lower, upper]);
        }
        stream.push(STCYCL_1_1);
        stream.push(unpack_v4_32(packet.len() as u32, 0));
        for q in &packet {
            stream.extend((0..4).map(|k| (q >> (32 * k)) as u32));
        }
        stream.push(unpack_v4_32(1, 10));
        stream.extend([8.0f32, 8.0, 0.0, 0.0].map(f32::to_bits));
        stream.push(0x14 << 24); // MSCAL 0
        while stream.len() % 4 != 0 {
            stream.push(NOP);
        }
        let qwords: Vec<u128> = stream.chunks(4).map(|c| qword(c.try_into().unwrap())).collect();
        store(&mut system, 0x60000, &qwords);
        system.bus.write32(VIF1_MADR, 0x60000);
        system.bus.write32(VIF1_QWC, qwords.len() as u32);
        system.bus.write32(VIF1_CHCR, CHCR_STR | CHCR_DIR);
        system.run(10).unwrap();

        assert!(!system.bus.vu(1).running());
        assert_eq!(
            pixel(&mut system, 9, 9),
            [0xff, 0, 0, 0xff],
            "drawn from the transformed vertex"
        );
        assert_eq!(pixel(&mut system, 5, 5), [0, 0, 0, 0xff]);
    }
}

/// GIF A+D packet writing `(register, value)` pairs.
fn ad_packet(writes: &[(u64, u64)]) -> Vec<u128> {
    let tag = (writes.len() as u128) | (1 << 15) | (1 << 60) | (0xe << 64);
    let mut packet = vec![tag];
    packet.extend(writes.iter().map(|&(r, v)| u128::from(v) | (u128::from(r) << 64)));
    packet
}

const BITBLTBUF: u64 = 0x50;
const TRXREG: u64 = 0x52;
const TRXDIR: u64 = 0x53;
const GIF_FIFO: u32 = 0x1000_6000;
const STAT_FDR: u32 = 1 << 23;

/// Uploads `pixels` as an 8×1 CT32 rectangle at block 64, then starts
/// reading it back (`TRXDIR` = 1).
fn start_download(system: &mut System, pixels: &[u32; 8]) {
    let buffer = (64u64 << 32) | (1 << 48); // destination: block 64, width 64
    let mut packet = ad_packet(&[(BITBLTBUF, buffer), (TRXREG, 8 | (1 << 32)), (TRXDIR, 0)]);
    packet.push((2 << 58) | 2 | (1 << 15)); // IMAGE, 2 quadwords
    packet.extend(pixels.chunks(4).map(|c| qword(c.try_into().unwrap())));
    let source = 64 | (1 << 16); // source: block 64, width 64
    packet.extend(ad_packet(&[(BITBLTBUF, source), (TRXDIR, 1)]));
    for q in packet {
        system.bus.write128(GIF_FIFO, q);
    }
    system.bus.write32(VIF1_STAT, STAT_FDR);
}

#[test]
fn reversed_vif1_fifo_reads_gs_local_memory() {
    let mut system = system();
    let pixels = [1, 2, 3, 4, 5, 6, 7, 8];
    start_download(&mut system, &pixels);
    assert_eq!(system.bus.read32(VIF1_STAT) >> 24 & 0x1f, 2, "FQC");
    assert_eq!(system.bus.read128(VIF1_FIFO), qword([1, 2, 3, 4]));
    assert_eq!(system.bus.read128(VIF1_FIFO), qword([5, 6, 7, 8]));
    assert_eq!(system.bus.read32(VIF1_STAT) >> 24 & 0x1f, 0, "drained");
}

#[test]
fn vif1_dma_to_memory_downloads_from_the_gs() {
    // With VU1 and the GS inline and on their own thread.
    for threaded in [false, true] {
        let mut system = system();
        system.bus.graphics.set_threaded(threaded);
        let pixels = [9, 10, 11, 12, 13, 14, 15, 16];
        start_download(&mut system, &pixels);
        system.bus.write32(VIF1_MADR, 0x70000);
        system.bus.write32(VIF1_QWC, 2);
        system.bus.write32(VIF1_CHCR, CHCR_STR); // DIR = 0
        system.run(10).unwrap();
        assert_eq!(system.bus.read128(0x70000), qword([9, 10, 11, 12]));
        assert_eq!(system.bus.read128(0x70010), qword([13, 14, 15, 16]));
        assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
    }
}
