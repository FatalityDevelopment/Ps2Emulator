//! The DEV9 network adapter and its hard disk on the IOP bus: registers,
//! DMA channel 8 and the IOP interrupt.

use std::sync::{Arc, Mutex};

use ps2_dev9::{Ata, DEV9_R_REV, NetBackend, SECTOR};
use ps2_system::{BIOS_SIZE, Bios, System, iop_bus::IopBus, iop_intc::IopInterrupt};

const SPEED: u32 = 0x1000_0000;
const INTR_MASK: u32 = SPEED + 0x2a;
const DMA_CTRL: u32 = SPEED + 0x24;
const SMAP: u32 = SPEED + 0x100;
const TXFIFO_CTRL: u32 = SMAP + 0xf00;
const BD_TX: u32 = SMAP + 0x2f00;
const TXMODE0: u32 = SMAP + 0x1f08;
const DMA8: u32 = 0x1f80_1510;
const DPCR2: u32 = 0x1f80_1570;
const START: u32 = 1 << 24;
const TXEND: u16 = 1 << 4;

#[derive(Clone, Default)]
struct Wire(Arc<Mutex<Vec<Vec<u8>>>>);

impl NetBackend for Wire {
    fn send(&mut self, frame: &[u8]) {
        self.0.lock().unwrap().push(frame.to_vec());
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        None
    }
}

/// A system whose CPUs spin, so only DMA and devices act.
fn system() -> System {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    let spin = [0x1000_ffffu32, 0]; // beq zero, zero, -1 ; nop
    for (n, word) in spin.into_iter().enumerate() {
        ps2_ee::Bus::write32(&mut system.bus, 0x1000 + 4 * n as u32, word);
        system.bus.iop_ram.write(0x100 + 4 * n as u32, word.to_le_bytes());
    }
    system.ee.set_pc(0x8000_1000);
    system.iop.set_pc(0x8000_0100);
    system
}

fn iop(system: &mut System) -> IopBus<'_> {
    IopBus { bus: &mut system.bus, now: 0, pc: 0 }
}

#[test]
fn absent_until_a_backend_is_attached() {
    let mut system = system();
    assert_eq!(ps2_iop::Bus::read16(&mut iop(&mut system), DEV9_R_REV), 0);
    assert_eq!(ps2_iop::Bus::read16(&mut iop(&mut system), SPEED + 4), 0);
    system.bus.dev9.attach(Box::new(Wire::default()));
    assert_eq!(ps2_iop::Bus::read16(&mut iop(&mut system), DEV9_R_REV), 0x32);
    assert_eq!(ps2_iop::Bus::read8(&mut iop(&mut system), DEV9_R_REV), 0x32);
    assert_eq!(
        ps2_iop::Bus::read16(&mut iop(&mut system), SPEED + 4),
        0b11,
        "SMAP present, and the ATA interface the bay always has"
    );
}

