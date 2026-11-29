//! The PS2's device registers: every I/O register in the EE's and the
//! IOP's hardware blocks, with its width, access and bitfields, so
//! debuggers can name an address and decode a value read from it.
//!
//! The EE layouts follow the EE User's Manual as PCSX2 implements it
//! (`Dmac.h`, `Gif.h`, `Vif.h`, `Counters.h`, `IPU/IPU.h`,
//! `GS/GSRegs.h`, `Hw.h`); the IOP's follow PCSX2's `IopHw.h` and this
//! emulator's devices (`iop_dma`, `iop_timers`, `iop_intc`, SIO2, CDVD,
//! SPU2). SPU2 voice registers are not listed. Addresses are physical;
//! [`register_at`] and [`iop_register_at`] also accept the KSEG0 and
//! KSEG1 windows code reaches them through.

/// How software may access a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Read and written.
    ReadWrite,
    /// Only read (writes are ignored).
    ReadOnly,
    /// Only written (reads return nothing useful).
    WriteOnly,
}

/// A bitfield of a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    /// Its name, as the manual gives it ("STR", "MOD").
    pub name: &'static str,
    /// Its lowest bit.
    pub lsb: u8,
    /// How many bits it has.
    pub width: u8,
    /// What it does.
    pub description: &'static str,
    /// Names of its values, where they have names.
    pub values: &'static [(u64, &'static str)],
}

impl Field {
    /// This field's value in a register value.
    pub fn of(&self, value: u64) -> u64 {
        let mask = if self.width >= 64 { u64::MAX } else { (1 << self.width) - 1 };
        (value >> self.lsb) & mask
    }
}

/// A device register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Register {
    /// Its name ("D_CTRL", "GS_CSR").
    pub name: &'static str,
    /// Its physical address.
    pub address: u32,
    /// Its width in bits (32, or 64 for the GS's privileged registers).
    pub bits: u8,
    /// How software may access it.
    pub access: Access,
    /// What it does.
    pub description: &'static str,
    /// Its bitfields, lowest first (empty: one plain value).
    pub fields: &'static [Field],
}

/// A hardware block: a run of addresses with one device's registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    /// A short id ("dmac", "gs-priv").
    pub id: &'static str,
    /// Its name.
    pub name: &'static str,
    /// Its first physical address.
    pub start: u32,
    /// Its length in bytes.
    pub length: u32,
    /// What it is.
    pub description: &'static str,
    /// Its registers, by address.
    pub registers: &'static [Register],
}

const fn field(name: &'static str, lsb: u8, width: u8, description: &'static str) -> Field {
    Field { name, lsb, width, description, values: &[] }
}

const fn named(
    name: &'static str,
    lsb: u8,
    width: u8,
    description: &'static str,
    values: &'static [(u64, &'static str)],
) -> Field {
    Field { name, lsb, width, description, values }
}

const fn reg(
    name: &'static str,
    address: u32,
    access: Access,
    description: &'static str,
    fields: &'static [Field],
) -> Register {
    Register { name, address, bits: 32, access, description, fields }
}

const fn reg64(
    name: &'static str,
    address: u32,
    access: Access,
    description: &'static str,
    fields: &'static [Field],
) -> Register {
    Register { name, address, bits: 64, access, description, fields }
}

use Access::{ReadOnly, ReadWrite, WriteOnly};

// ------------------------------------------------------------------ timers

const T_MODE: &[Field] = &[
    named(
        "CLKS",
        0,
        2,
        "Clock source",
        &[(0, "BUSCLK"), (1, "BUSCLK/16"), (2, "BUSCLK/256"), (3, "H-blank")],
    ),
    field("GATE", 2, 1, "Gate enable"),
    named("GATS", 3, 1, "Gate source", &[(0, "H-blank"), (1, "V-blank")]),
    named(
        "GATM",
        4,
        2,
        "Gate mode",
        &[
            (0, "count while gate low"),
            (1, "reset on rising edge"),
            (2, "reset on falling edge"),
            (3, "reset on both edges"),
        ],
    ),
    field("ZRET", 6, 1, "Clear the count when it reaches COMP"),
    field("CUE", 7, 1, "Count enable"),
    field("CMPE", 8, 1, "Interrupt when the count reaches COMP"),
    field("OVFE", 9, 1, "Interrupt on overflow"),
    field("EQUF", 10, 1, "Count reached COMP (write 1 to clear)"),
    field("OVFF", 11, 1, "Count overflowed (write 1 to clear)"),
];
const T_16: &[Field] = &[field("VALUE", 0, 16, "16-bit value")];

macro_rules! timer {
    ($n:literal, $base:expr) => {
        [
            reg(concat!("T", $n, "_COUNT"), $base, ReadWrite, "Count", T_16),
            reg(concat!("T", $n, "_MODE"), $base + 0x10, ReadWrite, "Mode", T_MODE),
            reg(concat!("T", $n, "_COMP"), $base + 0x20, ReadWrite, "Compare value", T_16),
        ]
    };
}

const TIMERS_01: &[Register] = &{
    let [a, b, c] = timer!("0", 0x1000_0000);
    let [d, e, f] = timer!("1", 0x1000_0800);
    [
        a,
        b,
        c,
        reg("T0_HOLD", 0x1000_0030, ReadWrite, "Count saved at SBUS interrupt", T_16),
        d,
        e,
        f,
        reg("T1_HOLD", 0x1000_0830, ReadWrite, "Count saved at SBUS interrupt", T_16),
    ]
};
const TIMERS_23: &[Register] = &{
    let [a, b, c] = timer!("2", 0x1000_1000);
    let [d, e, f] = timer!("3", 0x1000_1800);
    [a, b, c, d, e, f]
};

// ------------------------------------------------------------------ IPU

const IPU_CTRL: &[Field] = &[
    field("IFC", 0, 4, "Input FIFO quadwords"),
    field("OFC", 4, 4, "Output FIFO quadwords"),
    field("CBP", 8, 6, "Coded block pattern"),
    field("ECD", 14, 1, "Error code detected"),
    field("SCD", 15, 1, "Start code detected"),
    named("IDP", 16, 2, "Intra DC precision", &[(0, "8 bits"), (1, "9 bits"), (2, "10 bits")]),
    field("AS", 20, 1, "Alternate scan"),
    field("IVF", 21, 1, "Intra VLC format"),
    field("QST", 22, 1, "Q scale step (non-linear)"),
    field("MP1", 23, 1, "MPEG-1 bit stream"),
    named("PCT", 24, 3, "Picture type", &[(1, "I"), (2, "P"), (3, "B"), (4, "D")]),
    field("RST", 30, 1, "Reset (write)"),
    field("BUSY", 31, 1, "Busy"),
];
const IPU_BP: &[Field] = &[
    field("BP", 0, 7, "Bit position in the FIFO's first quadword"),
    field("IFC", 8, 4, "Input FIFO quadwords"),
    field("FP", 16, 2, "Quadwords in the bit-stream buffer"),
];
const IPU: &[Register] = &[
    reg64("IPU_CMD", 0x1000_2000, ReadWrite, "Command (write) / result (read)", &[]),
    reg("IPU_CTRL", 0x1000_2010, ReadWrite, "Control and status", IPU_CTRL),
    reg("IPU_BP", 0x1000_2020, ReadOnly, "Bit-stream position", IPU_BP),
    reg64("IPU_TOP", 0x1000_2030, ReadOnly, "The next 32 bits of the bit stream", &[]),
];

// ------------------------------------------------------------------ GIF

const GIF_CTRL: &[Field] =
    &[field("RST", 0, 1, "Reset the GIF (write)"), field("PSE", 3, 1, "Pause transfers")];
