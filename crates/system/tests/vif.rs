//! VIF0/VIF1 end to end: VU memory, FIFO stores, DMA (with tag transfer
//! and stalls), PATH2 drawing and PATH3 masking.

use ps2_ee::Bus;
use ps2_system::{BIOS_SIZE, Bios, System, intc::Interrupt};

const D_CTRL: u32 = 0x1000_e000;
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
    // Display circuit 1: 640×448 CT32 framebuffer at 0.
    system.bus.write64(0x1200_0000, 1);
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

fn pixel(system: &System, x: usize, y: usize) -> [u8; 4] {
    let frame = system.bus.gs.frame().expect("display enabled");
    frame.rgba[(y * frame.width as usize + x) * 4..][..4].try_into().unwrap()
}

#[test]
fn vu_memory_is_mapped_and_vu0_mirrors() {
    let mut system = system();
    system.bus.write32(VU1_DATA + 0x10, 0x1234_5678);
    assert_eq!(system.bus.vu[1].read_qword(1)[0], 0x1234_5678);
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
    assert_eq!(pixel(&system, 9, 9), [0xff, 0, 0, 0xff]);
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
    assert_eq!(pixel(&system, 9, 9), [0, 0, 0xff, 0xff]);
    assert_eq!(system.bus.read32(VIF1_CHCR) & CHCR_STR, 0, "channel finished");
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
    assert_eq!(system.bus.vu[0].read_qword(3), [1, 2, 3, 4]);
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
    assert_eq!(system.bus.vu[1].read_qword(0), [0; 4]);

    system.bus.write32(VIF1_FBRST, 8); // STC
    system.run(10).unwrap();
    assert_eq!(system.bus.vu[1].read_qword(0), [5, 6, 7, 8]);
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
    assert_eq!(pixel(&system, 9, 9), [0, 0, 0, 0xff]);

    system.bus.write128(VIF1_FIFO, qword([mskpath3(false), NOP, NOP, NOP]));
    system.run(10).unwrap();
    assert_eq!(pixel(&system, 9, 9), [0, 0xff, 0, 0xff]);
}

/// Upper NOP / lower NOP / E bit.
const VU_NOP_UPPER: u32 = 0x0000_02ff;
const VU_NOP_LOWER: u32 = 0x8000_033c;
const VU_E_BIT: u32 = 1 << 30;

#[test]
fn vu1_microprogram_transforms_a_vertex_and_xgkicks_it() {
    let mut system = system();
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

    assert!(!system.bus.vu_core[1].running());
    assert_eq!(pixel(&system, 9, 9), [0xff, 0, 0, 0xff], "drawn from the transformed vertex");
    assert_eq!(pixel(&system, 5, 5), [0, 0, 0, 0xff]);
}
