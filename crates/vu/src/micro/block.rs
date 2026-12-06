//! Blocks: straight runs of instruction pairs with their timing worked
//! out in advance (recompiler stage 2).
//!
//! A block starts at a micro address and runs to the delay slot of the
//! next branch (or the pair after an E bit, or the end of memory). Its
//! pairs come decoded, and the decisions of the timing model (stalls,
//! which results are written back before each pair) are made once, when
//! the block is compiled, by running the interpreter's own pipeline code
//! on a copy of the state the block is entered with. Those decisions do
//! not depend on any value, only on the pipeline's shape on entry
//! ([`TimingKey`]), so a block is compiled per entry address and key, as
//! PCSX2's microVU does.
//!
//! The pipeline state is kept exactly as the interpreter keeps it, pair by
//! pair, so execution can leave a block after any pair (a kick, the end
//! of the program, the budget, or a branch taken into the block from a
//! delay slot) and go on with the interpreter or another block. A block
//! run to its end leaves the pipeline with the key the compiler computed,
//! so its successor is found by address alone (`links`).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use super::pipeline::{PairTiming, Pipeline, TimingKey};
use super::{DecodeCache, Decoded};
use crate::VuMemory;

/// Pairs a block holds at most.
const MAX_PAIRS: usize = 128;
/// Blocks kept before all are dropped and compiled again.
const MAX_BLOCKS: usize = 4096;
/// Successors a block remembers.
const MAX_LINKS: usize = 4;

/// A compiled block.
#[derive(Clone)]
pub(super) struct Block {
    /// Byte address of the first pair.
    pub(super) pc: u32,
    /// The key the block was compiled for.
    entry: TimingKey,
    /// Micro memory generation the pairs were last checked in.
    generation: u64,
    /// The pairs and their timing.
    pub(super) pairs: Vec<(Decoded, PairTiming)>,
    /// The key the pipeline has after the last pair, if it has one
    /// (checked in debug builds).
    #[cfg(debug_assertions)]
    exit: Option<TimingKey>,
    /// Blocks entered after this one, by their address.
    links: Vec<(u32, usize)>,
    /// Its native code (see `native`).
    pub(super) native: super::native::Code,
}

/// Hashes block keys (`Blocks::index`). The keys are the unit's own
/// addresses and pipeline shapes, never input someone could choose to
/// collide, so the standard library's DoS-resistant SipHash only costs
/// time: it was ~2% of host time in gameplay. Multiply-rotate mixing, as
/// rustc's `FxHasher`, which puts its entropy in the high bits the hash
/// table looks at.
#[derive(Default, Clone, Copy)]
pub(super) struct KeyHasher(u64);

impl KeyHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.add(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    fn write_u128(&mut self, value: u128) {
        self.add(value as u64);
        self.add((value >> 64) as u64);
    }

    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }
}

/// The compiled blocks of one VU.
#[derive(Clone, Default)]
pub(super) struct Blocks {
    list: Vec<Block>,
    index: HashMap<(u32, TimingKey), usize, BuildHasherDefault<KeyHasher>>,
    /// Counts the times the list was emptied (old indices are void).
    epoch: u64,
}

impl std::fmt::Debug for Blocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Blocks({})", self.list.len())
    }
}

impl Blocks {
    /// The block at byte address `pc` for a pipeline in state `pipeline`,
    /// compiled if needed, or `None` if the state has no key.
    pub(super) fn find(
        &mut self,
        pc: u32,
        pipeline: &Pipeline,
        memory: &VuMemory,
        cache: &mut DecodeCache,
    ) -> Option<usize> {
        let key = pipeline.key()?;
        if let Some(&index) = self.index.get(&(pc, key)) {
            return Some(self.validate(index, pipeline, memory, cache));
        }
        if self.list.len() >= MAX_BLOCKS {
            self.list.clear();
            self.index.clear();
            self.epoch += 1;
        }
        let index = self.list.len();
        self.list.push(compile(pc, key, pipeline, memory, cache));
        self.index.insert((pc, key), index);
        Some(index)
    }