const GIF_MODE: &[Field] = &[
    field("M3R", 0, 1, "Mask PATH3"),
    named("IMT", 2, 1, "PATH3 transfer", &[(0, "continuous"), (1, "intermittent (every 8 QW)")]),
];
const GIF_STAT: &[Field] = &[
    field("M3R", 0, 1, "PATH3 masked by GIF_MODE"),
    field("M3P", 1, 1, "PATH3 masked by VIF1 (MSKPATH3)"),
    field("IMT", 2, 1, "Intermittent mode"),
    field("PSE", 3, 1, "Paused"),
    field("IP3", 5, 1, "PATH3 interrupted"),
    field("P3Q", 6, 1, "PATH3 request queued"),
    field("P2Q", 7, 1, "PATH2 request queued"),
    field("P1Q", 8, 1, "PATH1 request queued"),
    field("OPH", 9, 1, "Outputting data"),
    named(
        "APATH",
        10,
        2,
        "Path transferring",
        &[(0, "idle"), (1, "PATH1"), (2, "PATH2"), (3, "PATH3")],
    ),
    named("DIR", 12, 1, "Direction", &[(0, "to GS"), (1, "from GS")]),
    field("FQC", 24, 5, "Quadwords in the GIF FIFO"),
];
const GIF_TAG0: &[Field] = &[
    field("NLOOP", 0, 15, "Loop count"),
    field("EOP", 15, 1, "End of packet"),
    field("TAG", 16, 16, "Tag bits 16-31"),
];
const GIF_TAG1: &[Field] = &[
    field("TAG", 0, 14, "Tag bits 32-45"),
    field("PRE", 14, 1, "PRIM field enabled"),
    field("PRIM", 15, 11, "PRIM register value"),
    named("FLG", 26, 2, "Data format", &[(0, "PACKED"), (1, "REGLIST"), (2, "IMAGE")]),
    field("NREG", 28, 4, "Register descriptors (0 = 16)"),
];
const GIF_CNT: &[Field] = &[
    field("LOOPCNT", 0, 15, "Loops left"),
    field("REGCNT", 16, 4, "Register descriptor being sent"),
    field("VUADDR", 20, 2, "VU memory address (PATH1)"),
];
const GIF: &[Register] = &[
    reg("GIF_CTRL", 0x1000_3000, WriteOnly, "Control", GIF_CTRL),
    reg("GIF_MODE", 0x1000_3010, WriteOnly, "Mode", GIF_MODE),
    reg("GIF_STAT", 0x1000_3020, ReadOnly, "Status", GIF_STAT),
    reg("GIF_TAG0", 0x1000_3040, ReadOnly, "Current GIF tag, bits 0-31 (while paused)", GIF_TAG0),
    reg("GIF_TAG1", 0x1000_3050, ReadOnly, "Current GIF tag, bits 32-63", GIF_TAG1),
    reg("GIF_TAG2", 0x1000_3060, ReadOnly, "Current GIF tag, bits 64-95 (REGS)", &[]),
    reg("GIF_TAG3", 0x1000_3070, ReadOnly, "Current GIF tag, bits 96-127 (REGS)", &[]),
    reg("GIF_CNT", 0x1000_3080, ReadOnly, "Transfer counts", GIF_CNT),
    reg("GIF_P3CNT", 0x1000_3090, ReadOnly, "PATH3 loops left when interrupted", &[]),
    reg("GIF_P3TAG", 0x1000_30a0, ReadOnly, "PATH3 tag when interrupted", GIF_TAG0),
];

// ------------------------------------------------------------------ VIF

const VIF_STAT: &[Field] = &[
    named(
        "VPS",
        0,
        2,
        "Status",
        &[
            (0, "idle"),
            (1, "waiting for data"),
            (2, "decoding a VIFcode"),
            (3, "transferring data"),
        ],
    ),
    field("VEW", 2, 1, "Waiting for the VU to end (E bit)"),
    field("VGW", 3, 1, "Waiting for the GIF (VIF1)"),
    field("MRK", 6, 1, "MARK detected"),
    field("DBF", 7, 1, "Double buffer (VIF1)"),
    field("VSS", 8, 1, "Stopped by STP"),
    field("VFS", 9, 1, "Stopped by force break"),
    field("VIS", 10, 1, "Stalled by an interrupt"),
    field("INT", 11, 1, "Interrupt bit seen"),
    field("ER0", 12, 1, "DMAtag mismatch"),
    field("ER1", 13, 1, "Invalid VIFcode"),
    named("FDR", 23, 1, "FIFO direction", &[(0, "memory to VIF"), (1, "VIF to memory")]),
    field("FQC", 24, 5, "Quadwords in the FIFO"),
];
const VIF_FBRST: &[Field] = &[
    field("RST", 0, 1, "Reset"),
    field("FBK", 1, 1, "Force break"),
    field("STP", 2, 1, "Stop after the current VIFcode"),
    field("STC", 3, 1, "Cancel the stall and clear its status"),
];
const VIF_ERR: &[Field] = &[
    field("MII", 0, 1, "Mask the interrupt-bit stall"),
    field("ME0", 1, 1, "Mask DMAtag mismatch errors"),
    field("ME1", 2, 1, "Mask invalid-VIFcode errors"),
];
const VIF_CYCLE: &[Field] = &[field("CL", 0, 8, "Cycle length"), field("WL", 8, 8, "Write length")];
const VIF_MODE: &[Field] =
    &[named("MOD", 0, 2, "Addition mode", &[(0, "none"), (1, "offset"), (2, "difference")])];
const VIF_10: &[Field] = &[field("VALUE", 0, 10, "Address (in quadwords)")];
const VIF_CODE: &[Field] = &[
    field("IMMEDIATE", 0, 16, "Immediate"),
    field("NUM", 16, 8, "NUM"),
    field("CMD", 24, 8, "Command"),
];

macro_rules! vif_common {
    ($n:literal, $base:expr) => {
        [
            reg(concat!("VIF", $n, "_STAT"), $base, ReadOnly, "Status", VIF_STAT),
            reg(
                concat!("VIF", $n, "_FBRST"),
                $base + 0x10,
                WriteOnly,
                "Reset and break",
                VIF_FBRST,
            ),
            reg(concat!("VIF", $n, "_ERR"), $base + 0x20, ReadWrite, "Error masks", VIF_ERR),
            reg(concat!("VIF", $n, "_MARK"), $base + 0x30, ReadWrite, "MARK value", T_16),
            reg(concat!("VIF", $n, "_CYCLE"), $base + 0x40, ReadOnly, "Write cycle", VIF_CYCLE),
            reg(concat!("VIF", $n, "_MODE"), $base + 0x50, ReadOnly, "Addition mode", VIF_MODE),
            reg(concat!("VIF", $n, "_NUM"), $base + 0x60, ReadOnly, "Data left to write", &[]),
            reg(concat!("VIF", $n, "_MASK"), $base + 0x70, ReadOnly, "Write mask", &[]),
            reg(concat!("VIF", $n, "_CODE"), $base + 0x80, ReadOnly, "Last VIFcode", VIF_CODE),
            reg(concat!("VIF", $n, "_ITOPS"), $base + 0x90, ReadOnly, "Next ITOP", VIF_10),
        ]
    };
}

/// A VIF's row and column fill registers, from its base + 0x100.
macro_rules! vif_fill {
    ($n:literal, $base:expr) => {
        [
            reg(concat!("VIF", $n, "_R0"), $base + 0x100, ReadOnly, "Row fill 0", &[]),
            reg(concat!("VIF", $n, "_R1"), $base + 0x110, ReadOnly, "Row fill 1", &[]),
            reg(concat!("VIF", $n, "_R2"), $base + 0x120, ReadOnly, "Row fill 2", &[]),
            reg(concat!("VIF", $n, "_R3"), $base + 0x130, ReadOnly, "Row fill 3", &[]),
            reg(concat!("VIF", $n, "_C0"), $base + 0x140, ReadOnly, "Column fill 0", &[]),
            reg(concat!("VIF", $n, "_C1"), $base + 0x150, ReadOnly, "Column fill 1", &[]),
            reg(concat!("VIF", $n, "_C2"), $base + 0x160, ReadOnly, "Column fill 2", &[]),
            reg(concat!("VIF", $n, "_C3"), $base + 0x170, ReadOnly, "Column fill 3", &[]),
        ]
    };
}

const VIF0: &[Register] = &{
    let [a, b, c, d, e, f, g, h, i, j] = vif_common!("0", 0x1000_3800);
    let [r0, r1, r2, r3, c0, c1, c2, c3] = vif_fill!("0", 0x1000_3800);
    [
        a,
        b,
        c,
        d,
        e,
        f,
        g,
        h,
        i,
        j,
        reg("VIF0_ITOP", 0x1000_38d0, ReadOnly, "ITOP", VIF_10),
        r0,
        r1,
        r2,
        r3,
        c0,
        c1,
        c2,
        c3,
    ]
};
const VIF1: &[Register] = &{
    let [a, b, c, d, e, f, g, h, i, j] = vif_common!("1", 0x1000_3c00);
    let [r0, r1, r2, r3, c0, c1, c2, c3] = vif_fill!("1", 0x1000_3c00);
    [
        a,
        b,
        c,
        d,
        e,
        f,
        g,
        h,
        i,
        j,
        reg("VIF1_BASE", 0x1000_3ca0, ReadOnly, "Double-buffer base", VIF_10),
        reg("VIF1_OFST", 0x1000_3cb0, ReadOnly, "Double-buffer offset", VIF_10),
        reg("VIF1_TOPS", 0x1000_3cc0, ReadOnly, "Next TOP", VIF_10),
        reg("VIF1_ITOP", 0x1000_3cd0, ReadOnly, "ITOP", VIF_10),
        reg("VIF1_TOP", 0x1000_3ce0, ReadOnly, "TOP", VIF_10),
        r0,
        r1,
        r2,
        r3,
        c0,
        c1,
        c2,
        c3,
    ]
};

const FIFOS: &[Register] = &[
    reg("VIF0_FIFO", 0x1000_4000, WriteOnly, "VIF0 FIFO (128-bit)", &[]),
    reg("VIF1_FIFO", 0x1000_5000, ReadWrite, "VIF1 FIFO (128-bit)", &[]),
    reg("GIF_FIFO", 0x1000_6000, WriteOnly, "GIF FIFO (128-bit)", &[]),
    reg("IPU_OUT_FIFO", 0x1000_7000, ReadOnly, "IPU output FIFO (128-bit)", &[]),
    reg("IPU_IN_FIFO", 0x1000_7010, WriteOnly, "IPU input FIFO (128-bit)", &[]),
];

