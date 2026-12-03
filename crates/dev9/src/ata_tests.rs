//! The hard disk through the SPEED's registers and DMA FIFO, driven as
//! the PS2's ATA driver (`atad`) drives it.

use std::io::Cursor;

use super::*;

const SPD: u32 = DEV9_BASE;
const REV_3: u32 = SPD + 0x04;
const R_0E: u32 = SPD + 0x0e;
const INTR_STAT: u32 = SPD + 0x28;
const DMA_CTRL: u32 = SPD + 0x24;
const XFR_CTRL: u32 = SPD + 0x32;
const DBUF_STAT: u32 = SPD + 0x38;
const IF_CTRL: u32 = SPD + 0x64;
const DATA: u32 = SPD + 0x40;
const FEATURE: u32 = SPD + 0x42;
const NSECTOR: u32 = SPD + 0x44;
const SECTOR_REG: u32 = SPD + 0x46;
const LCYL: u32 = SPD + 0x48;
const HCYL: u32 = SPD + 0x4a;
const SELECT: u32 = SPD + 0x4c;
const COMMAND: u32 = SPD + 0x4e;
const CONTROL: u32 = SPD + 0x5c;

const BUSY: u32 = 0x80;
const READY: u32 = 0x40;
const DRQ: u32 = 0x08;
const ERR: u32 = 0x01;
/// `IF_CTRL` as atad leaves it: the drive out of reset.
const IF_RUNNING: u32 = 1 << 6;
const IF_READ: u32 = 1 << 1;
const IF_DMAEN: u32 = 1 << 2;
const XFR_DMAEN: u32 = 1 << 7;
const XFR_WRITE: u32 = 1 << 0;

/// 16 MiB, each sector filled with its own number.
fn image() -> Vec<u8> {
    let sectors = 16 * 1024 * 1024 / SECTOR;
    (0..sectors).flat_map(|n| std::iter::repeat_n((n % 251) as u8, SECTOR)).collect()
}

fn drive() -> Dev9 {
    let image = image();
    let size = image.len() as u64;
    let mut dev9 = Dev9::new();
    dev9.insert_hdd(Ata::new(Box::new(Cursor::new(image)), size, None));
    dev9.write(IF_CTRL, IF_RUNNING, 2);
    // nIEN clear: the drive interrupts.
    dev9.write(CONTROL, 0, 2);
    dev9
}

fn status(dev9: &mut Dev9) -> u32 {
    dev9.read(COMMAND, 2)
}

fn command(dev9: &mut Dev9, lba: u32, count: u8, command: u8) {
    dev9.write(SELECT, 0x40 | (lba >> 24) & 0xf, 1);
    dev9.write(NSECTOR, count.into(), 1);
    dev9.write(SECTOR_REG, lba & 0xff, 1);
    dev9.write(LCYL, (lba >> 8) & 0xff, 1);
    dev9.write(HCYL, (lba >> 16) & 0xff, 1);
    dev9.write(COMMAND, command.into(), 1);
}

#[test]
fn the_bay_reports_the_ata_interface_and_no_drive() {
    let mut dev9 = Dev9::new();
    assert!(!dev9.enabled(), "nothing in the bay: the adapter is absent");
    dev9.insert_hdd(Ata::new(Box::new(Cursor::new(image())), 16 << 20, None));
    assert!(dev9.enabled() && !dev9.networked());
    assert_eq!(dev9.read(REV_3, 2), 1 << 1, "ATA, no SMAP without a network");
    assert_eq!(dev9.read(R_0E, 2), 2, "the hard disk module is in");
    assert!(dev9.eject_hdd().is_some());
    assert!(!dev9.enabled());
}

#[test]
fn identify_device_reads_out_by_pio() {
    let mut dev9 = drive();
    assert_eq!(status(&mut dev9) & (BUSY | READY), READY);
    dev9.write(SELECT, 0x40, 1);
    dev9.write(COMMAND, 0xec, 1);
    assert!(dev9.take_interrupt() || dev9.read(INTR_STAT, 2) & 1 != 0);
    assert_eq!(dev9.read(INTR_STAT, 2) & 1, 1, "INTRQ");
    assert_eq!(status(&mut dev9) & DRQ, DRQ);
    assert_eq!(dev9.read(INTR_STAT, 2) & 1, 0, "reading STATUS clears INTRQ");
    let words: Vec<u16> = (0..256).map(|_| dev9.read(DATA, 2) as u16).collect();
    assert_eq!(status(&mut dev9) & DRQ, 0, "all read");
    let sectors = 16 * 1024 * 1024 / SECTOR as u32;
    assert_eq!(u32::from(words[60]) | u32::from(words[61]) << 16, sectors);
    assert_eq!(words[49] & (1 << 9), 1 << 9, "LBA");
    let model: Vec<u8> = words[27..47].iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(model.starts_with(b"PCSX2-DEV9-ATA-HDD"));
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(bytes[510], 0xa5);
    assert_eq!(bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b)), 0, "checksum");
}