    /// The block entered at byte address `pc` after block `from` ran to
    /// its end (the pipeline then has `from`'s exit key).
    pub(super) fn successor(
        &mut self,
        from: usize,
        pc: u32,
        pipeline: &Pipeline,
        memory: &VuMemory,
        cache: &mut DecodeCache,
    ) -> Option<usize> {
        if let Some(&(_, index)) = self.list[from].links.iter().find(|link| link.0 == pc) {
            return Some(self.validate(index, pipeline, memory, cache));
        }
        let epoch = self.epoch;
        let index = self.find(pc, pipeline, memory, cache)?;
        // Unless the list was emptied (and `from` is gone), remember it.
        if self.epoch == epoch && self.list[from].links.len() < MAX_LINKS {
            self.list[from].links.push((pc, index));
        }
        Some(index)
    }

    /// Counts the times the list was emptied: indices from before a
    /// change are void.
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Block `index`.
    pub(super) fn get(&self, index: usize) -> &Block {
        &self.list[index]
    }

    /// Block `index`, to compile its native code.
    pub(super) fn get_mut(&mut self, index: usize) -> &mut Block {
        &mut self.list[index]
    }

    /// Makes block `index` match micro memory: once per memory generation
    /// its words are compared, and it is compiled again if they changed.
    #[inline]
    fn validate(
        &mut self,
        index: usize,
        pipeline: &Pipeline,
        memory: &VuMemory,
        cache: &mut DecodeCache,
    ) -> usize {
        let generation = memory.micro_generation();
        if self.list[index].generation != generation {
            self.refresh(index, pipeline, memory, cache);
        }
        index
    }

    #[cold]
    #[inline(never)]
    fn refresh(
        &mut self,
        index: usize,
        pipeline: &Pipeline,
        memory: &VuMemory,
        cache: &mut DecodeCache,
    ) {
        let block = &mut self.list[index];
        let unchanged = block.pairs.iter().enumerate().all(|(n, (decoded, _))| {
            let pair = (block.pc / 8) as usize + n;
            memory.micro_pair(pair) == (decoded.lower_word, decoded.upper_word)
        });
        if unchanged {
            block.generation = memory.micro_generation();
        } else {
            *block = compile(block.pc, block.entry, pipeline, memory, cache);
        }
    }
}

/// Compiles the block at byte address `pc` for a pipeline in state
/// `pipeline` (whose key is `entry`).
fn compile(
    pc: u32,
    entry: TimingKey,
    pipeline: &Pipeline,
    memory: &VuMemory,
    cache: &mut DecodeCache,
) -> Block {
    let end = memory.micro().len() as u32;
    let mut timing = pipeline.clone();
    let mut pairs = Vec::new();
    let mut at = pc;
    // Pairs still to include once the block is known to end (after a
    // branch's delay slot, or the last pair after an E bit).
    let mut remaining = None;
    while at < end && pairs.len() < MAX_PAIRS && remaining != Some(0) {
        let decoded = *cache.get(at, memory);
        let schedule =
            timing.schedule(decoded.reads, decoded.writes, &decoded.upper, &decoded.lower);
        pairs.push((decoded, schedule));
        remaining = match remaining {
            Some(left) => Some(left - 1),
            None if decoded.branches() || decoded.ends => Some(1),
            None => None,
        };
        at += 8;
    }
    Block {
        pc,
        entry,
        generation: memory.micro_generation(),
        pairs,
        #[cfg(debug_assertions)]
        exit: timing.key(),
        links: Vec::new(),
        native: super::native::Code::default(),
    }
}

impl Block {
    /// The key the block leaves the pipeline with.
    #[cfg(debug_assertions)]
    pub(super) fn exit(&self) -> Option<TimingKey> {
        self.exit
    }
}