// ------------------------------------------------------------------ DMAC

const CHCR: &[Field] = &[
    named("DIR", 0, 1, "Direction (VIF1, SIF2)", &[(0, "to memory"), (1, "from memory")]),
    named("MOD", 2, 2, "Mode", &[(0, "normal"), (1, "chain"), (2, "interleave")]),
    field("ASP", 4, 2, "Address stack pointer (CALLs pending)"),
    field("TTE", 6, 1, "Transfer the DMAtag"),
    field("TIE", 7, 1, "Interrupt on the tag's IRQ bit"),
    field("STR", 8, 1, "Start (busy)"),
    field("TAG", 16, 16, "Bits 16-31 of the last DMAtag"),
];
const DMA_ADDRESS: &[Field] =
    &[field("ADDR", 0, 31, "Address"), field("SPR", 31, 1, "Address is in the scratchpad")];
const QWC: &[Field] = &[field("QWC", 0, 16, "Quadwords left")];
const SADR: &[Field] = &[field("ADDR", 0, 14, "Scratchpad address")];

macro_rules! dma {
    ($n:literal, $name:literal, $base:expr) => {
        [
            reg(
                concat!("D", $n, "_CHCR"),
                $base,
                ReadWrite,
                concat!($name, " channel control"),
                CHCR,
            ),
            reg(
                concat!("D", $n, "_MADR"),
                $base + 0x10,
                ReadWrite,
                concat!($name, " memory address"),
                DMA_ADDRESS,
            ),
            reg(
                concat!("D", $n, "_QWC"),
                $base + 0x20,
                ReadWrite,
                concat!($name, " quadword count"),
                QWC,
            ),
        ]
    };
}
macro_rules! dma_tadr {
    ($n:literal, $name:literal, $base:expr) => {
        reg(
            concat!("D", $n, "_TADR"),
            $base + 0x30,
            ReadWrite,
            concat!($name, " tag address"),
            DMA_ADDRESS,
        )
    };
}
macro_rules! dma_asr {
    ($n:literal, $name:literal, $base:expr) => {
        [
            reg(
                concat!("D", $n, "_ASR0"),
                $base + 0x40,
                ReadWrite,
                concat!($name, " CALL return 0"),
                DMA_ADDRESS,
            ),
            reg(
                concat!("D", $n, "_ASR1"),
                $base + 0x50,
                ReadWrite,
                concat!($name, " CALL return 1"),
                DMA_ADDRESS,
            ),
        ]
    };
}
macro_rules! dma_sadr {
    ($n:literal, $name:literal, $base:expr) => {
        reg(
            concat!("D", $n, "_SADR"),
            $base + 0x80,
            ReadWrite,
            concat!($name, " scratchpad address"),
            SADR,
        )
    };
}

/// A channel with a tag address and a CALL stack (VIF0, VIF1, GIF).
macro_rules! chain_channel {
    ($n:literal, $name:literal, $base:expr) => {{
        let [c, m, q] = dma!($n, $name, $base);
        let [a0, a1] = dma_asr!($n, $name, $base);
        [c, m, q, dma_tadr!($n, $name, $base), a0, a1]
    }};
}

const DMA_VIF0: &[Register] = &chain_channel!("0", "VIF0", 0x1000_8000);
const DMA_VIF1: &[Register] = &chain_channel!("1", "VIF1", 0x1000_9000);
const DMA_GIF: &[Register] = &chain_channel!("2", "GIF", 0x1000_a000);
const DMA_IPU: &[Register] = &{
    let [c3, m3, q3] = dma!("3", "IPU_FROM", 0x1000_b000);
    let [c4, m4, q4] = dma!("4", "IPU_TO", 0x1000_b400);
    [c3, m3, q3, c4, m4, q4, dma_tadr!("4", "IPU_TO", 0x1000_b400)]
};
const DMA_SIF: &[Register] = &{
    let [c5, m5, q5] = dma!("5", "SIF0", 0x1000_c000);
    let [c6, m6, q6] = dma!("6", "SIF1", 0x1000_c400);
    let [c7, m7, q7] = dma!("7", "SIF2", 0x1000_c800);
    [c5, m5, q5, c6, m6, q6, dma_tadr!("6", "SIF1", 0x1000_c400), c7, m7, q7]
};
const DMA_SPR: &[Register] = &{
    let [c8, m8, q8] = dma!("8", "SPR_FROM", 0x1000_d000);
    let [c9, m9, q9] = dma!("9", "SPR_TO", 0x1000_d400);
    [
        c8,
        m8,
        q8,
        dma_sadr!("8", "SPR_FROM", 0x1000_d000),
        c9,
        m9,
        q9,
        dma_tadr!("9", "SPR_TO", 0x1000_d400),
        dma_sadr!("9", "SPR_TO", 0x1000_d400),
    ]
};

const D_CTRL: &[Field] = &[
    field("DMAE", 0, 1, "DMA enable"),
    field("RELE", 1, 1, "Cycle stealing"),
    named("MFD", 2, 2, "Memory FIFO drain channel", &[(0, "none"), (2, "VIF1"), (3, "GIF")]),
    named(
        "STS",
        4,
        2,
        "Stall source channel",
        &[(0, "none"), (1, "SIF0"), (2, "SPR_FROM"), (3, "IPU_FROM")],
    ),
    named("STD", 6, 2, "Stall drain channel", &[(0, "none"), (1, "VIF1"), (2, "GIF"), (3, "SIF1")]),
    named(
        "RCYC",
        8,
        3,
        "Release cycle",
        &[(0, "8"), (1, "16"), (2, "32"), (3, "64"), (4, "128"), (5, "256")],
    ),
];
const D_STAT: &[Field] = &[
    field("CIS", 0, 10, "Channel interrupt status (write 1 to clear)"),
    field("SIS", 13, 1, "DMA stall interrupt status"),
    field("MEIS", 14, 1, "MFIFO empty interrupt status"),
    field("BEIS", 15, 1, "Bus error interrupt status"),
    field("CIM", 16, 10, "Channel interrupt mask (write 1 to toggle)"),
    field("SIM", 29, 1, "DMA stall interrupt mask"),
    field("MEIM", 30, 1, "MFIFO empty interrupt mask"),
];
const D_PCR: &[Field] = &[
    field("CPC", 0, 10, "COP0 control by channel"),
    field("CDE", 16, 10, "Channel DMA enable (with PCE)"),
    field("PCE", 31, 1, "Priority control enable"),
];
const D_SQWC: &[Field] =
    &[field("SQWC", 0, 8, "Skip quadword count"), field("TQWC", 16, 8, "Transfer quadword count")];
const D_RBSR: &[Field] = &[field("RMSK", 4, 27, "Ring buffer size mask")];
const D_RBOR: &[Field] = &[field("ADDR", 0, 31, "Ring buffer address")];
const D_STADR: &[Field] = &[field("ADDR", 0, 31, "Stall address")];
const DMAC: &[Register] = &[
    reg("D_CTRL", 0x1000_e000, ReadWrite, "DMAC control", D_CTRL),
    reg("D_STAT", 0x1000_e010, ReadWrite, "DMAC interrupt status and masks", D_STAT),
    reg("D_PCR", 0x1000_e020, ReadWrite, "Priority control", D_PCR),
    reg("D_SQWC", 0x1000_e030, ReadWrite, "Interleave skip and transfer sizes", D_SQWC),
    reg("D_RBSR", 0x1000_e040, ReadWrite, "MFIFO ring buffer size", D_RBSR),
    reg("D_RBOR", 0x1000_e050, ReadWrite, "MFIFO ring buffer address", D_RBOR),
    reg("D_STADR", 0x1000_e060, ReadWrite, "Stall address", D_STADR),
];

// ------------------------------------------------------------------ INTC, SIO, SIF, memory controller

