use std::sync::{Arc, Mutex};

use super::*;

const SMAP: u32 = DEV9_BASE + 0x100;
const INTR_STAT: u32 = DEV9_BASE + 0x28;
const INTR_MASK: u32 = DEV9_BASE + 0x2a;
const DMA_CTRL: u32 = DEV9_BASE + 0x24;
const BD_MODE: u32 = SMAP + 0x02;
const INTR_CLR: u32 = SMAP + 0x28;
const TXFIFO_CTRL: u32 = SMAP + 0xf00;
const TXFIFO_WR_PTR: u32 = SMAP + 0xf04;
const TXFIFO_FRAME_INC: u32 = SMAP + 0xf10;
const TXFIFO_DATA: u32 = SMAP + 0x1000;
const RXFIFO_CTRL: u32 = SMAP + 0xf30;
const RXFIFO_RD_PTR: u32 = SMAP + 0xf34;
const RXFIFO_FRAME_CNT: u32 = SMAP + 0xf3c;
const RXFIFO_DATA: u32 = SMAP + 0x1100;
const EMAC3: u32 = SMAP + 0x1f00;
const BD_TX: u32 = SMAP + 0x2f00;
const BD_RX: u32 = SMAP + 0x3100;
const RXEND: u16 = 1 << 5;
const TXEND: u16 = 1 << 4;
const TXDNV: u16 = 1 << 2;

/// A backend recording what the PS2 sends and holding frames for it.
#[derive(Default, Clone)]
struct Wire {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
    incoming: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl NetBackend for Wire {
    fn send(&mut self, frame: &[u8]) {
        self.sent.lock().unwrap().push(frame.to_vec());
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        self.incoming.lock().unwrap().pop_front()
    }

    fn api(&self) -> u8 {
        4
    }
}

fn dev9() -> (Dev9, Wire) {
    let wire = Wire::default();
    let mut dev9 = Dev9::new();
    dev9.attach(Box::new(wire.clone()));
    (dev9, wire)
}

/// A frame from `source` to `destination` with an IPv4 header.
fn frame(destination: [u8; 6], source: [u8; 6], length: usize) -> Vec<u8> {
    let mut frame: Vec<u8> = (0..length).map(|n| n as u8).collect();
    frame[..6].copy_from_slice(&destination);
    frame[6..12].copy_from_slice(&source);
    frame[12..14].copy_from_slice(&[0x08, 0x00]);
    frame
}

/// Writes an EMAC3 register as drivers do: two halves, high half first.
fn emac3_write(dev9: &mut Dev9, offset: u32, value: u32) {
    dev9.write(EMAC3 + offset, value >> 16, 2);
    dev9.write(EMAC3 + offset + 2, value & 0xffff, 2);
}

fn emac3_read(dev9: &mut Dev9, offset: u32) -> u32 {
    dev9.read(EMAC3 + offset, 2) << 16 | dev9.read(EMAC3 + offset + 2, 2)
}

/// Queues `frame` for sending from transmit descriptor `index` by PIO.
fn queue_tx(dev9: &mut Dev9, index: u32, frame: &[u8]) {
    let pointer = 0x1000 + dev9.read(TXFIFO_WR_PTR, 4);
    for word in frame.chunks(4) {
        let mut bytes = [0; 4];
        bytes[..word.len()].copy_from_slice(word);
        dev9.write(TXFIFO_DATA, u32::from_le_bytes(bytes), 4);
    }
    let bd = BD_TX + 8 * index;
    dev9.write(bd + 4, frame.len() as u32, 2);
    dev9.write(bd + 6, pointer, 2);
    dev9.write(bd, 0x8000, 2);
    dev9.write(TXFIFO_FRAME_INC, 1, 1);
}

#[test]
fn absent_without_a_backend() {
    let mut dev9 = Dev9::new();
    assert_eq!(dev9.read(DEV9_R_REV, 2), 0);
    assert_eq!(dev9.read(DEV9_BASE + 0x04, 2), 0);
    dev9.write(INTR_MASK, 0xffff, 2);
    assert_eq!(dev9.read(INTR_MASK, 2), 0);
    assert!(!dev9.inject_rx(&[0; 60]) && !dev9.inject_tx(&[0; 60]));
}

#[test]
fn identifies_as_an_expansion_bay_network_adapter() {
    let (mut dev9, _) = dev9();
    assert_eq!(dev9.read(DEV9_R_REV, 2), 0x32);
    assert_eq!(dev9.read(DEV9_BASE + 0x02, 2), 0x11);
    assert_eq!(
        dev9.read(DEV9_BASE + 0x04, 2),
        0b11,
        "SMAP, and the ATA interface the bay always has"
    );
    assert_eq!(dev9.api(), 4);
}

#[test]
fn the_mac_is_read_from_the_eeprom() {
    let (mut dev9, _) = dev9();
    dev9.set_mac([0x00, 0x04, 0x1f, 0x12, 0x34, 0x56]);
    let pio =
        |dev9: &mut Dev9, bit: bool| dev9.write(DEV9_BASE + 0x2e, 0xc0 | u32::from(bit) << 5, 2);
    dev9.write(DEV9_BASE + 0x2c, 0xe0, 2);
    // Start, read (10), address 0.
    for bit in [true, true, false, false, false, false, false, false, false] {
        pio(&mut dev9, bit);
    }
    assert_eq!(dev9.read(DEV9_BASE + 0x2e, 2), 0, "dummy bit");
    let word = (0..16).fold(0u16, |w, _| w << 1 | (dev9.read(DEV9_BASE + 0x2e, 2) >> 4) as u16);
    assert_eq!(word, 0x0400);
}

#[test]
fn transmit_sends_ready_descriptors_and_interrupts() {
    let (mut dev9, wire) = dev9();
    dev9.write(INTR_MASK, u32::from(TXEND | RXEND), 2);
    let first = frame([0xff; 6], DEFAULT_MAC, 42);
    let second = frame([1; 6], DEFAULT_MAC, 61);
    queue_tx(&mut dev9, 0, &first);
    queue_tx(&mut dev9, 1, &second);
    assert_eq!(dev9.read(SMAP + 0xf0c, 1), 2, "TX frame count");
    emac3_write(&mut dev9, 0x08, 1 << 31); // TxMODE0: get new packet

    assert_eq!(*wire.sent.lock().unwrap(), [first, second.clone()]);
    assert_eq!(dev9.read(BD_TX, 2) & 0x8000, 0, "descriptor handed back");
    assert_eq!(dev9.read(SMAP + 0xf0c, 1), 0);
    assert_eq!(emac3_read(&mut dev9, 0x08), 0, "GNP clears");
    assert!(dev9.take_interrupt());
    assert!(!dev9.take_interrupt(), "taken");
    assert_eq!(dev9.read(INTR_STAT, 2) as u16, TXEND);
    dev9.write(INTR_CLR, u32::from(TXEND), 2);
    assert_eq!(dev9.read(INTR_STAT, 2), 0);
    assert_eq!(dev9.capture.stats().tx_packets, 2);
    assert_eq!(dev9.capture.stats().tx_bytes, 103);
    assert_eq!(dev9.ip(), [second[26], second[27], second[28], second[29]], "learnt");

    // Nothing ready: "descriptor not valid".
    emac3_write(&mut dev9, 0x08, 1 << 31);
    assert_eq!(dev9.read(INTR_STAT, 2) as u16, TXDNV);
    assert!(!dev9.take_interrupt(), "TXDNV is masked");
}

#[test]
fn receive_fills_descriptors_for_our_frames_only() {
    let (mut dev9, wire) = dev9();
    dev9.write(INTR_MASK, u32::from(RXEND), 2);
    let ours = frame(DEFAULT_MAC, [2; 6], 63);
    let broadcast = frame([0xff; 6], [2; 6], 60);
    wire.incoming.lock().unwrap().extend([
        frame([3; 6], [2; 6], 60),         // someone else's
        frame([0xff; 6], DEFAULT_MAC, 60), // our own broadcast
        ours.clone(),
        broadcast.clone(),
    ]);
    dev9.poll();
    assert!(dev9.take_interrupt());
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 2);
    assert_eq!(dev9.read(BD_RX, 2) & 0x8000, 0, "descriptor filled");
    assert_eq!(dev9.read(BD_RX + 4, 2), 63);
    assert_eq!(dev9.read(BD_RX + 6, 2), 0x4000);
    assert_eq!(dev9.read(BD_RX + 8 + 6, 2), 0x4000 + 64, "padded to 4 bytes");