#[test]
fn a_frame_sent_by_dma_reaches_the_backend_and_interrupts() {
    let mut system = system();
    let wire = Wire::default();
    system.bus.dev9.attach(Box::new(wire.clone()));
    let frame: Vec<u8> = (0..64).collect();
    for (k, &byte) in frame.iter().enumerate() {
        system.bus.iop_ram.write(0x6000 + k as u32, [byte]);
    }
    let mut bus = iop(&mut system);
    ps2_iop::Bus::write16(&mut bus, INTR_MASK, TXEND);
    ps2_iop::Bus::write16(&mut bus, DMA_CTRL, 1); // channel 8 serves the SMAP
    ps2_iop::Bus::write8(&mut bus, TXFIFO_CTRL, 2); // TX FIFO DMA enable
    ps2_iop::Bus::write32(&mut bus, DPCR2, 1 << 7); // channel 8 on
    ps2_iop::Bus::write32(&mut bus, DMA8, 0x6000);
    ps2_iop::Bus::write32(&mut bus, DMA8 + 4, (1 << 16) | 16); // one block of 16 words
    // As dev9.irx starts it: bit 30 set beside start, busy and direction.
    ps2_iop::Bus::write32(&mut bus, DMA8 + 8, 0x4100_0201);
    system.run(2_000).unwrap();
    assert_eq!(ps2_iop::Bus::read32(&mut iop(&mut system), DMA8 + 8) & START, 0, "complete");

    let mut bus = iop(&mut system);
    ps2_iop::Bus::write16(&mut bus, BD_TX + 4, 60);
    ps2_iop::Bus::write16(&mut bus, BD_TX + 6, 0x1000);
    ps2_iop::Bus::write16(&mut bus, BD_TX, 0x8000);
    ps2_iop::Bus::write16(&mut bus, TXMODE0, 0x8000); // get new packet
    ps2_iop::Bus::write16(&mut bus, TXMODE0 + 2, 0);
    assert_eq!(*wire.0.lock().unwrap(), [frame[..60].to_vec()]);

    let dev9_bit = 1 << IopInterrupt::Pcmcia as u32;
    assert_eq!(system.bus.iop_intc.stat() & dev9_bit, 0, "delivered at the next sync");
    system.run(2_000).unwrap();
    assert_eq!(system.bus.iop_intc.stat() & dev9_bit, dev9_bit);
}

#[test]
fn a_hard_disk_read_reaches_iop_ram_by_dma_and_interrupts() {
    let mut system = system();
    // 16 MiB, each sector filled with its number.
    let image: Vec<u8> =
        (0..(16 << 20) / SECTOR).flat_map(|n| std::iter::repeat_n(n as u8, SECTOR)).collect();
    let size = image.len() as u64;
    system.bus.dev9.insert_hdd(Ata::new(Box::new(std::io::Cursor::new(image)), size, None));
    let mut bus = iop(&mut system);
    ps2_iop::Bus::write16(&mut bus, SPEED + 0x64, 1 << 6); // drive out of reset
    ps2_iop::Bus::write16(&mut bus, SPEED + 0x5c, 0); // nIEN clear
    ps2_iop::Bus::write16(&mut bus, INTR_MASK, 1); // ATA INTRQ
    ps2_iop::Bus::write16(&mut bus, DMA_CTRL, 0); // channel 8 serves the drive
    // READ DMA, 2 sectors from LBA 5.
    for (offset, value) in [(0x4c, 0x40), (0x44, 2), (0x46, 5), (0x48, 0), (0x4a, 0), (0x4e, 0xc8)]
    {
        ps2_iop::Bus::write16(&mut bus, SPEED + offset, value);
    }
    ps2_iop::Bus::write16(&mut bus, SPEED + 0x32, 1 << 7); // FIFO → IOP, DMA on
    ps2_iop::Bus::write16(&mut bus, SPEED + 0x64, (1 << 6) | (1 << 1) | (1 << 2)); // drive → FIFO
    ps2_iop::Bus::write32(&mut bus, DPCR2, 1 << 7);
    ps2_iop::Bus::write32(&mut bus, DMA8, 0x8000);
    ps2_iop::Bus::write32(&mut bus, DMA8 + 4, (2 << 16) | 128); // 2 blocks of 128 words
    ps2_iop::Bus::write32(&mut bus, DMA8 + 8, 0x0100_0200);
    system.run(2_000).unwrap();
    assert_eq!(ps2_iop::Bus::read32(&mut iop(&mut system), DMA8 + 8) & START, 0, "complete");
    assert_eq!(system.bus.iop_ram.read::<1>(0x8000), [5]);
    assert_eq!(system.bus.iop_ram.read::<1>(0x8000 + SECTOR as u32), [6]);
    let dev9_bit = 1 << IopInterrupt::Pcmcia as u32;
    assert_eq!(system.bus.iop_intc.stat() & dev9_bit, dev9_bit, "the drive interrupted");
}