/// INTC interrupt causes, by bit.
const INTC_BITS: &[Field] = &[
    field("GS", 0, 1, "GS"),
    field("SBUS", 1, 1, "SBUS (IOP)"),
    field("VBON", 2, 1, "V-blank start"),
    field("VBOF", 3, 1, "V-blank end"),
    field("VIF0", 4, 1, "VIF0"),
    field("VIF1", 5, 1, "VIF1"),
    field("VU0", 6, 1, "VU0"),
    field("VU1", 7, 1, "VU1"),
    field("IPU", 8, 1, "IPU"),
    field("TIM0", 9, 1, "Timer 0"),
    field("TIM1", 10, 1, "Timer 1"),
    field("TIM2", 11, 1, "Timer 2"),
    field("TIM3", 12, 1, "Timer 3"),
    field("SFIFO", 13, 1, "SFIFO"),
    field("VU0WD", 14, 1, "VU0 watchdog"),
];
const INTC: &[Register] = &[
    reg("INTC_STAT", 0x1000_f000, ReadWrite, "Interrupt status (write 1 to clear)", INTC_BITS),
    reg("INTC_MASK", 0x1000_f010, ReadWrite, "Interrupt mask (write 1 to toggle)", INTC_BITS),
];
const SIO: &[Register] = &[
    reg("SIO_LCR", 0x1000_f100, ReadWrite, "Serial line control", &[]),
    reg("SIO_LSR", 0x1000_f110, ReadWrite, "Serial line status", &[]),
    reg("SIO_IER", 0x1000_f120, ReadWrite, "Serial interrupt enable", &[]),
    reg("SIO_ISR", 0x1000_f130, ReadWrite, "Serial interrupt status", &[]),
    reg("SIO_FCR", 0x1000_f140, ReadWrite, "Serial FIFO control", &[]),
    reg("SIO_BGR", 0x1000_f150, ReadWrite, "Serial baud rate", &[]),
    reg("SIO_TXFIFO", 0x1000_f180, WriteOnly, "Serial transmit (the kernel's debug output)", &[]),
    reg("SIO_RXFIFO", 0x1000_f1c0, ReadOnly, "Serial receive", &[]),
];
const SIF: &[Register] = &[
    reg("SIF_MSCOM", 0x1000_f200, ReadWrite, "EE to IOP command address", &[]),
    reg("SIF_SMCOM", 0x1000_f210, ReadOnly, "IOP to EE command address", &[]),
    reg("SIF_MSFLAG", 0x1000_f220, ReadWrite, "EE to IOP flags (write sets)", &[]),
    reg("SIF_SMFLAG", 0x1000_f230, ReadWrite, "IOP to EE flags (write clears)", &[]),
    reg("SIF_BD6", 0x1000_f240, ReadWrite, "SBUS control", &[]),
    reg("SIF_F250", 0x1000_f250, ReadWrite, "SBUS", &[]),
    reg("SIF_F260", 0x1000_f260, ReadWrite, "SBUS", &[]),
    reg("SBUS_F300", 0x1000_f300, ReadWrite, "SBUS (IOP-side interface)", &[]),
    reg("SBUS_F380", 0x1000_f380, ReadWrite, "SBUS", &[]),
];
const MCH: &[Register] = &[
    reg(
        "MCH_RICM",
        0x1000_f430,
        ReadWrite,
        "RDRAM controller command (the BIOS's memory setup)",
        &[],
    ),
    reg("MCH_DRD", 0x1000_f440, ReadWrite, "RDRAM controller data", &[]),
    reg(
        "D_ENABLER",
        0x1000_f520,
        ReadOnly,
        "DMA suspend status",
        &[field("CPND", 16, 1, "All channels held")],
    ),
    reg(
        "D_ENABLEW",
        0x1000_f590,
        WriteOnly,
        "DMA suspend (bit 16 holds all channels)",
        &[field("CPND", 16, 1, "Hold all channels")],
    ),
];

// ------------------------------------------------------------------ GS privileged registers

/// The pixel formats a display buffer can have.
const PSM: &[(u64, &str)] =
    &[(0x00, "PSMCT32"), (0x01, "PSMCT24"), (0x02, "PSMCT16"), (0x0a, "PSMCT16S")];
const PMODE: &[Field] = &[
    field("EN1", 0, 1, "Read circuit 1 on"),
    field("EN2", 1, 1, "Read circuit 2 on"),
    field("CRTMD", 2, 3, "CRT output switching (always 1)"),
    named("MMOD", 5, 1, "Alpha value", &[(0, "circuit 1's pixels"), (1, "ALP")]),
    named("AMOD", 6, 1, "Alpha output", &[(0, "circuit 1"), (1, "circuit 2")]),
    named("SLBG", 7, 1, "Blend circuit 2 with", &[(0, "circuit 2"), (1, "the background colour")]),
    field("ALP", 8, 8, "Fixed alpha"),
];
const SMODE1: &[Field] = &[
    field("RC", 0, 3, "PLL reference divider"),
    field("LC", 3, 7, "PLL loop divider"),
    field("T1248", 10, 2, "PLL output divider"),
    field("SLCK", 12, 1, ""),
    named("CMOD", 13, 2, "Display mode", &[(0, "VESA/DTV"), (2, "NTSC"), (3, "PAL")]),
    field("EX", 15, 1, ""),
    field("PRST", 16, 1, "PLL reset"),
    field("SINT", 17, 1, "PLL on"),
    field("XPCK", 18, 1, ""),
    field("PCK2", 19, 2, ""),
    field("SPML", 21, 4, "Pixel clock divider"),
    named("GCONT", 25, 1, "Output", &[(0, "RGB"), (1, "YCrCb")]),
    field("PHS", 26, 1, "H-sync output"),
    field("PVS", 27, 1, "V-sync output"),
    field("PEHS", 28, 1, ""),
    field("PEVS", 29, 1, ""),
    field("CLKSEL", 30, 2, ""),
    field("NVCK", 32, 1, ""),
    field("SLCK2", 33, 1, ""),
    field("VCKSEL", 34, 2, ""),
    field("VHP", 36, 1, "Progressive (no interlace)"),
];
const SMODE2: &[Field] = &[
    named("INT", 0, 1, "Scan", &[(0, "non-interlaced"), (1, "interlaced")]),
    named("FFMD", 1, 1, "Interlace", &[(0, "field mode"), (1, "frame mode")]),
    named("DPMS", 2, 2, "VESA power", &[(0, "on"), (1, "standby"), (2, "suspend"), (3, "off")]),
];
const SYNCV: &[Field] = &[
    field("VFP", 0, 10, "Front porch (half lines)"),
    field("VFPE", 10, 10, "Front porch end"),
    field("VBP", 20, 12, "Back porch"),
    field("VBPE", 32, 10, "Back porch end"),
    field("VDP", 42, 11, "Display lines"),
    field("VS", 53, 11, "V-sync lines"),
];
const DISPFB: &[Field] = &[
    field("FBP", 0, 9, "Frame buffer base (in 2048-word units)"),
    field("FBW", 9, 6, "Frame buffer width (in 64-pixel units)"),
    named("PSM", 15, 5, "Pixel format", PSM),
    field("DBX", 32, 11, "Upper-left X in the buffer"),
    field("DBY", 43, 11, "Upper-left Y in the buffer"),
];
const DISPLAY: &[Field] = &[
    field("DX", 0, 12, "X on screen (VCK units)"),
    field("DY", 12, 11, "Y on screen (raster lines)"),
    field("MAGH", 23, 4, "Horizontal magnification - 1"),
    field("MAGV", 27, 2, "Vertical magnification - 1"),
    field("DW", 32, 12, "Width - 1 (VCK units)"),
    field("DH", 44, 11, "Height - 1 (pixels)"),
];
const EXTBUF: &[Field] = &[
    field("EXBP", 0, 14, "Buffer base"),
    field("EXBW", 14, 6, "Buffer width"),
    field("FBIN", 20, 2, "Input"),
    field("WFFMD", 22, 1, "Interlace mode"),
    field("EMODA", 23, 2, "Alpha"),
    field("EMODC", 25, 2, "Colour"),
    field("WDX", 32, 11, "Upper-left X"),
    field("WDY", 43, 11, "Upper-left Y"),
];
const EXTDATA: &[Field] = &[
    field("SX", 0, 12, "X on screen"),
    field("SY", 12, 11, "Y on screen"),
    field("SMPH", 23, 4, "Horizontal sampling"),
    field("SMPV", 27, 2, "Vertical sampling"),
    field("WW", 32, 12, "Width - 1"),
    field("WH", 44, 11, "Height - 1"),
];
const BGCOLOR: &[Field] =
    &[field("R", 0, 8, "Red"), field("G", 8, 8, "Green"), field("B", 16, 8, "Blue")];
const CSR: &[Field] = &[
    field("SIGNAL", 0, 1, "SIGNAL event (write 1 to clear)"),
    field("FINISH", 1, 1, "FINISH event (write 1 to clear)"),
    field("HSINT", 2, 1, "H-sync interrupt (write 1 to clear)"),
    field("VSINT", 3, 1, "V-sync interrupt (write 1 to clear)"),
    field("EDWINT", 4, 1, "Rectangular-area write end (write 1 to clear)"),
    field("FLUSH", 8, 1, "Flush the drawing pipeline (write)"),
    field("RESET", 9, 1, "Reset the GS (write)"),
    field("NFIELD", 12, 1, "V-sync since the last FLUSH"),
    named("FIELD", 13, 1, "Field being displayed", &[(0, "even"), (1, "odd")]),
    named("FIFO", 14, 2, "Host FIFO", &[(0, "neither"), (1, "empty"), (2, "almost full")]),
    field("REV", 16, 8, "GS revision"),
    field("ID", 24, 8, "GS id"),
];
const IMR: &[Field] = &[
    field("SIGMSK", 8, 1, "Mask SIGNAL interrupts"),
    field("FINISHMSK", 9, 1, "Mask FINISH interrupts"),
    field("HSMSK", 10, 1, "Mask H-sync interrupts"),
    field("VSMSK", 11, 1, "Mask V-sync interrupts"),
    field("EDWMSK", 12, 1, "Mask rectangular-area write end interrupts"),
];
const BUSDIR: &[Field] =
    &[named("DIR", 0, 1, "Host bus direction", &[(0, "host to GS"), (1, "GS to host")])];