    let words: Vec<u8> = (0..16).flat_map(|_| dev9.read(RXFIFO_DATA, 4).to_le_bytes()).collect();
    assert_eq!(&words[..63], &ours[..]);
    assert_eq!(dev9.read(RXFIFO_RD_PTR, 4), 64);
    assert_eq!(dev9.capture.stats().rx_packets, 2);

    // The driver takes the frame back.
    dev9.write(SMAP + 0xf40, 1, 1);
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 1);
}

#[test]
fn receive_waits_for_a_free_descriptor() {
    let (mut dev9, wire) = dev9();
    dev9.write(BD_RX, 0, 2); // the driver has not freed descriptor 0
    wire.incoming.lock().unwrap().push_back(frame(DEFAULT_MAC, [2; 6], 60));
    dev9.poll();
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 0);
    dev9.write(BD_RX, 0x8000, 2);
    dev9.poll();
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 1, "kept and delivered later");
}

#[test]
fn injection_bypasses_the_backend() {
    let (mut dev9, wire) = dev9();
    assert!(dev9.inject_rx(&frame([9; 6], [2; 6], 60)), "no address filter");
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 1);
    assert!(dev9.inject_tx(&[7; 60]));
    assert_eq!(wire.sent.lock().unwrap().len(), 1);
    assert!(!dev9.inject_tx(&[0; MAX_FRAME + 1]) && !dev9.inject_rx(&[]));
    let stats = dev9.capture.stats();
    assert_eq!((stats.rx_packets, stats.tx_packets), (1, 1));
}

