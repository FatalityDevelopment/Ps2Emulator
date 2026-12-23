//! Watchpoints: loads and stores to a range of memory, by the EE or the
//! IOP.
//!
//! A watched range is turned into physical bus addresses when it is set,
//! so every alias of it is watched. Only accesses the EE core makes on the
//! bus are seen (see [`ps2_system::observe`]): not the scratchpad, and not
//! DMA. IOP RAM is watched by the IOP's checked loop
//! ([`ps2_system::iop_debug`]): its loads and stores.

use std::ops::Range;

use ps2_system::AccessObserver;

use crate::{Action, AddressSpace, ClientId, PointId, Processor};

/// Which accesses a watchpoint sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessKind {
    /// Loads.
    Read,
    /// Stores.
    Write,
    /// Both.
    ReadWrite,
}

impl AccessKind {
    fn covers(self, write: bool) -> bool {
        match self {
            Self::Read => !write,
            Self::Write => write,
            Self::ReadWrite => true,
        }
    }
}

/// How a watchpoint is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchSpec {
    /// Space of the watched range: [`AddressSpace::EeVirtual`],
    /// [`AddressSpace::EeRam`] or [`AddressSpace::Bios`] for the EE,
    /// [`AddressSpace::IopRam`] or [`AddressSpace::IopBus`] for the IOP.
    pub space: AddressSpace,
    /// Start of the range in `space`.
    pub offset: u64,
    /// Length of the range in bytes.
    pub len: u64,
    /// Accesses seen.
    pub kind: AccessKind,
    /// Only accesses whose value equals this (the access's width).
    pub value: Option<u128>,
    /// What to do when hit.
    pub action: Action,
}

/// A watchpoint and its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watchpoint {
    /// Its id.
    pub id: PointId,
    /// The client that set it.
    pub owner: ClientId,
    /// How it was set.
    pub spec: WatchSpec,
    /// The physical bus range watched (IOP physical for the IOP).
    pub bus_range: Range<u32>,
    /// Whose accesses it watches.
    pub cpu: Processor,
    /// Accesses that matched.
    pub hits: u32,
    /// Disabled watchpoints are kept but never hit.
    pub enabled: bool,
}

/// One access a watchpoint matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchHit {
    /// The watchpoint.
    pub id: PointId,
    /// Address of the instruction that accessed memory (EE virtual, or
    /// IOP).
    pub pc: u32,
    /// Physical bus address accessed (IOP physical for the IOP).
    pub address: u32,
    /// Whose access it was.
    pub cpu: Processor,
    /// Bytes accessed.
    pub size: u8,
    /// Whether it was a store.
    pub write: bool,
    /// The value loaded or stored.
    pub value: u128,
    /// The watchpoint's action.
    pub action: Action,
}

/// Matches one instruction's accesses against the watchpoints.
pub(crate) struct WatchObserver<'a> {
    pub(crate) watches: &'a [Watchpoint],
    pub(crate) pc: u32,
    pub(crate) hits: &'a mut Vec<WatchHit>,
}

impl WatchObserver<'_> {
    fn access(&mut self, address: u32, size: u8, write: bool, value: u128) {
        let end = address.saturating_add(u32::from(size));
        for watch in self.watches.iter().filter(|w| w.enabled) {
            let overlaps = address < watch.bus_range.end && watch.bus_range.start < end;
            if !overlaps || !watch.spec.kind.covers(write) {
                continue;
            }
            let mask = if size >= 16 { u128::MAX } else { (1u128 << (8 * size)) - 1 };
            if watch.spec.value.is_some_and(|v| v & mask != value) {
                continue;
            }
            // Counted once its rule holds (`Debugger::take_hits`).
            self.hits.push(WatchHit {
                id: watch.id,
                pc: self.pc,
                address,
                cpu: Processor::Ee,
                size,
                write,
                value,
                action: watch.spec.action,
            });
        }
    }
}

impl AccessObserver for WatchObserver<'_> {
    fn read(&mut self, addr: u32, size: u8, value: u128) {
        self.access(addr, size, false, value);
    }

    fn write(&mut self, addr: u32, size: u8, value: u128) {
        self.access(addr, size, true, value);
    }
}