const SIGLBLID: &[Field] =
    &[field("SIGID", 0, 32, "SIGNAL id"), field("LBLID", 32, 32, "LABEL id")];
const GS_PRIV_DISPLAY: &[Register] = &[
    reg64("GS_PMODE", 0x1200_0000, WriteOnly, "PCRTC mode", PMODE),
    reg64("GS_SMODE1", 0x1200_0010, WriteOnly, "Sync mode 1 (video clock)", SMODE1),
    reg64("GS_SMODE2", 0x1200_0020, WriteOnly, "Sync mode 2", SMODE2),
    reg64("GS_SRFSH", 0x1200_0030, WriteOnly, "DRAM refresh", &[]),
    reg64("GS_SYNCH1", 0x1200_0040, WriteOnly, "Horizontal sync 1", &[]),
    reg64("GS_SYNCH2", 0x1200_0050, WriteOnly, "Horizontal sync 2", &[]),
    reg64("GS_SYNCV", 0x1200_0060, WriteOnly, "Vertical sync", SYNCV),
    reg64("GS_DISPFB1", 0x1200_0070, WriteOnly, "Display buffer of circuit 1", DISPFB),
    reg64("GS_DISPLAY1", 0x1200_0080, WriteOnly, "Display area of circuit 1", DISPLAY),
    reg64("GS_DISPFB2", 0x1200_0090, WriteOnly, "Display buffer of circuit 2", DISPFB),
    reg64("GS_DISPLAY2", 0x1200_00a0, WriteOnly, "Display area of circuit 2", DISPLAY),
    reg64("GS_EXTBUF", 0x1200_00b0, WriteOnly, "Feedback write buffer", EXTBUF),
    reg64("GS_EXTDATA", 0x1200_00c0, WriteOnly, "Feedback write area", EXTDATA),
    reg64(
        "GS_EXTWRITE",
        0x1200_00d0,
        WriteOnly,
        "Feedback write on",
        &[field("WRITE", 0, 1, "Write")],
    ),
    reg64("GS_BGCOLOR", 0x1200_00e0, WriteOnly, "Background colour", BGCOLOR),
];
const GS_PRIV_CONTROL: &[Register] = &[
    reg64("GS_CSR", 0x1200_1000, ReadWrite, "Status and control", CSR),
    reg64("GS_IMR", 0x1200_1010, ReadWrite, "Interrupt mask", IMR),
    reg64("GS_BUSDIR", 0x1200_1040, WriteOnly, "Host bus direction", BUSDIR),
    reg64("GS_SIGLBLID", 0x1200_1080, ReadWrite, "SIGNAL and LABEL ids", SIGLBLID),
];

/// The EE's hardware blocks, by address.
pub const EE_BLOCKS: &[Block] = &[
    Block {
        id: "timer01",
        name: "Timers 0-1",
        start: 0x1000_0000,
        length: 0x1000,
        description: "EE timers 0 and 1 (with hold registers)",
        registers: TIMERS_01,
    },
    Block {
        id: "timer23",
        name: "Timers 2-3",
        start: 0x1000_1000,
        length: 0x1000,
        description: "EE timers 2 and 3",
        registers: TIMERS_23,
    },
    Block {
        id: "ipu",
        name: "IPU",
        start: 0x1000_2000,
        length: 0x1000,
        description: "Image processing unit (MPEG decoder)",
        registers: IPU,
    },
    Block {
        id: "gif",
        name: "GIF",
        start: 0x1000_3000,
        length: 0x800,
        description: "GS interface",
        registers: GIF,
    },
    Block {
        id: "vif0",
        name: "VIF0",
        start: 0x1000_3800,
        length: 0x400,
        description: "VU0 interface",
        registers: VIF0,
    },
    Block {
        id: "vif1",
        name: "VIF1",
        start: 0x1000_3c00,
        length: 0x400,
        description: "VU1 interface",
        registers: VIF1,
    },
    Block {
        id: "fifos",
        name: "FIFOs",
        start: 0x1000_4000,
        length: 0x4000,
        description: "VIF, GIF and IPU FIFOs",
        registers: FIFOS,
    },
    Block {
        id: "dma-vif0",
        name: "DMA VIF0",
        start: 0x1000_8000,
        length: 0x1000,
        description: "DMA channel 0 (to VIF0)",
        registers: DMA_VIF0,
    },
    Block {
        id: "dma-vif1",
        name: "DMA VIF1",
        start: 0x1000_9000,
        length: 0x1000,
        description: "DMA channel 1 (VIF1)",
        registers: DMA_VIF1,
    },
    Block {
        id: "dma-gif",
        name: "DMA GIF",
        start: 0x1000_a000,
        length: 0x1000,
        description: "DMA channel 2 (to GIF)",
        registers: DMA_GIF,
    },
    Block {
        id: "dma-ipu",
        name: "DMA IPU",
        start: 0x1000_b000,
        length: 0x1000,
        description: "DMA channels 3 and 4 (from and to the IPU)",
        registers: DMA_IPU,
    },
    Block {
        id: "dma-sif",
        name: "DMA SIF",
        start: 0x1000_c000,
        length: 0x1000,
        description: "DMA channels 5 to 7 (SIF0, SIF1, SIF2)",
        registers: DMA_SIF,
    },
    Block {
        id: "dma-spr",
        name: "DMA SPR",
        start: 0x1000_d000,
        length: 0x1000,
        description: "DMA channels 8 and 9 (from and to the scratchpad)",
        registers: DMA_SPR,
    },
    Block {
        id: "dmac",
        name: "DMAC",
        start: 0x1000_e000,
        length: 0x1000,
        description: "DMA controller",
        registers: DMAC,
    },
    Block {
        id: "intc",
        name: "INTC",
        start: 0x1000_f000,
        length: 0x100,
        description: "Interrupt controller",
        registers: INTC,
    },
    Block {
        id: "sio",
        name: "SIO",
        start: 0x1000_f100,
        length: 0x100,
        description: "Serial port (debug output)",
        registers: SIO,
    },
    Block {
        id: "sif",
        name: "SIF",
        start: 0x1000_f200,
        length: 0x200,
        description: "Subsystem interface (SBUS to the IOP)",
        registers: SIF,
    },
    Block {
        id: "mch",
        name: "Memory controller",
        start: 0x1000_f400,
        length: 0x200,
        description: "RDRAM controller and DMA suspend",
        registers: MCH,
    },
    Block {
        id: "gs-display",
        name: "GS display",
        start: 0x1200_0000,
        length: 0x1000,
        description: "GS privileged registers: display",
        registers: GS_PRIV_DISPLAY,
    },
    Block {
        id: "gs-control",
        name: "GS control",
        start: 0x1200_1000,
        length: 0x1000,
        description: "GS privileged registers: status and control",
        registers: GS_PRIV_CONTROL,
    },
];

// ------------------------------------------------------------------ IOP

const fn reg8(
    name: &'static str,
    address: u32,
    access: Access,
    description: &'static str,
) -> Register {
    Register { name, address, bits: 8, access, description, fields: &[] }
}

const fn reg16(
    name: &'static str,
    address: u32,
    access: Access,
    description: &'static str,
    fields: &'static [Field],
) -> Register {
    Register { name, address, bits: 16, access, description, fields }
}

const IOP_SIF: &[Register] = &[
    reg("SIF_MSCOM_IOP", 0x1d00_0000, ReadOnly, "EE to IOP command address", &[]),
    reg("SIF_SMCOM_IOP", 0x1d00_0010, ReadWrite, "IOP to EE command address", &[]),
    reg("SIF_MSFLAG_IOP", 0x1d00_0020, ReadWrite, "EE to IOP flags (write clears)", &[]),
    reg("SIF_SMFLAG_IOP", 0x1d00_0030, ReadWrite, "IOP to EE flags (write sets)", &[]),
    reg("SIF_CTRL", 0x1d00_0040, ReadWrite, "SBUS control", &[]),
    reg("SIF_BD6_IOP", 0x1d00_0060, ReadWrite, "SBUS", &[]),
];

const CDVD: &[Register] = &[
    reg8("CDVD_NCMD", 0x1f40_2004, ReadWrite, "N command (write) / last N command"),
    reg8("CDVD_NREADY", 0x1f40_2005, ReadWrite, "N command ready (read) / N parameter (write)"),
    reg8("CDVD_ERROR", 0x1f40_2006, ReadOnly, "Error (a read clears it)"),
    reg8("CDVD_BREAK", 0x1f40_2007, WriteOnly, "Break the N command"),
    reg8("CDVD_INTR_STAT", 0x1f40_2008, ReadWrite, "Interrupt status (write 1 to clear)"),
    reg8("CDVD_STATUS", 0x1f40_200a, ReadOnly, "Drive status"),
    reg8("CDVD_STATUS_STICKY", 0x1f40_200b, ReadOnly, "Drive status, sticky bits"),
    reg8("CDVD_DISC_TYPE", 0x1f40_200f, ReadOnly, "Disc type"),
    reg8("CDVD_SPEED", 0x1f40_2013, ReadOnly, "Spindle speed"),
    reg8("CDVD_SCMD", 0x1f40_2016, ReadWrite, "S command (MechaCon)"),
    reg8("CDVD_SREADY", 0x1f40_2017, ReadWrite, "S command ready (read) / S parameter (write)"),
    reg8("CDVD_SDATAOUT", 0x1f40_2018, ReadOnly, "S command result (a read pops a byte)"),
    reg8("CDVD_KEY_VALID", 0x1f40_2038, ReadOnly, "Disc key valid"),
    reg8("CDVD_KEY_XOR", 0x1f40_2039, ReadOnly, "Disc key XOR"),
    reg8("CDVD_DEC_SET", 0x1f40_203a, ReadWrite, "Decryption setting"),
];