#[test]
fn sony_identify_returns_the_sce_id() {
    let mut dev9 = drive();
    dev9.write(FEATURE, 0xec, 1);
    dev9.write(COMMAND, 0x8e, 1);
    let bytes: Vec<u8> = (0..256).flat_map(|_| (dev9.read(DATA, 2) as u16).to_le_bytes()).collect();
    assert!(bytes.starts_with(b"Sony Computer Entertainment Inc.SCPH-20401"));
}

#[test]
fn read_dma_moves_sectors_through_the_fifo() {
    let mut dev9 = drive();
    dev9.write(DMA_CTRL, 0, 2); // channel 8 serves the drive
    command(&mut dev9, 0x1234, 3, 0xc8);
    assert_eq!(status(&mut dev9) & (DRQ | ERR), DRQ, "ready to transfer");
    dev9.write(XFR_CTRL, XFR_DMAEN, 2);
    dev9.write(IF_CTRL, IF_RUNNING | IF_READ | IF_DMAEN, 2);
    assert_eq!(dev9.read(DBUF_STAT, 2) & 0x1f, 3, "three blocks in the FIFO");
    let mut data = vec![0; 3 * SECTOR];
    assert!(dev9.dma_read(&mut data), "the channel completes");
    for (k, sector) in data.chunks(SECTOR).enumerate() {
        assert!(sector.iter().all(|&b| b == ((0x1234 + k) % 251) as u8), "sector {k}");
    }
    assert_eq!(status(&mut dev9) & (DRQ | BUSY | ERR), 0);
    assert_eq!(dev9.read(DBUF_STAT, 2) & 0x1f, 0, "the FIFO is empty");
}

#[test]
fn a_read_dma_larger_than_the_fifo_takes_several_channel_transfers() {
    let mut dev9 = drive();
    command(&mut dev9, 0, 32, 0xc8);
    dev9.write(XFR_CTRL, XFR_DMAEN, 2);
    dev9.write(IF_CTRL, IF_RUNNING | IF_READ | IF_DMAEN, 2);
    let mut first = vec![0; 16 * SECTOR];
    assert!(dev9.dma_read(&mut first));
    assert_eq!(first[16 * SECTOR - 1], 15);
    // The drive refilled the FIFO with the rest as the IOP emptied it.
    assert_eq!(dev9.read(DBUF_STAT, 2) & 0x1f, 16, "the second half waits in the FIFO");
    let mut second = vec![0; 16 * SECTOR];
    assert!(dev9.dma_read(&mut second));
    assert_eq!(second[0], 16);
    assert_eq!(status(&mut dev9) & DRQ, 0);
    assert_eq!(dev9.read(DBUF_STAT, 2) & 0x1f, 0);
}

#[test]
fn write_dma_reaches_the_image() {
    let mut dev9 = drive();
    command(&mut dev9, 100, 2, 0xca);
    assert_eq!(status(&mut dev9) & DRQ, DRQ);
    dev9.write(XFR_CTRL, XFR_DMAEN | XFR_WRITE, 2);
    dev9.write(IF_CTRL, IF_RUNNING | IF_DMAEN, 2);
    let data: Vec<u8> = (0..2 * SECTOR).map(|n| (n * 7) as u8).collect();
    assert!(dev9.dma_write(&data));
    assert_eq!(status(&mut dev9) & (DRQ | BUSY | ERR), 0);
    // Read it back.
    dev9.write(XFR_CTRL, 0, 2);
    dev9.write(IF_CTRL, IF_RUNNING, 2);
    command(&mut dev9, 100, 2, 0x20);
    let back: Vec<u8> =
        (0..SECTOR).flat_map(|_| (dev9.read(DATA, 2) as u16).to_le_bytes()).collect();
    assert_eq!(back, data);
}

#[test]
fn reading_past_the_end_is_an_id_error() {
    let mut dev9 = drive();
    command(&mut dev9, 0x00ff_ffff, 1, 0xc8);
    let status = status(&mut dev9);
    assert_eq!(status & (ERR | DRQ | BUSY), ERR);
    assert_eq!(dev9.read(FEATURE, 2) & 0x10, 0x10, "IDNF");
}

#[test]
fn without_a_drive_the_status_reads_as_on_a_ps2_with_none() {
    struct Quiet;
    impl NetBackend for Quiet {
        fn send(&mut self, _: &[u8]) {}
        fn recv(&mut self) -> Option<Vec<u8>> {
            None
        }
    }
    let mut dev9 = Dev9::new();
    dev9.attach(Box::new(Quiet));
    assert_eq!(dev9.read(COMMAND, 2), 0xff7f);
    assert_eq!(dev9.read(REV_3, 2), 0b11, "SMAP and ATA");
    assert!(!dev9.dma_write(&[0; 512]), "a transfer to no drive never completes");
}
