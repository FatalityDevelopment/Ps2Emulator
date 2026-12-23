//! Blocks: small register-machine programs compiled to native code.

use std::fmt;

use crate::x64::{
    Alu, AsmError, AsmLabel, Assembler, Condition, Indexed, LaneShift, Packed, Reg, Shift, Size,
    Xmm,
};

/// Number of temporaries a block can use.
pub const TEMPS: usize = 11;

/// The host registers of the temporaries: caller-saved in the System V
/// convention the block is called with, or saved by the entry trampoline
/// (`memory.rs`).
const TEMP_REGISTERS: [Reg; TEMPS] = [
    Reg::Rax,
    Reg::Rdx,
    Reg::R8,
    Reg::R9,
    Reg::R10,
    Reg::R11,
    Reg::R12,
    Reg::R13,
    Reg::R14,
    Reg::R15,
    Reg::Rbp,
];
/// The register holding the state pointer (the first argument).
const STATE: Reg = Reg::Rdi;
/// The register holding the memory pointer (the second argument).
const MEMORY: Reg = Reg::Rsi;
/// The register holding the second memory's pointer, which the entry
/// trampoline (`memory.rs`) loads and restores; blocks only read it.
const SECOND: Reg = Reg::Rbx;
/// Scratch register for shift counts, flags and addresses (caller-saved,
/// never a temporary).
const SCRATCH: Reg = Reg::Rcx;
/// Scratch vector register (caller-saved, never a vector temporary).
const SCRATCH_VECTOR: Xmm = Xmm(0);
/// Largest memory a block can address: masks must fit a signed 32-bit
/// immediate.
const MAX_MEMORY: usize = 1 << 30;

/// A 64-bit temporary, `Temp(0)` to `Temp(TEMPS - 1)`. Temporaries start
/// with unspecified values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Temp(pub u8);

/// Number of vector temporaries a block can use.
pub const VECTORS: usize = 14;

/// The first host register of the vector temporaries (`xmm2` to `xmm15`;
/// `xmm0` and `xmm1` are scratch). All are caller-saved in the System V
/// convention blocks are called with.
const FIRST_VECTOR_REGISTER: u8 = 2;

/// A 128-bit temporary of four 32-bit lanes (lane 0 lowest), `Vector(0)` to
/// `Vector(VECTORS - 1)`. Vectors start with unspecified values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vector(pub u8);

/// Lane-wise operations on vectors ([`Op::Lanes`]): `destination =
/// destination op source`, or `op source` for the one-operand ones. Float
/// operations are IEEE 754 single precision rounded to nearest, as Rust's
/// on `f32` (both use the thread's default SSE rounding, which keeps
/// denormals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lanes {
    /// `f32` addition.
    FloatAdd,
    /// `f32` subtraction.
    FloatSub,
    /// `f32` multiplication.
    FloatMul,
    /// `f32` division.
    FloatDiv,
    /// `f32` square root of the source (one operand).
    FloatSqrt,
    /// Bitwise and.
    And,
    /// `!destination & source`.
    AndNot,
    /// Bitwise or.
    Or,
    /// Bitwise exclusive or.
    Xor,
    /// Wrapping 32-bit addition.
    Add,
    /// Wrapping 32-bit subtraction.
    Sub,
    /// All ones where the lanes are equal, else zero.
    Equal,
    /// All ones where `destination > source` as `i32`, else zero.
    Greater,
    /// The source's `f32` lanes truncated to `i32` (one operand); out of
    /// range and NaN give `0x8000_0000`.
    FloatToInt,
    /// The source's `i32` lanes converted to `f32`, rounded to nearest (one
    /// operand).
    IntToFloat,
    /// The lanes of `destination`, then those of `source`, as eight 16-bit
    /// integers, saturated.
    PackWords,
    /// The 16-bit integers of `destination`, then those of `source`, as
    /// sixteen bytes, saturated.
    PackBytes,
    /// Byte `k` becomes byte `source[k] & 15` of `destination`, or zero if
    /// the top bit of `source[k]` is set.
    ShuffleBytes,
    /// Wrapping addition of bytes.
    AddBytes,
    /// Wrapping addition of 16-bit integers.
    AddHalves,
    /// Wrapping subtraction of bytes.
    SubBytes,
    /// Wrapping subtraction of 16-bit integers.
    SubHalves,
    /// Addition of signed bytes, saturated.
    AddBytesSigned,
    /// Addition of signed 16-bit integers, saturated.
    AddHalvesSigned,
    /// Subtraction of signed bytes, saturated.
    SubBytesSigned,
    /// Subtraction of signed 16-bit integers, saturated.
    SubHalvesSigned,
    /// Addition of unsigned bytes, saturated.
    AddBytesUnsigned,
    /// Addition of unsigned 16-bit integers, saturated.
    AddHalvesUnsigned,
    /// Subtraction of unsigned bytes, saturated.
    SubBytesUnsigned,
    /// Subtraction of unsigned 16-bit integers, saturated.
    SubHalvesUnsigned,
    /// All ones where the bytes are equal, else zero.
    EqualBytes,
    /// All ones where the 16-bit integers are equal, else zero.
    EqualHalves,
    /// All ones where `destination > source` as signed bytes, else zero.
    GreaterBytes,
    /// All ones where `destination > source` as `i16`, else zero.
    GreaterHalves,
    /// The larger of signed 16-bit integers.
    MaxHalves,
    /// The smaller of signed 16-bit integers.
    MinHalves,
    /// The signed 16-bit integers of `destination`, then those of `source`, as
    /// sixteen unsigned bytes, saturated.
    PackBytesUnsigned,
    /// The bytes of the lower halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveLowBytes,
    /// The halves of the lower halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveLowHalves,
    /// The words of the lower halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveLowWords,
    /// The doubles of the lower halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveLowDoubles,
    /// The bytes of the upper halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveHighBytes,
    /// The halves of the upper halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveHighHalves,
    /// The words of the upper halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveHighWords,
    /// The doubles of the upper halves of `destination` (even places)
    /// and `source` (odd places).
    InterleaveHighDoubles,
}

impl LaneShiftKind {
    const fn shift(self) -> LaneShift {
        match self {
            Self::Left => LaneShift::Left,
            Self::Right => LaneShift::Right,
            Self::RightArithmetic => LaneShift::RightArithmetic,
        }
    }
}

impl Lanes {
    const fn packed(self) -> Packed {
        match self {
            Self::FloatAdd => Packed::FloatAdd,
            Self::FloatSub => Packed::FloatSub,
            Self::FloatMul => Packed::FloatMul,
            Self::FloatDiv => Packed::FloatDiv,
            Self::FloatSqrt => Packed::FloatSqrt,
            Self::And => Packed::And,
            Self::AndNot => Packed::AndNot,
            Self::Or => Packed::Or,
            Self::Xor => Packed::Xor,
            Self::Add => Packed::Add,
            Self::Sub => Packed::Sub,
            Self::Equal => Packed::Equal,
            Self::Greater => Packed::Greater,
            Self::FloatToInt => Packed::FloatToInt,
            Self::IntToFloat => Packed::IntToFloat,
            Self::PackWords => Packed::PackWords,
            Self::PackBytes => Packed::PackBytes,
            Self::ShuffleBytes => Packed::ShuffleBytes,
            Self::AddBytes => Packed::AddBytes,
            Self::AddHalves => Packed::AddHalves,
            Self::SubBytes => Packed::SubBytes,
            Self::SubHalves => Packed::SubHalves,
            Self::AddBytesSigned => Packed::AddBytesSigned,
            Self::AddHalvesSigned => Packed::AddHalvesSigned,
            Self::SubBytesSigned => Packed::SubBytesSigned,
            Self::SubHalvesSigned => Packed::SubHalvesSigned,
            Self::AddBytesUnsigned => Packed::AddBytesUnsigned,
            Self::AddHalvesUnsigned => Packed::AddHalvesUnsigned,
            Self::SubBytesUnsigned => Packed::SubBytesUnsigned,
            Self::SubHalvesUnsigned => Packed::SubHalvesUnsigned,
            Self::EqualBytes => Packed::EqualBytes,
            Self::EqualHalves => Packed::EqualHalves,
            Self::GreaterBytes => Packed::GreaterBytes,
            Self::GreaterHalves => Packed::GreaterHalves,
            Self::MaxHalves => Packed::MaxHalves,
            Self::MinHalves => Packed::MinHalves,
            Self::PackBytesUnsigned => Packed::PackBytesUnsigned,
            Self::InterleaveLowBytes => Packed::InterleaveLowBytes,
            Self::InterleaveLowHalves => Packed::InterleaveLowHalves,
            Self::InterleaveLowWords => Packed::InterleaveLowWords,
            Self::InterleaveLowDoubles => Packed::InterleaveLowDoubles,
            Self::InterleaveHighBytes => Packed::InterleaveHighBytes,
            Self::InterleaveHighHalves => Packed::InterleaveHighHalves,
            Self::InterleaveHighWords => Packed::InterleaveHighWords,
            Self::InterleaveHighDoubles => Packed::InterleaveHighDoubles,
        }
    }
}

/// Shifts of each 32-bit lane ([`Op::LaneShift`]) or 16-bit integer
/// ([`Op::HalfShift`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneShiftKind {
    /// Towards the top, filling with zeros.
    Left,
    /// Towards the bottom, filling with zeros.
    Right,
    /// Towards the bottom, filling with the sign bit.
    RightArithmetic,
}

/// A jump target inside a block, numbered by the block's author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Label(pub u16);

/// Bytes moved by a memory access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    /// 1 byte.
    Byte,
    /// 2 bytes.
    Half,
    /// 4 bytes.
    Word,
    /// 8 bytes.
    Double,
}

impl Width {
    /// The access size in bytes.
    pub const fn bytes(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Half => 2,
            Self::Word => 4,
            Self::Double => 8,
        }
    }

    const fn size(self) -> Size {
        match self {
            Self::Byte => Size::Byte,
            Self::Half => Size::Half,
            Self::Word => Size::Word,
            Self::Double => Size::Double,
        }
    }
}

/// What a block works on: `slots` 64-bit state slots, `memory` bytes of
/// memory and `second` bytes of a second memory (each 0, or a power of two
/// from 8 to 1 GiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// State slots.
    pub slots: usize,
    /// Memory bytes.
    pub memory: usize,
    /// Second memory bytes.
    pub second: usize,
}

/// Which of a block's two memories an access goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// The memory ([`Layout::memory`]).
    Main,
    /// The second memory ([`Layout::second`]).
    Second,
}