const SSBUS_1: &[Register] = &[
    reg("SSBUS_SPD_ADDR", 0x1f80_1000, ReadWrite, "DEV9 (SPEED) address", &[]),
    reg("SSBUS_PIO_ADDR", 0x1f80_1004, ReadWrite, "PIO address", &[]),
    reg("SSBUS_SPD_DELAY", 0x1f80_1008, ReadWrite, "DEV9 (SPEED) delay", &[]),
    reg("SSBUS_DEV1_DELAY", 0x1f80_100c, ReadWrite, "DEV1 (boot ROM) delay", &[]),
    reg("SSBUS_ROM_DELAY", 0x1f80_1010, ReadWrite, "ROM delay", &[]),
    reg("SSBUS_SPU_DELAY", 0x1f80_1014, ReadWrite, "SPU2 delay", &[]),
    reg("SSBUS_DEV5_DELAY", 0x1f80_1018, ReadWrite, "DEV5 delay", &[]),
    reg("SSBUS_PIO_DELAY", 0x1f80_101c, ReadWrite, "PIO delay", &[]),
    reg("SSBUS_COM_DELAY", 0x1f80_1020, ReadWrite, "Common delay", &[]),
];

const IOP_MEMCTL: &[Register] =
    &[reg("RAM_SIZE", 0x1f80_1060, ReadWrite, "RAM size and mirroring", &[])];

/// IOP INTC interrupt sources, by bit.
const IOP_INTC_BITS: &[Field] = &[
    field("VBLANK", 0, 1, "V-blank start"),
    field("SBUS", 1, 1, "SBUS (EE)"),
    field("CDVD", 2, 1, "CDVD"),
    field("DMA", 3, 1, "DMA"),
    field("TIM0", 4, 1, "Timer 0"),
    field("TIM1", 5, 1, "Timer 1"),
    field("TIM2", 6, 1, "Timer 2"),
    field("SIO0", 7, 1, "SIO0"),
    field("SIO1", 8, 1, "SIO1"),
    field("SPU2", 9, 1, "SPU2"),
    field("PIO", 10, 1, "PIO"),
    field("EVBLANK", 11, 1, "V-blank end"),
    field("DVD", 12, 1, "DVD"),
    field("DEV9", 13, 1, "DEV9 (PCMCIA)"),
    field("TIM3", 14, 1, "Timer 3"),
    field("TIM4", 15, 1, "Timer 4"),
    field("TIM5", 16, 1, "Timer 5"),
    field("SIO2", 17, 1, "SIO2"),
    field("USB", 22, 1, "USB"),
    field("ILINK", 23, 1, "i.LINK"),
];
const IOP_INTC: &[Register] = &[
    reg(
        "I_STAT",
        0x1f80_1070,
        ReadWrite,
        "Interrupt status (write 0 to acknowledge)",
        IOP_INTC_BITS,
    ),
    reg("I_MASK", 0x1f80_1074, ReadWrite, "Interrupt mask", IOP_INTC_BITS),
    reg(
        "I_CTRL",
        0x1f80_1078,
        ReadWrite,
        "Global enable (a read clears it)",
        &[field("ENABLE", 0, 1, "Interrupts enabled")],
    ),
];

const IOP_CHCR: &[Field] = &[
    named("DIR", 0, 1, "Direction", &[(0, "to RAM"), (1, "from RAM")]),
    named("STEP", 1, 1, "Address step", &[(0, "forward"), (1, "backward")]),
    field("CHOP", 8, 1, "Chopping"),
    named(
        "SYNC",
        9,
        2,
        "Sync mode",
        &[(0, "burst"), (1, "slice"), (2, "linked list"), (3, "chain")],
    ),
    field("DWS", 16, 3, "Chop DMA window size (2^n words)"),
    field("CWS", 20, 3, "Chop CPU window size (2^n cycles)"),
    field("START", 24, 1, "Start (busy)"),
    field("TRIG", 28, 1, "Manual trigger"),
];
const IOP_BCR: &[Field] =
    &[field("BS", 0, 16, "Block size (words)"), field("BA", 16, 16, "Block count")];
const IOP_ADDR: &[Field] = &[field("ADDR", 0, 24, "Address")];
const DICR: &[Field] = &[
    field("FORCE", 15, 1, "Force the interrupt"),
    field("ENABLE", 16, 7, "Channel interrupt enable"),
    field("MASTER_ENABLE", 23, 1, "Master interrupt enable"),
    field("FLAGS", 24, 7, "Channel interrupt flags (write 1 to clear)"),
    field("MASTER", 31, 1, "Interrupt pending"),
];

macro_rules! iop_dma {
    ($n:literal, $name:literal, $base:expr) => {
        [
            reg(
                concat!("IOP_D", $n, "_MADR"),
                $base,
                ReadWrite,
                concat!($name, " memory address"),
                IOP_ADDR,
            ),
            reg(
                concat!("IOP_D", $n, "_BCR"),
                $base + 4,
                ReadWrite,
                concat!($name, " block control"),
                IOP_BCR,
            ),
            reg(
                concat!("IOP_D", $n, "_CHCR"),
                $base + 8,
                ReadWrite,
                concat!($name, " channel control"),
                IOP_CHCR,
            ),
            reg(
                concat!("IOP_D", $n, "_TADR"),
                $base + 0xc,
                ReadWrite,
                concat!($name, " tag address"),
                IOP_ADDR,
            ),
        ]
    };
}

const IOP_DMA_0: &[Register] = &{
    let [a0, b0, c0, d0] = iop_dma!("0", "MDEC_IN", 0x1f80_1080);
    let [a1, b1, c1, d1] = iop_dma!("1", "MDEC_OUT", 0x1f80_1090);
    let [a2, b2, c2, d2] = iop_dma!("2", "SIF2", 0x1f80_10a0);
    let [a3, b3, c3, d3] = iop_dma!("3", "CDVD", 0x1f80_10b0);
    let [a4, b4, c4, d4] = iop_dma!("4", "SPU2 core 0", 0x1f80_10c0);
    let [a5, b5, c5, d5] = iop_dma!("5", "PIO", 0x1f80_10d0);
    let [a6, b6, c6, d6] = iop_dma!("6", "OTC", 0x1f80_10e0);
    [
        a0,
        b0,
        c0,
        d0,
        a1,
        b1,
        c1,
        d1,
        a2,
        b2,
        c2,
        d2,
        a3,
        b3,
        c3,
        d3,
        a4,
        b4,
        c4,
        d4,
        a5,
        b5,
        c5,
        d5,
        a6,
        b6,
        c6,
        d6,
        reg("IOP_DPCR", 0x1f80_10f0, ReadWrite, "Channel priority and enable (channels 0-6)", &[]),
        reg("IOP_DICR", 0x1f80_10f4, ReadWrite, "DMA interrupts (channels 0-6)", DICR),
    ]
};
const IOP_DMA_1: &[Register] = &{
    let [a7, b7, c7, d7] = iop_dma!("7", "SPU2 core 1", 0x1f80_1500);
    let [a8, b8, c8, d8] = iop_dma!("8", "DEV9", 0x1f80_1510);
    let [a9, b9, c9, d9] = iop_dma!("9", "SIF0", 0x1f80_1520);
    let [a10, b10, c10, d10] = iop_dma!("10", "SIF1", 0x1f80_1530);
    let [a11, b11, c11, d11] = iop_dma!("11", "SIO2 in", 0x1f80_1540);
    let [a12, b12, c12, d12] = iop_dma!("12", "SIO2 out", 0x1f80_1550);
    let [a13, b13, c13, d13] = iop_dma!("13", "channel 13", 0x1f80_1560);
    [
        a7,
        b7,
        c7,
        d7,
        a8,
        b8,
        c8,
        d8,
        a9,
        b9,
        c9,
        d9,
        a10,
        b10,
        c10,
        d10,
        a11,
        b11,
        c11,
        d11,
        a12,
        b12,
        c12,
        d12,
        a13,
        b13,
        c13,
        d13,
        reg(
            "IOP_DPCR2",
            0x1f80_1570,
            ReadWrite,
            "Channel priority and enable (channels 7-13)",
            &[],
        ),
        reg("IOP_DICR2", 0x1f80_1574, ReadWrite, "DMA interrupts (channels 7-13)", DICR),
        reg(
            "IOP_DMACEN",
            0x1f80_1578,
            ReadWrite,
            "DMA enable",
            &[field("ENABLE", 0, 1, "DMA enabled")],
        ),
        reg("IOP_DMACINTEN", 0x1f80_157c, ReadWrite, "DMA interrupt enable", &[]),
    ]
};