#[test]
fn soft_reset_and_phy_access() {
    let (mut dev9, _) = dev9();
    emac3_write(&mut dev9, 0x00, 1 << 29); // MODE0: soft reset
    assert_eq!(emac3_read(&mut dev9, 0x00), 0xc000_0000, "reset done, MACs idle");

    // PHY read of BMSR (register 1) at PHY address 1.
    emac3_write(&mut dev9, 0x5c, 1 << 12 | 1 << 5 | 1);
    let sta = emac3_read(&mut dev9, 0x5c);
    assert_ne!(sta & 1 << 15, 0, "complete");
    assert_eq!(sta >> 16 & 0x24, 0x24, "link up, autonegotiated");
    emac3_write(&mut dev9, 0x5c, 1 << 12 | 2);
    assert_eq!(emac3_read(&mut dev9, 0x5c) >> 16, 0x2000, "DP83846A ID");

    // BMCR write with reset: reset clears, bit 0 sets.
    emac3_write(&mut dev9, 0x5c, 0x8000_0000 | 2 << 12);
    emac3_write(&mut dev9, 0x5c, 1 << 12);
    assert_eq!(emac3_read(&mut dev9, 0x5c) >> 16, 1);

    // 32-bit accesses split into halves, low address first.
    dev9.write(EMAC3 + 0x1c, 0x0102_0304, 4);
    assert_eq!(dev9.read(EMAC3 + 0x1c, 2), 0x0304);
    assert_eq!(dev9.read(EMAC3 + 0x1c, 4), 0x0102_0304);
}

#[test]
fn descriptors_can_be_byte_swapped() {
    let (mut dev9, _) = dev9();
    dev9.write(BD_MODE, 1, 1);
    assert_eq!(dev9.read(BD_MODE, 1), 1);
    dev9.write(BD_TX + 4, 0x2a00, 2);
    assert_eq!(dev9.read(BD_TX + 4, 2), 0x2a00);
    dev9.write(BD_MODE, 0, 1);
    assert_eq!(dev9.read(BD_TX + 4, 2), 0x002a);
}

#[test]
fn dma_needs_smap_routing_and_fifo_enable() {
    let (mut dev9, wire) = dev9();
    let data: Vec<u8> = (0..64).collect();
    assert!(!dev9.dma_write(&data), "routed to the (absent) hard disk: never completes");
    dev9.write(DMA_CTRL, 1, 2);
    assert!(dev9.dma_write(&data), "completes, but FIFO DMA is off");
    assert_eq!(dev9.read(TXFIFO_WR_PTR, 4), 0, "nothing taken");
    dev9.write(TXFIFO_CTRL, 2, 1);
    assert!(dev9.dma_write(&data));
    assert_eq!(dev9.read(TXFIFO_CTRL, 1), 0, "DMA enable clears");
    assert_eq!(dev9.read(TXFIFO_WR_PTR, 4), 64);
    let bd = BD_TX;
    dev9.write(bd + 4, 60, 2);
    dev9.write(bd + 6, 0x1000, 2);
    dev9.write(bd, 0x8000, 2);
    emac3_write(&mut dev9, 0x08, 1 << 31);
    assert_eq!(wire.sent.lock().unwrap()[0], data[..60]);

    assert!(dev9.inject_rx(&data));
    dev9.write(RXFIFO_CTRL, 2, 1);
    let mut out = [0u8; 64];
    assert!(dev9.dma_read(&mut out));
    assert_eq!(out[..], data[..]);
    assert_eq!(dev9.read(RXFIFO_RD_PTR, 4), 64);
    let mut untouched = [0xaa; 4];
    assert!(dev9.dma_read(&mut untouched));
    assert_eq!(untouched, [0xaa; 4], "one block per enable");
}

#[test]
fn fifo_resets_restore_pointers() {
    let (mut dev9, _) = dev9();
    dev9.write(TXFIFO_DATA, 1, 4);
    dev9.write(TXFIFO_FRAME_INC, 1, 1);
    dev9.write(TXFIFO_CTRL, 1, 1);
    assert_eq!(dev9.read(TXFIFO_WR_PTR, 4), 0);
    assert_eq!(dev9.read(SMAP + 0xf0c, 1), 0);
    assert_eq!(dev9.read(SMAP + 0xf08, 4), 16384);
    assert!(dev9.inject_rx(&[1; 60]));
    dev9.write(RXFIFO_CTRL, 1, 1);
    assert_eq!(dev9.read(RXFIFO_FRAME_CNT, 1), 0);
}

#[test]
fn unmasking_a_pending_cause_interrupts() {
    let (mut dev9, _) = dev9();
    assert!(dev9.inject_rx(&[1; 60]));
    assert!(!dev9.take_interrupt(), "masked");
    dev9.write(INTR_MASK, u32::from(RXEND), 2);
    assert!(dev9.take_interrupt());
}