/// One operation of a block. Arithmetic is 64-bit and wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `temp = value`.
    Const(Temp, u64),
    /// `temp = state[slot]`.
    Load(Temp, usize),
    /// `state[slot] = temp`.
    Store(usize, Temp),
    /// `temp = state[base + index % len]`; `len` is a power of two.
    LoadIndexed {
        /// Destination.
        temp: Temp,
        /// First slot of the table.
        base: usize,
        /// Slots in the table.
        len: usize,
        /// Position in the table (wrapped to `len`).
        index: Temp,
    },
    /// `destination = source`.
    Move(Temp, Temp),
    /// `destination += source`.
    Add(Temp, Temp),
    /// `temp += immediate` (sign-extended).
    AddImmediate(Temp, i32),
    /// `temp &= immediate` (sign-extended).
    AndImmediate(Temp, i32),
    /// `temp |= immediate` (sign-extended).
    OrImmediate(Temp, i32),
    /// `temp ^= immediate` (sign-extended).
    XorImmediate(Temp, i32),
    /// `destination -= source`.
    Sub(Temp, Temp),
    /// `destination *= source` (the low 64 bits of the product).
    Mul(Temp, Temp),
    /// `destination = f64(destination) + f64(source)`, the temporaries
    /// holding `f64` bit patterns: IEEE 754 addition rounded to nearest,
    /// as Rust's `+` on `f64` (both use the thread's default SSE rounding).
    FloatAdd(Temp, Temp),
    /// As [`Op::FloatAdd`], subtracting.
    FloatSub(Temp, Temp),
    /// As [`Op::FloatAdd`], multiplying.
    FloatMul(Temp, Temp),
    /// As [`Op::FloatAdd`], dividing.
    FloatDiv(Temp, Temp),
    /// `destination` = the square root of `source`, both `f64` bits,
    /// rounded to nearest.
    FloatSqrt(Temp, Temp),
    /// `temp` as an `i64` becomes the `f64` (bits) nearest to it.
    IntToFloat(Temp),
    /// `temp` as an `f64` (bits) becomes the `i64` it truncates to, or
    /// `1 << 63` if that does not fit.
    FloatToInt(Temp),
    /// `destination &= source`.
    And(Temp, Temp),
    /// `destination |= source`.
    Or(Temp, Temp),
    /// `destination ^= source`.
    Xor(Temp, Temp),
    /// `temp <<= count` (`count` < 64).
    ShiftLeft(Temp, u8),
    /// `temp >>= count`, filling with zeros.
    ShiftRight(Temp, u8),
    /// `temp >>= count`, filling with the sign bit.
    ShiftRightArithmetic(Temp, u8),
    /// `destination <<= count % 64`.
    ShiftLeftBy(Temp, Temp),
    /// `destination >>= count % 64`, filling with zeros.
    ShiftRightBy(Temp, Temp),
    /// `destination >>= count % 64`, filling with the sign bit.
    ShiftRightArithmeticBy(Temp, Temp),
    /// `temp = temp as i32 as u64`.
    SignExtend32(Temp),
    /// `temp = temp as u32 as u64`.
    ZeroExtend32(Temp),
    /// `destination = (destination as i64) < (source as i64)` (0 or 1).
    SetLess(Temp, Temp),
    /// `destination = destination < source` (0 or 1).
    SetLessUnsigned(Temp, Temp),
    /// Reads `width` bytes of memory `region` (little-endian), zero- or
    /// sign-extended. The offset is `address` wrapped to the region's
    /// size and rounded down to a multiple of the width.
    LoadMemory {
        /// Destination.
        temp: Temp,
        /// Byte offset.
        address: Temp,
        /// Access size.
        width: Width,
        /// Sign-extend rather than zero-extend.
        signed: bool,
        /// The memory read.
        region: Region,
    },
    /// Writes the low `width` bytes of `value` to memory `region`, at an
    /// offset formed as for [`Op::LoadMemory`].
    StoreMemory {
        /// Byte offset.
        address: Temp,
        /// Value written.
        value: Temp,
        /// Access size.
        width: Width,
        /// The memory written.
        region: Region,
    },
    /// `vector = state[slot], state[slot + 1]` (lanes 0 and 1 are the low
    /// and high halves of the first slot).
    LoadVector(Vector, usize),
    /// `state[slot], state[slot + 1] = vector`.
    StoreVector(usize, Vector),
    /// Reads 16 bytes of memory `region` into `vector`. The offset is
    /// `address` wrapped to the region's size and rounded down to a
    /// multiple of 16.
    LoadVectorMemory {
        /// Destination.
        vector: Vector,
        /// Byte offset.
        address: Temp,
        /// The memory read.
        region: Region,
    },
    /// Writes `vector` to memory `region`, at an offset formed as for
    /// [`Op::LoadVectorMemory`].
    StoreVectorMemory {
        /// Byte offset.
        address: Temp,
        /// Value written.
        vector: Vector,
        /// The memory written.
        region: Region,
    },
    /// `destination = source`.
    MoveVector(Vector, Vector),
    /// A lane-wise operation, `destination = destination op source`.
    Lanes(Lanes, Vector, Vector),
    /// Shifts each lane of `vector` by `count` (< 32).
    LaneShift(LaneShiftKind, Vector, u8),
    /// Shifts each 16-bit integer of `vector` by `count` (< 16).
    HalfShift(LaneShiftKind, Vector, u8),
    /// 16-bit integer `k` of each half (of four) of `destination` becomes
    /// integer `(order >> 2k) & 3` of the same half of `source`.
    ShuffleHalves(Vector, Vector, u8),
    /// Lane `k` of `destination` becomes lane `(order >> 2k) & 3` of
    /// `source`.
    Shuffle(Vector, Vector, u8),
    /// Lane `k` of `destination` becomes that of `source` where bit `k` of
    /// `lanes` is set.
    Blend(Vector, Vector, u8),
    /// Every lane of `vector` becomes the low 32 bits of `temp`.
    Splat(Vector, Temp),
    /// `temp` gets the top bit of lane `k` of `vector` as bit `k`.
    SignMask(Temp, Vector),
    /// `temp` gets the top bit of byte `k` of `vector` as bit `k`.
    ByteMask(Temp, Vector),
    /// `temp = vector` lane `lane` (< 4), zero-extended.
    Extract(Temp, Vector, u8),
    /// Marks the position jumps to this label go to.
    Label(Label),
    /// Continues at the label.
    Jump(Label),
    /// Continues at the label if `temp` is zero.
    JumpIfZero(Temp, Label),
    /// Continues at the label if `temp` is not zero.
    JumpIfNotZero(Temp, Label),
    /// Continues at the label if any bit of `mask` is set in `temp`.
    JumpIfAnySet(Temp, u32, Label),
    /// Continues at the label if `temp`, as an `i64`, is negative.
    JumpIfNegative(Temp, Label),
    /// Leaves the block with `temp` as its result.
    Return(Temp),
    /// Leaves the block for the block this exit is linked to
    /// ([`Arena::link`]), which runs on the same state and memory. While
    /// the exit is linked to none (as when compiled), returns
    /// `(n + 1) << 32 | value`, where `n` is the exit's link index (see
    /// [`Arena::returned_link`]); the result's bit 63 is clear.
    Link(u32),
    /// Leaves the block for the block registered under `temp`'s value in
    /// the arena's dispatch table ([`Arena::set_dispatch`]), which runs on
    /// the same state and memory; if none is, returns `temp`, as
    /// [`Op::Return`] does. Temporaries are clobbered either way.
    Dispatch(Temp),
}

/// Why a block could not be compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// An operation names a state slot the block was not given.
    SlotOutOfRange {
        /// The slot named.
        slot: usize,
        /// The number of slots the block was compiled for.
        slots: usize,
    },
    /// An operation names a temporary that does not exist.
    NoSuchTemp(u8),
    /// A shift count of 64 or more.
    ShiftTooLong(u8),
    /// A table length that is not a power of two.
    BadTableLength(usize),
    /// A memory size that is not 0 or a power of two from 8 to 1 GiB, or
    /// a memory access in a block without that memory.
    BadMemorySize(usize),
    /// A jump to a label the block does not contain.
    UnboundLabel,
    /// A label marked twice.
    DuplicateLabel,
    /// The arena has no room left for the block.
    Full,
    /// The system refused to provide executable memory.
    Memory(std::io::ErrorKind),
    /// There is no backend for this processor (or, for a block using
    /// [`Op::Blend`], the processor lacks SSE4.1).
    UnsupportedHost,
    /// An operation names a vector that does not exist.
    NoSuchVector(u8),
    /// A shift as long as the lane or longer, or a lane past 3.
    BadLane(u8),
    /// A block using [`Op::Dispatch`] works on another layout than the
    /// arena's dispatch table.
    DispatchLayout,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SlotOutOfRange { slot, slots } => {
                write!(f, "state slot {slot} is outside the block's {slots} slots")
            }
            Self::NoSuchTemp(temp) => write!(f, "temporary {temp} does not exist ({TEMPS} do)"),
            Self::ShiftTooLong(count) => write!(f, "shift by {count} bits"),
            Self::BadTableLength(len) => write!(f, "table of {len} slots"),
            Self::BadMemorySize(size) => write!(f, "memory of {size} bytes"),
            Self::UnboundLabel => f.write_str("jump to a label the block does not contain"),
            Self::DuplicateLabel => f.write_str("label marked twice"),
            Self::Full => f.write_str("no room left for the block"),
            Self::Memory(kind) => write!(f, "no executable memory: {kind}"),
            Self::UnsupportedHost => f.write_str("no native code backend for this processor"),
            Self::NoSuchVector(vector) => {
                write!(f, "vector {vector} does not exist ({VECTORS} do)")
            }
            Self::BadLane(lane) => write!(f, "lane shift or lane {lane} out of range"),
            Self::DispatchLayout => {
                f.write_str("a dispatching block works on another layout than its arena's table")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Names a block of an [`Arena`]. Ids of blocks dropped by
/// [`Arena::clear`] are refused by [`Arena::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockId {
    index: u32,
    epoch: u32,
}

/// Names a [`Op::Link`] exit of a block of an [`Arena`], to point at
/// another block. Like [`BlockId`]s, ids from before [`Arena::clear`] are
/// refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkId {
    index: u32,
    epoch: u32,
}

/// An exit's slot in the link table.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
struct LinkSlot {
    /// Address of the exit's return stub, where an unlinked exit goes.
    stub: u64,
    /// What the block owning the exit works on.
    layout: Layout,
}

/// Largest link index: results keep `index + 1` in bits 32-62.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
const MAX_LINKS: usize = (1 << 31) - 1;

/// Entries of an arena's dispatch table ([`Op::Dispatch`]), a power of
/// two: a key is looked up at entry `(key >> 2) % DISPATCH_ENTRIES`, so
/// word addresses spread over all of them. Games keep some 20,000 blocks:
/// with fewer entries than that, hot blocks push each other out.
pub const DISPATCH_ENTRIES: usize = 32768;

/// Bytes the arena keeps at the start of its code for the dispatch table's
/// miss stub, a lone `ret`.
#[cfg(target_arch = "x86_64")]
const MISS_STUB: usize = 16;

/// Where a block's code starts and what it works on.
#[derive(Debug, Clone, Copy)]
struct Entry {
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    offset: usize,
    layout: Layout,
}

/// Native code for many blocks in one region of executable memory.
///
/// Blocks can be linked: an [`Op::Link`] exit jumps through its slot in
/// the arena's link table, which holds the address of the exit's own
/// return stub or of the entry of a block with the same [`Layout`]
/// ([`Arena::link`]). The table never moves, so code refers to its slots
/// by address.
///
/// An [`Op::Dispatch`] exit looks its value up in the arena's dispatch
/// table instead: [`DISPATCH_ENTRIES`] pairs of a code address and a key,
/// direct-mapped. Each code address is the entry of a block of the
/// table's one layout or the *miss stub*, a `ret` at the start of the
/// arena's code. Free entries hold the miss stub with key 0, so a lookup
/// of 0 that finds one returns 0, which is what a miss returns anyway.
pub struct Arena {
    #[cfg(target_arch = "x86_64")]
    code: crate::memory::Code,
    /// Bytes of the region in use.
    used: usize,
    blocks: Vec<Entry>,
    /// Jump targets of the link exits, read by the native code.
    links: Box<[u64]>,
    /// The link slots in use.
    link_slots: Vec<LinkSlot>,
    /// The dispatch table: per entry, the code address, then the key.
    dispatch: Box<[u64]>,
    /// What the blocks the dispatch table names and the blocks that
    /// dispatch work on, once one of either exists.
    dispatch_layout: Option<Layout>,
    /// Bumped by [`Arena::clear`], so older ids are refused.
    epoch: u32,
}