const IOP_T_MODE: &[Field] = &[
    field("GATE", 0, 1, "Gate enable"),
    field("GATM", 1, 2, "Gate mode"),
    field("ZRET", 3, 1, "Reset the count at the target"),
    field("CMPE", 4, 1, "Interrupt at the target"),
    field("OVFE", 5, 1, "Interrupt on overflow"),
    named("REPEAT", 6, 1, "Interrupt", &[(0, "once"), (1, "repeatedly")]),
    named("TOGGLE", 7, 1, "Interrupt signal", &[(0, "pulse"), (1, "toggle")]),
    field("EXTCLK", 8, 1, "External clock (pixel clock / H-blank)"),
    field("PRESCALE8", 9, 1, "Divide by 8 (timer 2)"),
    named("IRQ", 10, 1, "Interrupt request (active low)", &[(0, "requested"), (1, "none")]),
    field("EQUF", 11, 1, "Target reached (a read clears it)"),
    field("OVFF", 12, 1, "Overflow reached (a read clears it)"),
    named(
        "PRESCALE",
        13,
        2,
        "Prescaler (timers 4-5)",
        &[(0, "1"), (1, "8"), (2, "16"), (3, "256")],
    ),
];

macro_rules! iop_timer {
    ($n:literal, $base:expr) => {
        [
            reg(concat!("IOP_T", $n, "_COUNT"), $base, ReadWrite, "Count", &[]),
            reg(
                concat!("IOP_T", $n, "_MODE"),
                $base + 4,
                ReadWrite,
                "Mode (a read clears the flags)",
                IOP_T_MODE,
            ),
            reg(concat!("IOP_T", $n, "_TARGET"), $base + 8, ReadWrite, "Target", &[]),
        ]
    };
}

const IOP_TIMERS_0: &[Register] = &{
    let [a, b, c] = iop_timer!("0", 0x1f80_1100);
    let [d, e, f] = iop_timer!("1", 0x1f80_1110);
    let [g, h, i] = iop_timer!("2", 0x1f80_1120);
    [a, b, c, d, e, f, g, h, i]
};
const SSBUS_2: &[Register] = &[
    reg("SSBUS_DEV1_ADDR", 0x1f80_1400, ReadWrite, "DEV1 (boot ROM) address", &[]),
    reg("SSBUS_SPU_ADDR", 0x1f80_1404, ReadWrite, "SPU2 address", &[]),
    reg("SSBUS_DEV5_ADDR", 0x1f80_1408, ReadWrite, "DEV5 address", &[]),
    reg("SSBUS_SPU1_ADDR", 0x1f80_140c, ReadWrite, "SPU2 core 1 address", &[]),
    reg("SSBUS_DEV9_ADDR3", 0x1f80_1410, ReadWrite, "DEV9 address 3", &[]),
    reg("SSBUS_SPU1_DELAY", 0x1f80_1414, ReadWrite, "SPU2 core 1 delay", &[]),
    reg("SSBUS_DEV9_DELAY2", 0x1f80_1418, ReadWrite, "DEV9 delay 2", &[]),
    reg("SSBUS_DEV9_DELAY3", 0x1f80_141c, ReadWrite, "DEV9 delay 3", &[]),
    reg("SSBUS_DEV9_DELAY1", 0x1f80_1420, ReadWrite, "DEV9 delay 1", &[]),
    reg(
        "ICFG",
        0x1f80_1450,
        ReadWrite,
        "IOP configuration",
        &[named("PS1", 3, 1, "Mode", &[(0, "PS2"), (1, "PS1")])],
    ),
];
const IOP_TIMERS_1: &[Register] = &{
    let [a, b, c] = iop_timer!("3", 0x1f80_1480);
    let [d, e, f] = iop_timer!("4", 0x1f80_1490);
    let [g, h, i] = iop_timer!("5", 0x1f80_14a0);
    [a, b, c, d, e, f, g, h, i]
};

const SEND3: &[Field] = &[
    field("PORT", 0, 2, "Port"),
    field("TX", 8, 9, "Bytes sent"),
    field("RX", 18, 9, "Bytes received"),
];
macro_rules! send3 {
    ($($n:literal),*) => {
        [$(reg(concat!("SIO2_SEND3_", $n), 0x1f80_8200 + 4 * $n, ReadWrite, "Command port and lengths", SEND3)),*]
    };
}
const SIO2: &[Register] = &{
    let s = send3!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    [
        s[0],
        s[1],
        s[2],
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
        s[8],
        s[9],
        s[10],
        s[11],
        s[12],
        s[13],
        s[14],
        s[15],
        reg("SIO2_SEND1_0", 0x1f80_8240, ReadWrite, "Port 0 control 1", &[]),
        reg("SIO2_SEND2_0", 0x1f80_8244, ReadWrite, "Port 0 control 2", &[]),
        reg("SIO2_SEND1_1", 0x1f80_8248, ReadWrite, "Port 1 control 1", &[]),
        reg("SIO2_SEND2_1", 0x1f80_824c, ReadWrite, "Port 1 control 2", &[]),
        reg("SIO2_SEND1_2", 0x1f80_8250, ReadWrite, "Port 2 control 1", &[]),
        reg("SIO2_SEND2_2", 0x1f80_8254, ReadWrite, "Port 2 control 2", &[]),
        reg("SIO2_SEND1_3", 0x1f80_8258, ReadWrite, "Port 3 control 1", &[]),
        reg("SIO2_SEND2_3", 0x1f80_825c, ReadWrite, "Port 3 control 2", &[]),
        reg("SIO2_DATAIN", 0x1f80_8260, WriteOnly, "Data to the devices", &[]),
        reg("SIO2_FIFO", 0x1f80_8264, ReadOnly, "Data from the devices (a read pops a byte)", &[]),
        reg(
            "SIO2_CTRL",
            0x1f80_8268,
            ReadWrite,
            "Control",
            &[field("START", 0, 1, "Start the queue")],
        ),
        reg("SIO2_CMD_STAT", 0x1f80_826c, ReadOnly, "Command status", &[]),
        reg("SIO2_PORT_STAT", 0x1f80_8270, ReadOnly, "Port status", &[]),
        reg("SIO2_FIFO_STAT", 0x1f80_8274, ReadOnly, "FIFO status", &[]),
        reg("SIO2_FIFO_TX", 0x1f80_8278, ReadOnly, "Transmit FIFO position", &[]),
        reg("SIO2_FIFO_RX", 0x1f80_827c, ReadOnly, "Receive FIFO position", &[]),
        reg("SIO2_ISTAT", 0x1f80_8280, ReadWrite, "Interrupt status", &[]),
    ]
};

const SPU2_ATTR: &[Field] = &[
    field("BIT0", 0, 1, "Bit 0"),
    field("DMABITS", 1, 3, "DMA bits"),
    named(
        "DMA",
        4,
        2,
        "Transfer mode",
        &[(0, "none"), (1, "manual"), (2, "DMA write"), (3, "DMA read")],
    ),
    field("IRQ", 6, 1, "IRQA interrupt enable"),
    field("FX", 7, 1, "Reverb enable"),
    field("NCK", 8, 6, "Noise clock"),
    field("MUTE", 14, 1, "Mute"),
    field("EN", 15, 1, "Core enable"),
];
const SPU2_STATX: &[Field] = &[
    field("DMA_READY", 7, 1, "Ready for a DMA transfer"),
    field("DMA_BUSY", 10, 1, "DMA transfer running"),
];

macro_rules! spu2_core {
    ($n:literal, $base:expr) => {
        [
            reg16(
                concat!("SPU2_C", $n, "_PMON0"),
                $base + 0x180,
                ReadWrite,
                "Pitch modulation (voices 0-15)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_PMON1"),
                $base + 0x182,
                ReadWrite,
                "Pitch modulation (voices 16-23)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_NON0"),
                $base + 0x184,
                ReadWrite,
                "Noise (voices 0-15)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_NON1"),
                $base + 0x186,
                ReadWrite,
                "Noise (voices 16-23)",
                &[],
            ),
            reg16(concat!("SPU2_C", $n, "_MMIX"), $base + 0x198, ReadWrite, "Mixer", &[]),
            reg16(
                concat!("SPU2_C", $n, "_ATTR"),
                $base + 0x19a,
                ReadWrite,
                "Core attributes",
                SPU2_ATTR,
            ),
            reg16(
                concat!("SPU2_C", $n, "_IRQAH"),
                $base + 0x19c,
                ReadWrite,
                "IRQ address, high",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_IRQAL"),
                $base + 0x19e,
                ReadWrite,
                "IRQ address, low",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_KON0"),
                $base + 0x1a0,
                ReadWrite,
                "Key on (voices 0-15)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_KON1"),
                $base + 0x1a2,
                ReadWrite,
                "Key on (voices 16-23)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_KOFF0"),
                $base + 0x1a4,
                ReadWrite,
                "Key off (voices 0-15)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_KOFF1"),
                $base + 0x1a6,
                ReadWrite,
                "Key off (voices 16-23)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_TSAH"),
                $base + 0x1a8,
                ReadWrite,
                "Transfer address, high",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_TSAL"),
                $base + 0x1aa,
                ReadWrite,
                "Transfer address, low",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_DATA"),
                $base + 0x1ac,
                ReadWrite,
                "Manual transfer data (accesses advance TSA)",
                &[],
            ),
            reg16(
                concat!("SPU2_C", $n, "_ADMAS"),
                $base + 0x1b0,
                ReadWrite,
                "Auto-DMA status",
                &[],
            ),
            reg16(concat!("SPU2_C", $n, "_STATX"), $base + 0x344, ReadOnly, "Status", SPU2_STATX),
        ]
    };
}
const SPU2: &[Register] = &{
    let c0 = spu2_core!("0", 0x1f90_0000);
    let c1 = spu2_core!("1", 0x1f90_0400);
    [
        c0[0],
        c0[1],
        c0[2],
        c0[3],
        c0[4],
        c0[5],
        c0[6],
        c0[7],
        c0[8],
        c0[9],
        c0[10],
        c0[11],
        c0[12],
        c0[13],
        c0[14],
        c0[15],
        c0[16],
        c1[0],
        c1[1],
        c1[2],
        c1[3],
        c1[4],
        c1[5],
        c1[6],
        c1[7],
        c1[8],
        c1[9],
        c1[10],
        c1[11],
        c1[12],
        c1[13],
        c1[14],
        c1[15],
        c1[16],
        reg16(
            "SPU2_IRQINFO",
            0x1f90_07c2,
            ReadOnly,
            "IRQ flags by core",
            &[field("CORE0", 2, 1, "Core 0 IRQ"), field("CORE1", 3, 1, "Core 1 IRQ")],
        ),
    ]
};