impl fmt::Debug for Arena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Arena")
            .field("used", &self.used)
            .field("blocks", &self.blocks.len())
            .field("links", &self.link_slots.len())
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

impl Arena {
    /// Maps a region of at least `capacity` bytes.
    pub fn new(capacity: usize) -> Result<Self, Error> {
        #[cfg(target_arch = "x86_64")]
        {
            let code =
                crate::memory::Code::new(capacity).map_err(|error| Error::Memory(error.kind()))?;
            // A link exit is more than 16 bytes of code, so this many
            // slots are never what fills an arena.
            let links = vec![0; (code.capacity() / 16).min(MAX_LINKS)].into_boxed_slice();
            let used = crate::memory::Code::RESERVED;
            let mut arena = Self {
                code,
                used,
                blocks: Vec::new(),
                links,
                link_slots: Vec::new(),
                dispatch: vec![0; 2 * DISPATCH_ENTRIES].into_boxed_slice(),
                dispatch_layout: None,
                epoch: 0,
            };
            if arena.code.capacity() < used + MISS_STUB {
                return Err(Error::Full);
            }
            // The miss stub: `ret`, with the value already in `rax`.
            arena.code.write(used, &[0xc3]).map_err(|error| Error::Memory(error.kind()))?;
            arena.used = used + MISS_STUB;
            arena.clear_dispatch();
            Ok(arena)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = capacity;
            Err(Error::UnsupportedHost)
        }
    }

    /// Compiles `ops` for `layout` into the arena. Execution starts at the
    /// first operation; running off the end returns 0. Its link exits
    /// start unlinked.
    pub fn add(&mut self, ops: &[Op], layout: Layout) -> Result<BlockId, Error> {
        let first = self.link_slots.len();
        let exits = ops.iter().filter(|op| matches!(op, Op::Link(_))).count();
        if first + exits > self.links.len() {
            return Err(Error::Full);
        }
        if ops.iter().any(|op| matches!(op, Op::Dispatch(_))) {
            match self.dispatch_layout {
                Some(dispatch) if dispatch != layout => return Err(Error::DispatchLayout),
                _ => self.dispatch_layout = Some(layout),
            }
        }
        let table = Links { address: self.links.as_ptr() as usize as u64, first };
        let dispatch = self.dispatch.as_ptr() as usize as u64;
        let Emitted { code: bytes, stubs } = emit(ops, layout, table, dispatch)?;
        #[cfg(target_arch = "x86_64")]
        {
            // Blocks start on 16-byte boundaries, which suits the fetcher.
            let offset = self.used.next_multiple_of(16);
            if offset + bytes.len() > self.code.capacity() {
                return Err(Error::Full);
            }
            let index = u32::try_from(self.blocks.len()).map_err(|_| Error::Full)?;
            // `emit` has checked every slot and memory access against
            // `layout`, which is what `run` relies on.
            self.code.write(offset, &bytes).map_err(|error| Error::Memory(error.kind()))?;
            self.used = offset + bytes.len();
            for stub in stubs {
                let stub = self.code.address(offset + stub);
                self.links[self.link_slots.len()] = stub;
                self.link_slots.push(LinkSlot { stub, layout });
            }
            self.blocks.push(Entry { offset, layout });
            Ok(BlockId { index, epoch: self.epoch })
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (bytes, stubs);
            Err(Error::UnsupportedHost)
        }
    }

    /// Points link exit `from` at block `to`: taking the exit runs `to`.
    ///
    /// # Panics
    ///
    /// If either id is not of this arena since its last clear, or the two
    /// blocks work on different layouts.
    pub fn link(&mut self, from: LinkId, to: BlockId) {
        let slot = self.link_slot(from);
        let entry = self.entry(to);
        assert_eq!(slot.layout, entry.layout, "linked blocks work on the same layout");
        #[cfg(target_arch = "x86_64")]
        {
            self.links[from.index as usize] = self.code.address(entry.offset);
        }
    }

    /// Makes link exit `from` return again, as when it was compiled.
    ///
    /// # Panics
    ///
    /// If `from` is not of this arena since its last clear.
    pub fn unlink(&mut self, from: LinkId) {
        let slot = self.link_slot(from);
        self.links[from.index as usize] = slot.stub;
    }

    /// Registers block `to` under `key` in the dispatch table: an
    /// [`Op::Dispatch`] exit with that value runs it. It replaces whatever
    /// shared its entry. With `None`, only takes `key` out.
    ///
    /// # Panics
    ///
    /// If `to` is not a block of this arena since its last clear, or works
    /// on another layout than the blocks that dispatch.
    pub fn set_dispatch(&mut self, key: u64, to: Option<BlockId>) {
        let at = 2 * ((key >> 2) as usize % DISPATCH_ENTRIES);
        let Some(to) = to else {
            if self.dispatch[at + 1] == key {
                self.dispatch[at] = self.miss_stub();
                self.dispatch[at + 1] = 0;
            }
            return;
        };
        let entry = self.entry(to);
        let layout = *self.dispatch_layout.get_or_insert(entry.layout);
        assert_eq!(layout, entry.layout, "dispatched blocks work on the dispatching layout");
        #[cfg(target_arch = "x86_64")]
        {
            self.dispatch[at] = self.code.address(entry.offset);
            self.dispatch[at + 1] = key;
        }
    }

    /// Empties the dispatch table: every [`Op::Dispatch`] returns.
    pub fn clear_dispatch(&mut self) {
        let miss = self.miss_stub();
        for pair in self.dispatch.chunks_exact_mut(2) {
            pair.copy_from_slice(&[miss, 0]);
        }
    }

    /// Address of the miss stub.
    fn miss_stub(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            self.code.address(crate::memory::Code::RESERVED)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    /// The unlinked exit that returned `result`, if any: blocks that link
    /// keep bits 32-62 of their other results clear.
    pub fn returned_link(&self, result: u64) -> Option<LinkId> {
        let index = ((result >> 32) as u32 & 0x7fff_ffff).checked_sub(1)?;
        let exists = (index as usize) < self.link_slots.len();
        exists.then_some(LinkId { index, epoch: self.epoch })
    }

    /// What block `id` works on.
    ///
    /// # Panics
    ///
    /// If `id` is not a block of this arena since its last clear.
    pub fn layout(&self, id: BlockId) -> Layout {
        self.entry(id).layout
    }

    /// Runs block `id` on `state`, `memory` and `second` and returns its
    /// result.
    ///
    /// # Panics
    ///
    /// If `id` is not a block of this arena since its last clear, if
    /// `state` has fewer slots than the block was compiled for, or if
    /// `memory` or `second` is not exactly the size it was compiled for.
    #[inline]
    pub fn run(&self, id: BlockId, state: &mut [u64], memory: &mut [u8], second: &mut [u8]) -> u64 {
        let entry = self.entry(id);
        assert!(
            state.len() >= entry.layout.slots,
            "a block for {} slots was given {}",
            entry.layout.slots,
            state.len()
        );
        assert_eq!(memory.len(), entry.layout.memory, "a block was given the wrong memory size");
        assert_eq!(second.len(), entry.layout.second, "a block was given the wrong second memory");
        #[cfg(target_arch = "x86_64")]
        {
            self.code.run_verified(entry.offset, state, memory, second)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            unreachable!("blocks only exist where there is a backend")
        }
    }

    /// Drops every block, making room for new ones.
    pub fn clear(&mut self) {
        self.blocks.clear();
        // The slots' targets are stale, but only code compiled from now on
        // (which sets its slots first) can reach them.
        self.link_slots.clear();
        self.clear_dispatch();
        #[cfg(target_arch = "x86_64")]
        {
            // The miss stub stays.
            self.used = crate::memory::Code::RESERVED + MISS_STUB;
        }
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Number of blocks.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Whether the arena holds no blocks.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Bytes of code in the arena.
    pub fn used(&self) -> usize {
        self.used
    }

    fn entry(&self, id: BlockId) -> Entry {
        let entry = self.blocks.get(id.index as usize).filter(|_| id.epoch == self.epoch);
        *entry.expect("the block belongs to this arena")
    }

    fn link_slot(&self, id: LinkId) -> LinkSlot {
        let slot = self.link_slots.get(id.index as usize).filter(|_| id.epoch == self.epoch);
        *slot.expect("the link belongs to this arena")
    }
}

/// A single block in an arena of its own.
#[derive(Debug)]
pub struct Block {
    arena: Arena,
    id: BlockId,
}

impl Block {
    /// Compiles `ops` for `layout`. Execution starts at the first
    /// operation; running off the end returns 0.
    pub fn compile(ops: &[Op], layout: Layout) -> Result<Self, Error> {
        let size = emit(ops, layout, Links { address: 0, first: 0 }, 0)?.code.len();
        #[cfg(target_arch = "x86_64")]
        let size = size + (crate::memory::Code::RESERVED + MISS_STUB).next_multiple_of(16);
        let mut arena = Arena::new(size)?;
        let id = arena.add(ops, layout)?;
        Ok(Self { arena, id })
    }

    /// What the block works on.
    pub fn layout(&self) -> Layout {
        self.arena.layout(self.id)
    }

    /// Runs the block on `state`, `memory` and `second` and returns its
    /// result.
    ///
    /// # Panics
    ///
    /// If `state` has fewer slots than the block was compiled for, or
    /// `memory` or `second` is not exactly the size it was compiled for.
    pub fn run(&self, state: &mut [u64], memory: &mut [u8], second: &mut [u8]) -> u64 {
        self.arena.run(self.id, state, memory, second)
    }
}

/// The link table a block is compiled against.
#[derive(Debug, Clone, Copy)]
struct Links {
    /// Address of the table.
    address: u64,
    /// The slot of the block's first link exit; the others follow.
    first: usize,
}

/// A block's code.
struct Emitted {
    code: Vec<u8>,
    /// Offsets of the return stubs of the link exits, in order.
    stubs: Vec<usize>,
}

/// Whether the host has SSE4.1 (for [`Op::Blend`]).
fn has_sse41() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("sse4.1")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Checks `ops` and translates them to x86-64 code: a System V function of
/// the state and memory pointers (with the second memory's pointer in
/// [`SECOND`], see `memory.rs`) that reads and writes only slots below
/// `layout.slots`, bytes below `layout.memory` of the memory and bytes
/// below `layout.second` of the second memory, writes only
/// [`TEMP_REGISTERS`], [`SCRATCH`] and the SSE registers (all caller-saved
/// or saved by the entry trampoline),
/// uses no stack, jumps only inside
/// itself, through its slots of the link table `links` (whose targets
/// [`Arena`] keeps to its own stubs and blocks of the same layout) or
/// through the dispatch table at `dispatch` (whose targets [`Arena`] keeps
/// to its miss stub and blocks of the layout of every block that
/// dispatches), and always returns unless the program loops forever.
/// `Arena::run` is sound because of exactly these properties, so each arm
/// below must keep them.
fn emit(ops: &[Op], layout: Layout, links: Links, dispatch: u64) -> Result<Emitted, Error> {
    let Layout { slots, memory, second } = layout;
    for size in [memory, second] {
        if size != 0 && !(size.is_power_of_two() && (8..=MAX_MEMORY).contains(&size)) {
            return Err(Error::BadMemorySize(size));
        }
    }
    let register = |temp: Temp| {
        TEMP_REGISTERS.get(usize::from(temp.0)).copied().ok_or(Error::NoSuchTemp(temp.0))
    };
    // Byte offset of a slot, which must fit the 32-bit displacement.
    let offset = |slot: usize| {
        let in_range = slot < slots;
        let offset = slot.checked_mul(8).and_then(|bytes| i32::try_from(bytes).ok());
        offset.filter(|_| in_range).ok_or(Error::SlotOutOfRange { slot, slots })
    };
    let count = |count: u8| if count < 64 { Ok(count) } else { Err(Error::ShiftTooLong(count)) };
    let vector = |vector: Vector| {
        let in_range = usize::from(vector.0) < VECTORS;
        let register = Xmm(FIRST_VECTOR_REGISTER + vector.0);
        in_range.then_some(register).ok_or(Error::NoSuchVector(vector.0))
    };
    // A vector spans two slots: the second must exist too.
    let vector_offset = |slot: usize| {
        offset(slot.checked_add(1).ok_or(Error::SlotOutOfRange { slot, slots })?)?;
        offset(slot)
    };
    // As `memory_access`, for 16 bytes.
    let vector_access = |region: Region| {
        let (size, base) = match region {
            Region::Main => (memory, MEMORY),
            Region::Second => (second, SECOND),
        };
        if size < 16 {
            return Err(Error::BadMemorySize(size));
        }
        let mask = i32::try_from((size - 1) & !15).expect("memory is at most 1 GiB");
        Ok((mask, Indexed { base, index: SCRATCH, scale: 1, displacement: 0 }))
    };
    // Mask keeping a `width` access inside its memory: wrapped to the
    // size, rounded down to the width. Both are powers of two, so the
    // access ends at or before the memory's end. And the address form.
    let memory_access = |width: Width, region: Region| {
        let (size, base) = match region {
            Region::Main => (memory, MEMORY),
            Region::Second => (second, SECOND),
        };
        let bytes = width.bytes();
        if size < bytes || size < 8 {
            return Err(Error::BadMemorySize(size));
        }
        let mask = i32::try_from((size - 1) & !(bytes - 1)).expect("memory is at most 1 GiB");
        Ok((mask, Indexed { base, index: SCRATCH, scale: 1, displacement: 0 }))
    };

    let mut assembler = Assembler::default();
    let mut stubs = Vec::new();
    let mut labels = std::collections::HashMap::<Label, AsmLabel>::new();
    let mut target = |assembler: &mut Assembler, label: Label| {
        *labels.entry(label).or_insert_with(|| assembler.label())
    };
    for &op in ops {
        match op {
            Op::Const(temp, value) => assembler.mov_immediate(register(temp)?, value),
            Op::Load(temp, slot) => assembler.load(register(temp)?, STATE, offset(slot)?),
            Op::Store(slot, temp) => assembler.store(STATE, offset(slot)?, register(temp)?),
            Op::LoadIndexed { temp, base, len, index } => {
                if !len.is_power_of_two() {
                    return Err(Error::BadTableLength(len));
                }
                // The last slot of the table must exist; the index is
                // masked to the table below.
                offset(base.checked_add(len - 1).ok_or(Error::BadTableLength(len))?)?;
                let mask = i32::try_from(len - 1).map_err(|_| Error::BadTableLength(len))?;
                assembler.mov(SCRATCH, register(index)?);
                assembler.and_immediate(SCRATCH, mask);
                let table =
                    Indexed { base: STATE, index: SCRATCH, scale: 8, displacement: offset(base)? };
                assembler.load_indexed(Size::Double, false, register(temp)?, table);
            }
            Op::Move(destination, source) => {
                assembler.mov(register(destination)?, register(source)?);
            }
            Op::Add(destination, source) => {
                assembler.alu(Alu::Add, register(destination)?, register(source)?);
            }
            Op::AddImmediate(temp, value) => assembler.add_immediate(register(temp)?, value),
            Op::AndImmediate(temp, value) => assembler.and_immediate(register(temp)?, value),
            Op::OrImmediate(temp, value) => assembler.or_immediate(register(temp)?, value),
            Op::XorImmediate(temp, value) => assembler.xor_immediate(register(temp)?, value),
            Op::Sub(destination, source) => {
                assembler.alu(Alu::Sub, register(destination)?, register(source)?);
            }
            Op::Mul(destination, source) => {
                assembler.imul(register(destination)?, register(source)?);
            }
            // Registers only, through xmm0 and xmm1, which are caller-saved.
            Op::FloatAdd(destination, source) => {
                assembler.scalar_double(0x58, register(destination)?, register(source)?);
            }
            Op::FloatSub(destination, source) => {
                assembler.scalar_double(0x5c, register(destination)?, register(source)?);
            }
            Op::FloatMul(destination, source) => {
                assembler.scalar_double(0x59, register(destination)?, register(source)?);
            }
            Op::FloatDiv(destination, source) => {
                assembler.scalar_double(0x5e, register(destination)?, register(source)?);
            }
            Op::FloatSqrt(destination, source) => {
                assembler.scalar_double(0x51, register(destination)?, register(source)?);
            }
            Op::IntToFloat(temp) => assembler.double_from_integer(register(temp)?),
            Op::FloatToInt(temp) => assembler.integer_from_double(register(temp)?),
            Op::And(destination, source) => {
                assembler.alu(Alu::And, register(destination)?, register(source)?);
            }
            Op::Or(destination, source) => {
                assembler.alu(Alu::Or, register(destination)?, register(source)?);
            }
            Op::Xor(destination, source) => {
                assembler.alu(Alu::Xor, register(destination)?, register(source)?);
            }
            Op::ShiftLeft(temp, bits) => {
                assembler.shift(Shift::Left, register(temp)?, count(bits)?);
            }
            Op::ShiftRight(temp, bits) => {
                assembler.shift(Shift::Right, register(temp)?, count(bits)?);
            }
            Op::ShiftRightArithmetic(temp, bits) => {
                assembler.shift(Shift::RightArithmetic, register(temp)?, count(bits)?);
            }
            Op::ShiftLeftBy(destination, by)
            | Op::ShiftRightBy(destination, by)
            | Op::ShiftRightArithmeticBy(destination, by) => {
                let shift = match op {
                    Op::ShiftLeftBy(..) => Shift::Left,
                    Op::ShiftRightBy(..) => Shift::Right,
                    _ => Shift::RightArithmetic,
                };
                assembler.mov(SCRATCH, register(by)?);
                assembler.shift_by_cl(shift, register(destination)?);
            }
            Op::SignExtend32(temp) => {
                let register = register(temp)?;
                assembler.sign_extend32(register, register);
            }
            Op::ZeroExtend32(temp) => {
                let register = register(temp)?;
                assembler.zero_extend32(register, register);
            }
            Op::SetLess(destination, source) | Op::SetLessUnsigned(destination, source) => {
                let destination = register(destination)?;
                assembler.alu(Alu::Cmp, destination, register(source)?);
                let condition =
                    if matches!(op, Op::SetLess(..)) { Condition::Less } else { Condition::Below };
                assembler.set_if(condition, destination);
            }
            Op::LoadMemory { temp, address, width, signed, region } => {
                let (mask, at) = memory_access(width, region)?;
                assembler.mov(SCRATCH, register(address)?);
                assembler.and_immediate(SCRATCH, mask);
                assembler.load_indexed(width.size(), signed, register(temp)?, at);
            }
            Op::StoreMemory { address, value, width, region } => {
                let (mask, at) = memory_access(width, region)?;
                assembler.mov(SCRATCH, register(address)?);
                assembler.and_immediate(SCRATCH, mask);
                assembler.store_indexed(width.size(), at, register(value)?);
            }
            Op::LoadVector(destination, slot) => {
                assembler.load_vector(vector(destination)?, STATE, vector_offset(slot)?);
            }
            Op::StoreVector(slot, source) => {
                assembler.store_vector(STATE, vector_offset(slot)?, vector(source)?);
            }
            Op::LoadVectorMemory { vector: destination, address, region } => {
                let (mask, at) = vector_access(region)?;
                assembler.mov(SCRATCH, register(address)?);
                assembler.and_immediate(SCRATCH, mask);
                assembler.load_vector_indexed(vector(destination)?, at);
            }
            Op::StoreVectorMemory { address, vector: source, region } => {
                let (mask, at) = vector_access(region)?;
                assembler.mov(SCRATCH, register(address)?);
                assembler.and_immediate(SCRATCH, mask);
                assembler.store_vector_indexed(at, vector(source)?);
            }
            // The vector operations below write only vector registers,
            // xmm0 and the temporaries named.
            Op::MoveVector(destination, source) => {
                assembler.move_vector(vector(destination)?, vector(source)?);
            }
            Op::Lanes(operation, destination, source) => {
                // (SSE4.1 comes with SSSE3, which has the byte shuffle.)
                if operation == Lanes::ShuffleBytes && !has_sse41() {
                    return Err(Error::UnsupportedHost);
                }
                assembler.packed(operation.packed(), vector(destination)?, vector(source)?);
            }
            Op::LaneShift(kind, target, bits) => {
                if bits >= 32 {
                    return Err(Error::BadLane(bits));
                }
                assembler.lane_shift(kind.shift(), vector(target)?, bits);
            }
            Op::HalfShift(kind, target, bits) => {
                if bits >= 16 {
                    return Err(Error::BadLane(bits));
                }
                assembler.half_shift(kind.shift(), vector(target)?, bits);
            }
            Op::ShuffleHalves(destination, source, order) => {
                assembler.shuffle_halves(vector(destination)?, vector(source)?, order);
            }
            Op::Shuffle(destination, source, order) => {
                assembler.shuffle(vector(destination)?, vector(source)?, order);
            }
            Op::Blend(destination, source, lanes) => {
                if !has_sse41() {
                    return Err(Error::UnsupportedHost);
                }
                assembler.blend(vector(destination)?, vector(source)?, lanes);
            }
            Op::Splat(destination, temp) => {
                let destination = vector(destination)?;
                assembler.vector_from(destination, register(temp)?);
                assembler.shuffle(destination, destination, 0);
            }
            Op::SignMask(temp, source) => assembler.sign_mask(register(temp)?, vector(source)?),
            Op::ByteMask(temp, source) => assembler.byte_mask(register(temp)?, vector(source)?),
            Op::Extract(temp, source, lane) => {
                if lane >= 4 {
                    return Err(Error::BadLane(lane));
                }
                assembler.shuffle(SCRATCH_VECTOR, vector(source)?, lane);
                assembler.lane_zero(register(temp)?, SCRATCH_VECTOR);
            }
            Op::Label(label) => {
                let label = target(&mut assembler, label);
                assembler.bind(label);
            }
            Op::Jump(label) => {
                let label = target(&mut assembler, label);
                assembler.jump(label);
            }
            Op::JumpIfZero(temp, label) | Op::JumpIfNotZero(temp, label) => {
                let register = register(temp)?;
                let label = target(&mut assembler, label);
                let condition = if matches!(op, Op::JumpIfZero(..)) {
                    Condition::Zero
                } else {
                    Condition::NotZero
                };
                assembler.alu(Alu::Test, register, register);
                assembler.jump_if(condition, label);
            }
            Op::JumpIfAnySet(temp, mask, label) => {
                let register = register(temp)?;
                let label = target(&mut assembler, label);
                assembler.test_immediate32(register, mask);
                assembler.jump_if(Condition::NotZero, label);
            }
            Op::JumpIfNegative(temp, label) => {
                let register = register(temp)?;
                let label = target(&mut assembler, label);
                assembler.alu(Alu::Test, register, register);
                assembler.jump_if(Condition::Negative, label);
            }
            Op::Return(temp) => {
                let register = register(temp)?;
                if register != Reg::Rax {
                    assembler.mov(Reg::Rax, register);
                }
                assembler.ret();
            }
            Op::Link(value) => {
                let index = links.first + stubs.len();
                let slot = links.address + 8 * index as u64;
                assembler.mov_immediate64(SCRATCH, slot);
                assembler.jump_through(SCRATCH);
                stubs.push(assembler.position());
                assembler.mov_immediate(Reg::Rax, ((index as u64 + 1) << 32) | u64::from(value));
                assembler.ret();
            }
            Op::Dispatch(temp) => {
                // The value goes to `rax` first: a miss, or the miss stub,
                // returns it. `rcx` and `rdx` (a temporary, no longer
                // needed) then address the entry; the key is compared and
                // the jump goes through the entry's code address.
                let value = register(temp)?;
                if value != Reg::Rax {
                    assembler.mov(Reg::Rax, value);
                }
                let mask = i32::try_from((DISPATCH_ENTRIES - 1) << 4).expect("a small table");
                assembler.mov(SCRATCH, Reg::Rax);
                assembler.shift(Shift::Left, SCRATCH, 2);
                assembler.and_immediate(SCRATCH, mask);
                assembler.mov_immediate64(Reg::Rdx, dispatch);
                assembler.alu(Alu::Add, Reg::Rdx, SCRATCH);
                assembler.load(SCRATCH, Reg::Rdx, 8);
                assembler.alu(Alu::Cmp, SCRATCH, Reg::Rax);
                let miss = assembler.label();
                assembler.jump_if(Condition::NotZero, miss);
                assembler.jump_through(Reg::Rdx);
                assembler.bind(miss);
                assembler.ret();
            }
        }
    }
    // Running off the end returns 0 rather than executing what follows.
    assembler.mov_immediate(Reg::Rax, 0);
    assembler.ret();
    let code = assembler.finish().map_err(|error| match error {
        AsmError::UnboundLabel => Error::UnboundLabel,
        AsmError::DuplicateLabel => Error::DuplicateLabel,
    })?;
    Ok(Emitted { code, stubs })
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Temp = Temp(0);
    const B: Temp = Temp(1);
    const C: Temp = Temp(2);

    const fn slots(slots: usize) -> Layout {
        Layout { slots, memory: 0, second: 0 }
    }

    #[test]
    fn rejects_programs_that_could_leave_their_state() {
        let compile =
            |ops: &[Op], layout| emit(ops, layout, Links { address: 0, first: 0 }, 0).map(|_| ());
        assert_eq!(
            compile(&[Op::Load(A, 4)], slots(4)),
            Err(Error::SlotOutOfRange { slot: 4, slots: 4 })
        );
        assert_eq!(
            compile(&[Op::Store(usize::MAX / 4, A)], slots(usize::MAX)),
            Err(Error::SlotOutOfRange { slot: usize::MAX / 4, slots: usize::MAX }),
            "the offset does not fit the instruction"
        );
        let table = |base, len| Op::LoadIndexed { temp: A, base, len, index: B };
        assert_eq!(
            compile(&[table(2, 4)], slots(5)),
            Err(Error::SlotOutOfRange { slot: 5, slots: 5 })
        );
        assert_eq!(compile(&[table(0, 3)], slots(5)), Err(Error::BadTableLength(3)));
        assert_eq!(compile(&[table(1, 4)], slots(5)), Ok(()));
        let load = Op::LoadMemory {
            temp: A,
            address: B,
            width: Width::Double,
            signed: false,
            region: Region::Main,
        };
        assert_eq!(compile(&[load], slots(0)), Err(Error::BadMemorySize(0)), "no memory");
        assert_eq!(
            compile(&[], Layout { slots: 0, memory: 24, second: 0 }),
            Err(Error::BadMemorySize(24))
        );
        assert_eq!(compile(&[Op::Const(Temp(11), 0)], slots(1)), Err(Error::NoSuchTemp(11)));
        assert_eq!(compile(&[Op::ShiftLeft(A, 64)], slots(1)), Err(Error::ShiftTooLong(64)));
        assert_eq!(compile(&[Op::Jump(Label(1))], slots(1)), Err(Error::UnboundLabel));
        let twice = [Op::Label(Label(1)), Op::Label(Label(1))];
        assert_eq!(compile(&twice, slots(1)), Err(Error::DuplicateLabel));
    }

    #[cfg(target_arch = "x86_64")]
    mod native {
        use super::*;

        /// Runs `ops` on no state and returns the result.
        fn result(ops: &[Op]) -> u64 {
            Block::compile(ops, slots(0)).unwrap().run(&mut [], &mut [], &mut [])
        }

        #[test]
        fn computes_on_the_state_and_returns_a_value() {
            let ops =
                [Op::Load(A, 0), Op::Load(B, 1), Op::Add(A, B), Op::Store(2, A), Op::Return(B)];
            let block = Block::compile(&ops, slots(3)).unwrap();
            let mut state = [40, 2, 0, 99];
            assert_eq!(block.run(&mut state, &mut [], &mut []), 2);
            assert_eq!(state, [40, 2, 42, 99], "slot 3 is outside the block and untouched");
            assert_eq!(block.layout(), slots(3));
        }

        #[test]
        fn every_operation_matches_rust_arithmetic() {
            let (x, y) = (0xfedc_ba98_7654_3210u64, 0x0123_4567_89ab_cdefu64);
            type Binary = fn(Temp, Temp) -> Op;
            let binary: [(Binary, u64); 8] = [
                (Op::Add, x.wrapping_add(y)),
                (Op::Sub, x.wrapping_sub(y)),
                (Op::Mul, x.wrapping_mul(y)),
                (Op::And, x & y),
                (Op::Or, x | y),
                (Op::Xor, x ^ y),
                (Op::SetLess, 1),
                (Op::SetLessUnsigned, 0),
            ];
            for (op, expected) in binary {
                assert_eq!(
                    result(&[Op::Const(A, x), Op::Const(B, y), op(A, B), Op::Return(A)]),
                    expected
                );
            }
            type ByConstant = fn(Temp, u8) -> Op;
            let shifts: [(ByConstant, u8, u64); 4] = [
                (Op::ShiftLeft, 12, x << 12),
                (Op::ShiftRight, 12, x >> 12),
                (Op::ShiftRightArithmetic, 12, ((x as i64) >> 12) as u64),
                (Op::ShiftRightArithmetic, 63, u64::MAX),
            ];
            for (op, bits, expected) in shifts {
                assert_eq!(result(&[Op::Const(C, x), op(C, bits), Op::Return(C)]), expected);
            }
            // Counts wrap to 6 bits; the count temporary is left alone.
            let by: [(Binary, u64); 3] = [
                (Op::ShiftLeftBy, x << 12),
                (Op::ShiftRightBy, x >> 12),
                (Op::ShiftRightArithmeticBy, ((x as i64) >> 12) as u64),
            ];
            for (op, expected) in by {
                let ops = [
                    Op::Const(A, x),
                    Op::Const(B, 64 + 12),
                    op(A, B),
                    Op::Sub(A, B),
                    Op::Return(A),
                ];
                assert_eq!(result(&ops), expected.wrapping_sub(76));
            }
            assert_eq!(result(&[Op::Const(A, x), Op::SignExtend32(A), Op::Return(A)]), 0x7654_3210);
            assert_eq!(
                result(&[Op::Const(A, y), Op::SignExtend32(A), Op::Return(A)]),
                0xffff_ffff_89ab_cdef
            );
            assert_eq!(result(&[Op::Const(A, y), Op::ZeroExtend32(A), Op::Return(A)]), 0x89ab_cdef);
            for (a, b, less, below) in
                [(1u64, 2u64, 1, 1), (2, 1, 0, 0), (u64::MAX, 0, 1, 0), (3, 3, 0, 0)]
            {
                let compare = |op: Binary| {
                    result(&[Op::Const(A, a), Op::Const(B, b), op(A, B), Op::Return(A)])
                };
                assert_eq!(
                    (compare(Op::SetLess), compare(Op::SetLessUnsigned)),
                    (less, below),
                    "{a} vs {b}"
                );
            }
        }

        #[test]
        fn every_temporary_is_a_distinct_register() {
            // Fill all of them, then store them: none may clobber another
            // (or the state pointer).
            let last = TEMPS as u8 - 1;
            let temps = (0..TEMPS as u8).map(Temp);
            let mut ops: Vec<Op> =
                temps.clone().map(|t| Op::Const(t, 0x1_0000_0001 * (u64::from(t.0) + 1))).collect();
            ops.extend(temps.clone().map(|t| Op::Store(usize::from(t.0), t)));
            ops.extend(temps.clone().map(|t| Op::Move(t, Temp(last - t.0))));
            ops.extend(temps.map(|t| Op::Store(TEMPS + usize::from(t.0), t)));
            let mut state = [0; 2 * TEMPS];
            Block::compile(&ops, slots(2 * TEMPS)).unwrap().run(&mut state, &mut [], &mut []);
            let value = |n: u64| 0x1_0000_0001 * (n + 1);
            let expected: Vec<u64> =
                (0..11).map(value).chain([10, 9, 8, 7, 6, 5, 6, 7, 8, 9, 10].map(value)).collect();
            assert_eq!(state.to_vec(), expected);
        }

        #[test]
        fn immediates_are_sign_extended_and_tests_choose_the_path() {
            for start in [0, 1, 6, 0xffff_ffff, 1 << 40, 1 << 63, u64::MAX] {
                let (clear, positive) = (Label(1), Label(2));
                let ops = [
                    Op::Load(A, 0),
                    Op::Move(B, A),
                    Op::AddImmediate(B, -3),
                    Op::Store(1, B),
                    Op::Move(B, A),
                    Op::AndImmediate(B, -4),
                    Op::Store(2, B),
                    Op::Move(B, A),
                    Op::OrImmediate(B, 0x70),
                    Op::Store(3, B),
                    Op::Move(B, A),
                    Op::XorImmediate(B, -1),
                    Op::Store(4, B),
                    Op::Const(B, 1),
                    Op::JumpIfAnySet(A, 6, clear),
                    Op::Const(B, 0),
                    Op::Label(clear),
                    Op::Store(5, B),
                    Op::Const(B, 1),
                    Op::JumpIfNegative(A, positive),
                    Op::Const(B, 0),
                    Op::Label(positive),
                    Op::Store(6, B),
                ];
                let mut state = [start, 0, 0, 0, 0, 0, 0];
                Block::compile(&ops, slots(7)).unwrap().run(&mut state, &mut [], &mut []);
                let expected = [
                    start,
                    start.wrapping_sub(3),
                    start & !3,
                    start | 0x70,
                    !start,
                    u64::from(start & 6 != 0),
                    start >> 63,
                ];
                assert_eq!(state, expected, "{start:#x}");
            }
        }

        #[test]
        fn tables_and_memory_wrap_to_their_size() {
            let mut state = [0, 10, 11, 12, 13, 0];
            let ops = [
                Op::Load(B, 0),
                Op::LoadIndexed { temp: A, base: 1, len: 4, index: B },
                Op::Store(5, A),
            ];
            let block = Block::compile(&ops, slots(6)).unwrap();
            for (index, expected) in [(0, 10), (3, 13), (6, 12), (u64::MAX, 13)] {
                state[0] = index;
                block.run(&mut state, &mut [], &mut []);
                assert_eq!(state[5], expected, "index {index}");
            }

            let layout = Layout { slots: 0, memory: 16, second: 0 };
            let mut memory = [0u8; 16];
            let store = |address: u64, value: u64, width| {
                let ops = [
                    Op::Const(A, address),
                    Op::Const(B, value),
                    Op::StoreMemory { address: A, value: B, width, region: Region::Main },
                ];
                Block::compile(&ops, layout).unwrap()
            };
            store(17, 0x1122_3344_5566_7788, Width::Byte).run(&mut [], &mut memory, &mut []);
            assert_eq!(memory[1], 0x88, "wrapped to 1");
            store(0x1f, u64::MAX, Width::Double).run(&mut [], &mut memory, &mut []);
            assert_eq!(memory[8..], [0xff; 8], "wrapped and rounded down to 8");
            store(4, 0x8000_0001, Width::Word).run(&mut [], &mut memory, &mut []);
            store(2, 0xfffe, Width::Half).run(&mut [], &mut memory, &mut []);
            let mut load = |address: u64, width, signed| {
                let ops = [
                    Op::Const(B, address),
                    Op::LoadMemory { temp: A, address: B, width, signed, region: Region::Main },
                    Op::Return(A),
                ];
                Block::compile(&ops, layout).unwrap().run(&mut [], &mut memory, &mut [])
            };
            assert_eq!(load(4, Width::Word, true), 0xffff_ffff_8000_0001);
            assert_eq!(load(4, Width::Word, false), 0x8000_0001);
            assert_eq!(load(2, Width::Half, true), u64::MAX - 1);
            assert_eq!(load(3, Width::Half, false), 0xfffe, "rounded down to 2");
            assert_eq!(load(1, Width::Byte, true), 0xffff_ffff_ffff_ff88);
            assert_eq!(load(0, Width::Double, false), 0x8000_0001_fffe_8800);
        }

        #[test]
        fn loops_and_conditions() {
            // state[1] = sum of 1..=state[0]; returns 7 if the sum is zero.
            let (top, done, zero) = (Label(0), Label(1), Label(2));
            let ops = [
                Op::Load(A, 0),
                Op::Const(B, 0),
                Op::Const(C, 1),
                Op::Label(top),
                Op::JumpIfZero(A, done),
                Op::Add(B, A),
                Op::Sub(A, C),
                Op::Jump(top),
                Op::Label(done),
                Op::Store(1, B),
                Op::JumpIfNotZero(B, zero),
                Op::Const(A, 7),
                Op::Return(A),
                Op::Label(zero),
            ];
            let block = Block::compile(&ops, slots(2)).unwrap();
            let mut state = [100_000, 0];
            assert_eq!(block.run(&mut state, &mut [], &mut []), 0, "running off the end returns 0");
            assert_eq!(state[1], 100_000 * 100_001 / 2);
            let mut state = [0, 5];
            assert_eq!((block.run(&mut state, &mut [], &mut []), state[1]), (7, 0));
        }

        #[test]
        fn an_arena_holds_many_blocks_until_cleared() {
            let mut arena = Arena::new(4096).unwrap();
            let ids: Vec<BlockId> = (0..200u64)
                .map(|n| arena.add(&[Op::Const(A, n), Op::Return(A)], slots(0)).unwrap())
                .collect();
            assert_eq!(arena.len(), 200);
            let results: Vec<u64> =
                ids.iter().map(|&id| arena.run(id, &mut [], &mut [], &mut [])).collect();
            assert_eq!(results, (0..200).collect::<Vec<_>>());
            let mut full = arena.add(&[Op::Return(A)], slots(0));
            while full.is_ok() {
                full = arena.add(&[Op::Return(A)], slots(0));
            }
            assert_eq!(full, Err(Error::Full));
            arena.clear();
            assert!(arena.is_empty());
            let id = arena.add(&[Op::Const(A, 5), Op::Return(A)], slots(0)).unwrap();
            assert_eq!(arena.run(id, &mut [], &mut [], &mut []), 5);
        }

        #[test]
        fn linked_exits_continue_in_other_blocks() {
            let mut arena = Arena::new(4096).unwrap();
            // Each block adds its number to slot 0, then leaves through a
            // link exit returning 10 + its number.
            let block = |arena: &mut Arena, n: u64| {
                let ops = [
                    Op::Load(A, 0),
                    Op::Const(B, n),
                    Op::Add(A, B),
                    Op::Store(0, A),
                    Op::Link(10 + n as u32),
                ];
                arena.add(&ops, slots(1)).unwrap()
            };
            let (first, second) = (block(&mut arena, 1), block(&mut arena, 2));
            let mut state = [0];
            let result = arena.run(first, &mut state, &mut [], &mut []);
            assert_eq!((result as u32, state[0]), (11, 1), "unlinked: returns");
            let exit = arena.returned_link(result).unwrap();
            assert_eq!(arena.returned_link(11), None);

            arena.link(exit, second);
            let result = arena.run(first, &mut state, &mut [], &mut []);
            assert_eq!((result as u32, state[0]), (12, 4), "ran on into the second block");
            assert_ne!(arena.returned_link(result), Some(exit));
            assert_eq!(result >> 63, 0);

            arena.unlink(exit);
            assert_eq!(arena.run(first, &mut state, &mut [], &mut []) as u32, 11);

            // A block linked to itself loops until it returns some other
            // way.
            let (top, done) = (Label(0), Label(1));
            let countdown = [
                Op::Label(top),
                Op::Load(A, 0),
                Op::JumpIfZero(A, done),
                Op::Const(B, 1),
                Op::Sub(A, B),
                Op::Store(0, A),
                Op::Link(0),
                Op::Label(done),
                Op::Const(A, 99),
                Op::Return(A),
            ];
            let looping = arena.add(&countdown, slots(1)).unwrap();
            let mut state = [5];
            let exit =
                arena.returned_link(arena.run(looping, &mut state, &mut [], &mut [])).unwrap();
            arena.link(exit, looping);
            assert_eq!((arena.run(looping, &mut state, &mut [], &mut []), state[0]), (99, 0));
        }

        #[test]
        #[should_panic(expected = "linked blocks work on the same layout")]
        fn links_join_blocks_of_one_layout() {
            let mut arena = Arena::new(4096).unwrap();
            let from = arena.add(&[Op::Link(0)], slots(1)).unwrap();
            let to = arena.add(&[], slots(2)).unwrap();
            let exit = arena.returned_link(arena.run(from, &mut [0], &mut [], &mut [])).unwrap();
            arena.link(exit, to);
        }

        #[test]
        fn dispatch_exits_run_the_block_registered_under_their_value() {
            let mut arena = Arena::new(4096).unwrap();
            // Adds slot 1 to slot 0, then dispatches on slot 2.
            let from = [
                Op::Load(A, 0),
                Op::Load(B, 1),
                Op::Add(A, B),
                Op::Store(0, A),
                Op::Load(C, 2),
                Op::Dispatch(C),
            ];
            let from = arena.add(&from, slots(3)).unwrap();
            // Doubles slot 0 and returns 77.
            let to =
                [Op::Load(A, 0), Op::Add(A, A), Op::Store(0, A), Op::Const(B, 77), Op::Return(B)];
            let to = arena.add(&to, slots(3)).unwrap();
            let run = |arena: &Arena, key: u64| {
                let mut state = [1, 2, key];
                let result = arena.run(from, &mut state, &mut [], &mut []);
                (result, state[0])
            };
            for key in [0x1000, 0, 0x1000 + 4 * DISPATCH_ENTRIES as u64] {
                assert_eq!(run(&arena, key), (key, 3), "nothing registered: returns {key:#x}");
            }
            arena.set_dispatch(0x1000, Some(to));
            assert_eq!(run(&arena, 0x1000), (77, 6), "ran on into the registered block");
            let alias = 0x1000 + 4 * DISPATCH_ENTRIES as u64;
            assert_eq!(run(&arena, alias), (alias, 3), "same entry, other key");
            arena.set_dispatch(0, Some(to));
            assert_eq!(run(&arena, 0), (77, 6), "key 0 works too");
            arena.set_dispatch(alias, Some(to));
            assert_eq!(run(&arena, alias), (77, 6));
            assert_eq!(run(&arena, 0x1000), (0x1000, 3), "replaced by the other key");
            arena.set_dispatch(0x1000, None);
            assert_eq!(run(&arena, alias), (77, 6), "another key's removal leaves it");
            arena.set_dispatch(alias, None);
            assert_eq!(run(&arena, alias), (alias, 3), "removed");
            arena.set_dispatch(0, None);
            assert_eq!(run(&arena, 0), (0, 3), "removed");
            arena.set_dispatch(0x1000, Some(to));
            arena.clear_dispatch();
            assert_eq!(run(&arena, 0x1000), (0x1000, 3), "table emptied");
            arena.set_dispatch(0x1000, Some(to));
            arena.clear();
            let from = arena.add(&[Op::Load(C, 2), Op::Dispatch(C)], slots(3)).unwrap();
            let result = arena.run(from, &mut [0, 0, 0x1000], &mut [], &mut []);
            assert_eq!(result, 0x1000, "a cleared arena's table is empty");
        }

        #[test]
        fn dispatch_keeps_to_one_layout() {
            let mut arena = Arena::new(4096).unwrap();
            arena.add(&[Op::Dispatch(A)], slots(1)).unwrap();
            assert_eq!(arena.add(&[Op::Dispatch(A)], slots(2)), Err(Error::DispatchLayout));
            assert!(arena.add(&[Op::Return(A)], slots(2)).is_ok(), "other blocks may differ");
        }

        #[test]
        #[should_panic(expected = "dispatched blocks work on the dispatching layout")]
        fn dispatched_blocks_keep_to_the_layout() {
            let mut arena = Arena::new(4096).unwrap();
            arena.add(&[Op::Dispatch(A)], slots(1)).unwrap();
            let other = arena.add(&[], slots(2)).unwrap();
            arena.set_dispatch(0, Some(other));
        }

        #[test]
        #[should_panic(expected = "the link belongs to this arena")]
        fn cleared_links_are_refused() {
            let mut arena = Arena::new(4096).unwrap();
            let from = arena.add(&[Op::Link(0)], slots(0)).unwrap();
            let exit = arena.returned_link(arena.run(from, &mut [], &mut [], &mut [])).unwrap();
            arena.clear();
            arena.unlink(exit);
        }

        #[test]
        #[should_panic(expected = "the block belongs to this arena")]
        fn cleared_blocks_cannot_run() {
            let mut arena = Arena::new(64).unwrap();
            let id = arena.add(&[], slots(0)).unwrap();
            arena.clear();
            arena.run(id, &mut [], &mut [], &mut []);
        }

        #[test]
        fn arenas_can_move_between_threads() {
            let mut arena = Arena::new(4096).unwrap();
            let ids: Vec<BlockId> = (0..50u64)
                .map(|n| arena.add(&[Op::Const(A, n), Op::Return(A)], slots(0)).unwrap())
                .collect();
            let results = std::thread::spawn(move || {
                ids.iter().map(|&id| arena.run(id, &mut [], &mut [], &mut [])).collect::<Vec<_>>()
            });
            assert_eq!(results.join().unwrap(), (0..50).collect::<Vec<_>>());
        }

        #[test]
        fn float_operations_round_as_rust_does() {
            let ops = |op: fn(Temp, Temp) -> Op| {
                Block::compile(&[Op::Load(A, 0), Op::Load(B, 1), op(A, B), Op::Return(A)], slots(2))
                    .unwrap()
            };
            let (add, sub, mul) = (ops(Op::FloatAdd), ops(Op::FloatSub), ops(Op::FloatMul));
            let (div, sqrt) = (ops(Op::FloatDiv), ops(Op::FloatSqrt));
            let mut values = vec![
                0.0,
                -0.0,
                1.0,
                f64::from(f32::MAX),
                f64::from(f32::MIN_POSITIVE),
                1.0 + f64::EPSILON,
                3.0f64.powi(-30),
                1e300,
                f64::MAX,
            ];
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            for _ in 0..200 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                // Products and sums of f32s, as the EE makes them.
                values.push(f64::from(f32::from_bits(state as u32 & 0xbfff_ffff)));
            }
            for &x in &values {
                for &y in &values {
                    let run = |block: &Block| {
                        f64::from_bits(block.run(&mut [x.to_bits(), y.to_bits()], &mut [], &mut []))
                    };
                    assert_eq!(run(&add).to_bits(), (x + y).to_bits(), "{x} + {y}");
                    assert_eq!(run(&sub).to_bits(), (x - y).to_bits(), "{x} - {y}");
                    assert_eq!(run(&mul).to_bits(), (x * y).to_bits(), "{x} * {y}");
                    let same =
                        |a: f64, b: f64| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
                    assert!(same(run(&div), x / y), "{x} / {y}");
                    assert!(same(run(&sqrt), y.sqrt()), "sqrt {y}");
                }
            }
        }

        #[test]
        fn integers_convert_to_floats_and_back() {
            let one = |op: fn(Temp) -> Op| {
                Block::compile(&[Op::Load(C, 0), op(C), Op::Return(C)], slots(1)).unwrap()
            };
            let (to, from) = (one(Op::IntToFloat), one(Op::FloatToInt));
            for x in [0, 1, -1, 0xffff_ffff, i64::from(i32::MIN), (1 << 53) + 1, i64::MIN] {
                let float = to.run(&mut [x as u64], &mut [], &mut []);
                assert_eq!(float, (x as f64).to_bits(), "{x}");
                assert_eq!(from.run(&mut [float], &mut [], &mut []) as i64, x as f64 as i64);
            }
            for (x, expected) in [(2.99, 2), (-2.99, -2), (1e300, i64::MIN), (f64::NAN, i64::MIN)] {
                assert_eq!(from.run(&mut [f64::to_bits(x)], &mut [], &mut []) as i64, expected);
            }
        }

        /// Four lanes from two slots, lane 0 lowest.
        fn lanes(slots: &[u64]) -> [u32; 4] {
            [slots[0] as u32, (slots[0] >> 32) as u32, slots[1] as u32, (slots[1] >> 32) as u32]
        }

        fn slots_of(lanes: [u32; 4]) -> [u64; 2] {
            [
                u64::from(lanes[0]) | u64::from(lanes[1]) << 32,
                u64::from(lanes[2]) | u64::from(lanes[3]) << 32,
            ]
        }

        /// Bit patterns that reach every class of `f32` and both signs.
        fn patterns() -> Vec<u32> {
            let mut values = vec![
                0,
                1,
                0x007f_ffff,
                0x0080_0000,
                0x3f80_0000,
                0x4b00_0000,
                0x4f00_0000,
                0x7f7f_ffff,
                0x7f80_0000,
                0x7fc0_0000,
            ];
            let mut state = 0x9e37_79b9_u32;
            for _ in 0..120 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                values.push(state);
            }
            values.iter().flat_map(|&v| [v & 0x7fff_ffff, v | 0x8000_0000]).collect()
        }

        #[test]
        fn lane_operations_match_rust() {
            const V: Vector = Vector(0);
            const W: Vector = Vector(13);
            let two = |operation: Lanes| {
                let ops = [
                    Op::LoadVector(V, 0),
                    Op::LoadVector(W, 2),
                    Op::Lanes(operation, W, V),
                    Op::StoreVector(4, W),
                ];
                Block::compile(&ops, slots(6)).unwrap()
            };
            fn float(a: u32, b: u32, f: fn(f32, f32) -> f32) -> u32 {
                f(f32::from_bits(a), f32::from_bits(b)).to_bits()
            }
            type Reference = fn(u32, u32) -> u32;
            let cases: [(Lanes, Reference); 15] = [
                (Lanes::FloatAdd, |w, v| float(w, v, |a, b| a + b)),
                (Lanes::FloatSub, |w, v| float(w, v, |a, b| a - b)),
                (Lanes::FloatMul, |w, v| float(w, v, |a, b| a * b)),
                (Lanes::FloatDiv, |w, v| float(w, v, |a, b| a / b)),
                (Lanes::FloatSqrt, |_, v| f32::from_bits(v).sqrt().to_bits()),
                (Lanes::And, |w, v| w & v),
                (Lanes::AndNot, |w, v| !w & v),
                (Lanes::Or, |w, v| w | v),
                (Lanes::Xor, |w, v| w ^ v),
                (Lanes::Add, u32::wrapping_add),
                (Lanes::Sub, u32::wrapping_sub),
                (Lanes::Equal, |w, v| if w == v { u32::MAX } else { 0 }),
                (Lanes::Greater, |w, v| if (w as i32) > (v as i32) { u32::MAX } else { 0 }),
                (Lanes::FloatToInt, |_, v| {
                    let x = f32::from_bits(v);
                    let fits = x > -2_147_483_904.0 && x < 2_147_483_648.0;
                    if fits { x as i32 as u32 } else { 0x8000_0000 }
                }),
                (Lanes::IntToFloat, |_, v| (v as i32 as f32).to_bits()),
            ];
            let values = patterns();
            for (operation, reference) in cases {
                let block = two(operation);
                for chunk in values.chunks_exact(4) {
                    let v: [u32; 4] = chunk.try_into().unwrap();
                    let w = [v[3], v[0], v[2] ^ 0x8000_0000, v[1].rotate_left(7)];
                    let mut state = [0; 6];
                    state[..2].copy_from_slice(&slots_of(v));
                    state[2..4].copy_from_slice(&slots_of(w));
                    block.run(&mut state, &mut [], &mut []);
                    let got = lanes(&state[4..]);
                    for k in 0..4 {
                        let want = reference(w[k], v[k]);
                        let nan = |x: u32| f32::from_bits(x).is_nan();
                        // NaN results: only their being NaN is specified.
                        if nan(want) {
                            assert!(nan(got[k]), "{operation:?} {:#x} {:#x}", w[k], v[k]);
                        } else {
                            assert_eq!(got[k], want, "{operation:?} {:#x} {:#x}", w[k], v[k]);
                        }
                    }
                }
            }
        }

        #[test]
        fn byte_and_half_operations_match_rust() {
            const V: Vector = Vector(1);
            const W: Vector = Vector(12);
            fn bytes(f: fn(u8, u8) -> u8, w: [u8; 16], v: [u8; 16]) -> [u8; 16] {
                std::array::from_fn(|k| f(w[k], v[k]))
            }
            fn halves(f: fn(u16, u16) -> u16, w: [u8; 16], v: [u8; 16]) -> [u8; 16] {
                let half = |x: [u8; 16], k: usize| u16::from_le_bytes([x[k & !1], x[k | 1]]);
                std::array::from_fn(|k| f(half(w, k), half(v, k)).to_le_bytes()[k & 1])
            }
            /// Elements of `size` bytes from `from` on, `w`'s in the even
            /// places.
            fn interleave(size: usize, from: usize, w: [u8; 16], v: [u8; 16]) -> [u8; 16] {
                std::array::from_fn(|k| {
                    let (element, byte) = (k / size, k % size);
                    let source = if element % 2 == 0 { w } else { v };
                    source[from + element / 2 * size + byte]
                })
            }
            type Reference = Box<dyn Fn([u8; 16], [u8; 16]) -> [u8; 16]>;
            let b = |f: fn(u8, u8) -> u8| -> Reference { Box::new(move |w, v| bytes(f, w, v)) };
            let h = |f: fn(u16, u16) -> u16| -> Reference { Box::new(move |w, v| halves(f, w, v)) };
            let i =
                |size, from| -> Reference { Box::new(move |w, v| interleave(size, from, w, v)) };
            let cases: Vec<(Lanes, Reference)> = vec![
                (Lanes::AddBytes, b(u8::wrapping_add)),
                (Lanes::SubBytes, b(u8::wrapping_sub)),
                (Lanes::AddBytesUnsigned, b(u8::saturating_add)),
                (Lanes::SubBytesUnsigned, b(u8::saturating_sub)),
                (Lanes::AddBytesSigned, b(|w, v| (w as i8).saturating_add(v as i8) as u8)),
                (Lanes::SubBytesSigned, b(|w, v| (w as i8).saturating_sub(v as i8) as u8)),
                (Lanes::EqualBytes, b(|w, v| if w == v { 0xff } else { 0 })),
                (Lanes::GreaterBytes, b(|w, v| if w as i8 > v as i8 { 0xff } else { 0 })),
                (Lanes::AddHalves, h(u16::wrapping_add)),
                (Lanes::SubHalves, h(u16::wrapping_sub)),
                (Lanes::AddHalvesUnsigned, h(u16::saturating_add)),
                (Lanes::SubHalvesUnsigned, h(u16::saturating_sub)),
                (Lanes::AddHalvesSigned, h(|w, v| (w as i16).saturating_add(v as i16) as u16)),
                (Lanes::SubHalvesSigned, h(|w, v| (w as i16).saturating_sub(v as i16) as u16)),
                (Lanes::EqualHalves, h(|w, v| if w == v { 0xffff } else { 0 })),
                (Lanes::GreaterHalves, h(|w, v| if w as i16 > v as i16 { 0xffff } else { 0 })),
                (Lanes::MaxHalves, h(|w, v| (w as i16).max(v as i16) as u16)),
                (Lanes::MinHalves, h(|w, v| (w as i16).min(v as i16) as u16)),
                (Lanes::InterleaveLowBytes, i(1, 0)),
                (Lanes::InterleaveLowHalves, i(2, 0)),
                (Lanes::InterleaveLowWords, i(4, 0)),
                (Lanes::InterleaveLowDoubles, i(8, 0)),
                (Lanes::InterleaveHighBytes, i(1, 8)),
                (Lanes::InterleaveHighHalves, i(2, 8)),
                (Lanes::InterleaveHighWords, i(4, 8)),
                (Lanes::InterleaveHighDoubles, i(8, 8)),
                (
                    Lanes::PackBytesUnsigned,
                    Box::new(|w, v| {
                        std::array::from_fn(|k| {
                            let (from, k) = if k < 8 { (w, k) } else { (v, k - 8) };
                            i16::from_le_bytes([from[2 * k], from[2 * k + 1]]).clamp(0, 255) as u8
                        })
                    }),
                ),
            ];
            let to_slots = |x: [u8; 16]| {
                let x = u128::from_le_bytes(x);
                [x as u64, (x >> 64) as u64]
            };
            let mut inputs = vec![
                ([0x80; 16], [0x7f; 16]),
                ([0x7f; 16], [0x80; 16]),
                ([0xff; 16], [0xff; 16]),
                ([0; 16], [1; 16]),
            ];
            let mut seed = 0x9e37_79b9_7f4a_7c15_u128;
            for _ in 0..64 {
                seed = seed.wrapping_mul(0x2360_ed05_1fc6_5da4_4385_df64_9fcc_f645) + 1;
                let w = (seed ^ (seed >> 61)).to_le_bytes();
                let mut v = w;
                v.rotate_left(5);
                v[3] = w[3];
                inputs.push((w, v));
            }
            for (operation, reference) in cases {
                let ops = [
                    Op::LoadVector(W, 0),
                    Op::LoadVector(V, 2),
                    Op::Lanes(operation, W, V),
                    Op::StoreVector(4, W),
                ];
                let block = Block::compile(&ops, slots(6)).unwrap();
                for &(w, v) in &inputs {
                    let ([a, b], [c, d]) = (to_slots(w), to_slots(v));
                    let mut state = [a, b, c, d, 0, 0];
                    block.run(&mut state, &mut [], &mut []);
                    assert_eq!(
                        state[4..],
                        to_slots(reference(w, v)),
                        "{operation:?} {w:x?} {v:x?}"
                    );
                }
            }

            // Shifts of halves and a shuffle within each half.
            let mut ops = vec![Op::LoadVector(V, 0)];
            let kinds = [LaneShiftKind::Left, LaneShiftKind::Right, LaneShiftKind::RightArithmetic];
            for (n, kind) in kinds.into_iter().enumerate() {
                ops.extend([Op::MoveVector(W, V), Op::HalfShift(kind, W, 5)]);
                ops.push(Op::StoreVector(2 + 2 * n, W));
            }
            ops.extend([Op::ShuffleHalves(W, V, 0b11_00_01_10), Op::StoreVector(8, W)]);
            let block = Block::compile(&ops, slots(10)).unwrap();
            let value: [u16; 8] = [0x8001, 0x7fff, 0xffff, 0x1234, 0, 0xfedc, 0x0020, 0x8000];
            let quad = |h: [u16; 8]| {
                let mut out = [0; 16];
                for (k, h) in h.into_iter().enumerate() {
                    out[2 * k..2 * k + 2].copy_from_slice(&h.to_le_bytes());
                }
                to_slots(out)
            };
            let mut state = [0; 10];
            state[..2].copy_from_slice(&quad(value));
            block.run(&mut state, &mut [], &mut []);
            assert_eq!(state[2..4], quad(value.map(|h| h << 5)));
            assert_eq!(state[4..6], quad(value.map(|h| h >> 5)));
            assert_eq!(state[6..8], quad(value.map(|h| ((h as i16) >> 5) as u16)));
            let shuffled = [2, 1, 0, 3, 6, 5, 4, 7].map(|k: usize| value[k]);
            assert_eq!(state[8..], quad(shuffled));
            let long = Op::HalfShift(LaneShiftKind::Left, V, 16);
            assert_eq!(Block::compile(&[long], slots(0)).unwrap_err(), Error::BadLane(16));
        }

        #[test]
        fn shifts_shuffles_blends_and_lanes_to_temporaries() {
            const V: Vector = Vector(2);
            const W: Vector = Vector(9);
            let v = [0x8000_0001, 0x1234_5678, 0xffff_0000, 0x7fff_ffff];
            let mut ops = vec![Op::LoadVector(V, 0)];
            // Slots 2..: each a vector result of two slots.
            let shifts = [
                (LaneShiftKind::Left, 4),
                (LaneShiftKind::Right, 31),
                (LaneShiftKind::RightArithmetic, 31),
            ];
            for (n, &(kind, count)) in shifts.iter().enumerate() {
                ops.extend([Op::MoveVector(W, V), Op::LaneShift(kind, W, count)]);
                ops.push(Op::StoreVector(2 + 2 * n, W));
            }
            // Reversed lanes; lanes 1 and 3 of the reversed vector into v.
            ops.extend([Op::Shuffle(W, V, 0x1b), Op::StoreVector(8, W)]);
            ops.extend([Op::MoveVector(Vector(3), V), Op::Blend(Vector(3), W, 0b1010)]);
            ops.push(Op::StoreVector(10, Vector(3)));
            // Splat of a temporary, the sign mask and every lane.
            ops.extend([Op::Const(A, 0xdead_beef_0000_0007), Op::Splat(W, A)]);
            ops.extend([Op::StoreVector(12, W), Op::SignMask(B, V), Op::Store(14, B)]);
            for lane in 0..4u8 {
                ops.extend([Op::Extract(C, V, lane), Op::Store(15 + usize::from(lane), C)]);
            }
            let block = Block::compile(&ops, slots(19)).unwrap();
            let mut state = [0; 19];
            state[..2].copy_from_slice(&slots_of(v));
            block.run(&mut state, &mut [], &mut []);
            assert_eq!(lanes(&state[2..]), v.map(|x| x << 4));
            assert_eq!(lanes(&state[4..]), v.map(|x| x >> 31));
            assert_eq!(lanes(&state[6..]), v.map(|x| ((x as i32) >> 31) as u32));
            assert_eq!(lanes(&state[8..]), [v[3], v[2], v[1], v[0]]);
            assert_eq!(lanes(&state[10..]), [v[0], v[2], v[2], v[0]]);
            assert_eq!(lanes(&state[12..]), [7; 4]);
            assert_eq!(state[14], 0b0101, "lanes 0 and 2 are negative");
            assert_eq!(state[15..19], v.map(u64::from));
            let bad = |op: Op| Block::compile(&[op], slots(2)).unwrap_err();
            assert_eq!(bad(Op::LoadVector(Vector(14), 0)), Error::NoSuchVector(14));
            assert_eq!(bad(Op::LoadVector(V, 1)), Error::SlotOutOfRange { slot: 2, slots: 2 });
            assert_eq!(bad(Op::LaneShift(LaneShiftKind::Left, V, 32)), Error::BadLane(32));
            assert_eq!(bad(Op::Extract(A, V, 4)), Error::BadLane(4));
        }

        #[test]
        fn vector_memory_accesses_wrap_and_align() {
            const V: Vector = Vector(5);
            let layout = Layout { slots: 2, memory: 64, second: 32 };
            let ops = [
                // memory[16..32] = second[0..16] (from 0x2c: aligned, wrapped).
                Op::Const(A, 0x2c),
                Op::LoadVectorMemory { vector: V, address: A, region: Region::Second },
                Op::Const(A, 0x5f),
                Op::StoreVectorMemory { address: A, vector: V, region: Region::Main },
                Op::LoadVectorMemory { vector: V, address: A, region: Region::Main },
                Op::StoreVector(0, V),
            ];
            let block = Block::compile(&ops, layout).unwrap();
            let mut memory = [0u8; 64];
            let mut second: [u8; 32] = std::array::from_fn(|n| n as u8);
            let mut state = [0; 2];
            block.run(&mut state, &mut memory, &mut second);
            assert_eq!(memory[16..32], second[..16], "0x5f rounded down to 0x50, wrapped to 16");
            assert_eq!(state, slots_of([0x0302_0100, 0x0706_0504, 0x0b0a_0908, 0x0f0e_0d0c]));
            let small = Layout { slots: 2, memory: 8, second: 0 };
            assert_eq!(Block::compile(&ops[2..], small).unwrap_err(), Error::BadMemorySize(8));
        }

        #[test]
        fn the_second_memory_is_its_own_and_wraps_to_its_size() {
            let layout = Layout { slots: 1, memory: 32, second: 16 };
            let ops = [
                // second[5] = 0xab (wrapped from 21), memory[5] = 0xcd.
                Op::Const(A, 21),
                Op::Const(B, 0xab),
                Op::StoreMemory {
                    address: A,
                    value: B,
                    width: Width::Byte,
                    region: Region::Second,
                },
                Op::Const(A, 5),
                Op::Const(B, 0xcd),
                Op::StoreMemory { address: A, value: B, width: Width::Byte, region: Region::Main },
                // state[0] = second[8..16] (from 0x1b, rounded down and wrapped).
                Op::Const(A, 0x1b),
                Op::LoadMemory {
                    temp: B,
                    address: A,
                    width: Width::Double,
                    signed: false,
                    region: Region::Second,
                },
                Op::Store(0, B),
            ];
            let block = Block::compile(&ops, layout).unwrap();
            let (mut state, mut memory, mut second) = ([0], [0u8; 32], [0u8; 16]);
            second[8..].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
            // Many runs: the trampoline keeps the caller's registers.
            for _ in 0..1000 {
                block.run(&mut state, &mut memory, &mut second);
            }
            assert_eq!((second[5], memory[5]), (0xab, 0xcd));
            assert_eq!(memory.iter().filter(|&&b| b != 0).count(), 1, "one byte of memory");
            assert_eq!(state[0], 0x0102_0304_0506_0708);
        }

        #[test]
        fn a_second_memory_access_needs_a_second_memory() {
            let ops = [
                Op::Const(A, 0),
                Op::LoadMemory {
                    temp: B,
                    address: A,
                    width: Width::Byte,
                    signed: false,
                    region: Region::Second,
                },
            ];
            let layout = Layout { slots: 0, memory: 16, second: 0 };
            assert_eq!(Block::compile(&ops, layout).err(), Some(Error::BadMemorySize(0)));
        }

        #[test]
        #[should_panic(expected = "the wrong second memory")]
        fn another_second_memory_is_refused() {
            let layout = Layout { slots: 0, memory: 0, second: 8 };
            Block::compile(&[], layout).unwrap().run(&mut [], &mut [], &mut [0; 16]);
        }

        #[test]
        #[should_panic(expected = "a block for 2 slots was given 1")]
        fn a_short_state_is_refused() {
            Block::compile(&[Op::Load(A, 1)], slots(2)).unwrap().run(&mut [0], &mut [], &mut []);
        }

        #[test]
        #[should_panic(expected = "the wrong memory size")]
        fn other_memory_is_refused() {
            Block::compile(&[], Layout { slots: 0, memory: 8, second: 0 }).unwrap().run(
                &mut [],
                &mut [0; 16],
                &mut [],
            );
        }
    }
}