const IOP_CACHE: &[Register] =
    &[reg("CACHE_CONTROL", 0xfffe_0130, ReadWrite, "Cache control (KSEG2)", &[])];

/// The IOP's hardware blocks, by physical address.
pub const IOP_BLOCKS: &[Block] = &[
    Block {
        id: "iop-sif",
        name: "SIF",
        start: 0x1d00_0000,
        length: 0x100,
        description: "Subsystem interface, IOP side",
        registers: IOP_SIF,
    },
    Block {
        id: "cdvd",
        name: "CDVD",
        start: 0x1f40_2000,
        length: 0x100,
        description: "CD/DVD drive and MechaCon",
        registers: CDVD,
    },
    Block {
        id: "ssbus",
        name: "SSBUS",
        start: 0x1f80_1000,
        length: 0x60,
        description: "Bus addresses and delays",
        registers: SSBUS_1,
    },
    Block {
        id: "iop-memctl",
        name: "Memory control",
        start: 0x1f80_1060,
        length: 0x10,
        description: "RAM size",
        registers: IOP_MEMCTL,
    },
    Block {
        id: "iop-intc",
        name: "INTC",
        start: 0x1f80_1070,
        length: 0x10,
        description: "Interrupt controller",
        registers: IOP_INTC,
    },
    Block {
        id: "iop-dma0",
        name: "DMA 0-6",
        start: 0x1f80_1080,
        length: 0x80,
        description: "DMA channels 0 to 6",
        registers: IOP_DMA_0,
    },
    Block {
        id: "iop-timer012",
        name: "Timers 0-2",
        start: 0x1f80_1100,
        length: 0x30,
        description: "IOP timers 0 to 2",
        registers: IOP_TIMERS_0,
    },
    Block {
        id: "ssbus2",
        name: "SSBUS 2",
        start: 0x1f80_1400,
        length: 0x80,
        description: "More bus addresses and delays, and ICFG",
        registers: SSBUS_2,
    },
    Block {
        id: "iop-timer345",
        name: "Timers 3-5",
        start: 0x1f80_1480,
        length: 0x30,
        description: "IOP timers 3 to 5",
        registers: IOP_TIMERS_1,
    },
    Block {
        id: "iop-dma1",
        name: "DMA 7-13",
        start: 0x1f80_1500,
        length: 0x80,
        description: "DMA channels 7 to 13",
        registers: IOP_DMA_1,
    },
    Block {
        id: "sio2",
        name: "SIO2",
        start: 0x1f80_8200,
        length: 0x84,
        description: "Controller and memory card ports",
        registers: SIO2,
    },
    Block {
        id: "spu2",
        name: "SPU2",
        start: 0x1f90_0000,
        length: 0x800,
        description: "Sound processor (voice registers not listed)",
        registers: SPU2,
    },
    Block {
        id: "iop-cache",
        name: "Cache control",
        start: 0xfffe_0000,
        length: 0x200,
        description: "KSEG2 cache control",
        registers: IOP_CACHE,
    },
];

/// The physical address behind an IOP address (KSEG2 stays as it is).
fn iop_physical(address: u32) -> u32 {
    if address >= 0xc000_0000 { address } else { physical(address) }
}

/// The IOP block containing an IOP address.
pub fn iop_block_at(address: u32) -> Option<&'static Block> {
    let physical = iop_physical(address);
    IOP_BLOCKS.iter().find(|b| physical >= b.start && physical - b.start < b.length)
}

/// The IOP device register at an IOP address: physical, or through the
/// KSEG0 and KSEG1 windows.
pub fn iop_register_at(address: u32) -> Option<&'static Register> {
    let physical = iop_physical(address);
    iop_block_at(physical)?.registers.iter().find(|r| r.address == physical)
}

/// The physical address behind an EE address in KUSEG, KSEG0 or KSEG1.
fn physical(address: u32) -> u32 {
    if address & 0xc000_0000 == 0x8000_0000 { address & 0x1fff_ffff } else { address }
}

/// The block containing an EE address.
pub fn block_at(address: u32) -> Option<&'static Block> {
    let physical = physical(address);
    EE_BLOCKS.iter().find(|b| physical >= b.start && physical - b.start < b.length)
}

/// The device register at an EE address: physical, or through the KSEG0
/// and KSEG1 windows.
pub fn register_at(address: u32) -> Option<&'static Register> {
    let physical = physical(address);
    let block = block_at(physical)?;
    block.registers.iter().find(|r| r.address == physical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_sorted_and_hold_their_registers() {
        for blocks in [EE_BLOCKS, IOP_BLOCKS] {
            assert!(blocks.windows(2).all(|w| w[0].start + w[0].length <= w[1].start));
        }
        for block in EE_BLOCKS.iter().chain(IOP_BLOCKS) {
            assert!(
                block.registers.windows(2).all(|w| w[0].address < w[1].address),
                "{}",
                block.id
            );
            for r in block.registers {
                assert!(
                    r.address >= block.start && r.address - block.start < block.length,
                    "{}",
                    r.name
                );
            }
        }
    }

    #[test]
    fn fields_fit_and_do_not_overlap() {
        for r in EE_BLOCKS.iter().chain(IOP_BLOCKS).flat_map(|b| b.registers) {
            let mut used = 0u128;
            for f in r.fields {
                assert!(f.width > 0 && f.lsb + f.width <= r.bits, "{}.{}", r.name, f.name);
                let mask = ((1u128 << f.width) - 1) << f.lsb;
                assert_eq!(used & mask, 0, "{}.{} overlaps", r.name, f.name);
                used |= mask;
                for &(v, _) in f.values {
                    assert!(v < 1 << f.width, "{}.{} value {v}", r.name, f.name);
                }
            }
        }
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> =
            EE_BLOCKS.iter().chain(IOP_BLOCKS).flat_map(|b| b.registers).map(|r| r.name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    #[test]
    fn finds_registers_through_every_window() {
        assert_eq!(register_at(0x1000_e010).map(|r| r.name), Some("D_STAT"));
        assert_eq!(register_at(0xb200_1000).map(|r| r.name), Some("GS_CSR"));
        assert_eq!(register_at(0x9000_a000).map(|r| r.name), Some("D2_CHCR"));
        assert_eq!(register_at(0x1000_e014), None);
        assert_eq!(block_at(0x1000_e014).map(|b| b.id), Some("dmac"));
        assert_eq!(iop_register_at(0xbf80_1070).map(|r| r.name), Some("I_STAT"));
        assert_eq!(iop_register_at(0x1f80_1528).map(|r| r.name), Some("IOP_D9_CHCR"));
        assert_eq!(iop_register_at(0x1f40_2018).map(|r| r.bits), Some(8));
        assert_eq!(iop_register_at(0x1f90_059a).map(|r| r.name), Some("SPU2_C1_ATTR"));
        assert_eq!(iop_register_at(0xfffe_0130).map(|r| r.name), Some("CACHE_CONTROL"));
    }

    #[test]
    fn decodes_fields() {
        let chcr = register_at(0x1000_a000).unwrap();
        let value = 0x0000_0105; // STR, chain mode, from memory
        let get = |name: &str| chcr.fields.iter().find(|f| f.name == name).unwrap().of(value);
        assert_eq!((get("DIR"), get("MOD"), get("STR")), (1, 1, 1));
        let display = register_at(0x1200_0080).unwrap();
        let dw = display.fields.iter().find(|f| f.name == "DW").unwrap();
        assert_eq!(dw.of(0x0000_0a7f_0000_0000), 0xa7f);
    }
}
