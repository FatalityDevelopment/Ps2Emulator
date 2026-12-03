//! Recording the IOP's device register accesses, for debugger traces ("every
//! instruction that touches the CDVD S-command registers").
//!
//! While [`SystemBus::iop_access_log`](crate::SystemBus) holds a log, the
//! IOP bus records each load and store to a device register in one of its
//! ranges, with the instruction that made it. RAM, the boot ROM and the
//! scratchpad are not devices and are never recorded (instruction fetches
//! from the boot ROM would bury everything else). Without a log the only
//! cost is one check on the device path, which RAM accesses never take.

use std::ops::Range;

/// Records a log keeps before it counts the rest as dropped (its owner
/// takes them out between run slices).
pub const IOP_ACCESS_LOG_LIMIT: usize = 1 << 20;

/// Accesses to log: IOP physical addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IopAccessRange {
    /// Physical addresses.
    pub range: Range<u32>,
    /// Log loads.
    pub reads: bool,
    /// Log stores.
    pub writes: bool,
}

/// One device register access by the IOP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IopAccess {
    /// The instruction that made it.
    pub pc: u32,
    /// Physical address.
    pub address: u32,
    /// Bytes (1, 2 or 4).
    pub size: u8,
    /// A store.
    pub write: bool,
    /// What was read or written.
    pub value: u32,
    /// The instruction at `pc` as it ran (0 outside IOP RAM): the code there
    /// may be replaced before the log is read (the IOP boot loads modules
    /// over short-lived ones), so it is taken now.
    pub code: u32,
}

/// The ranges being logged and what was logged since it was last taken.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IopAccessLog {
    ranges: Vec<IopAccessRange>,
    records: Vec<IopAccess>,
    dropped: u64,
}

impl IopAccessLog {
    /// A log of accesses to `ranges`.
    pub fn new(ranges: Vec<IopAccessRange>) -> Self {
        Self { ranges, records: Vec::new(), dropped: 0 }
    }

    /// The ranges it logs.
    pub fn ranges(&self) -> &[IopAccessRange] {
        &self.ranges
    }

    /// Hands over what was logged, and how many accesses past the limit
    /// were not kept.
    pub fn take(&mut self) -> (Vec<IopAccess>, u64) {
        (std::mem::take(&mut self.records), std::mem::take(&mut self.dropped))
    }

    /// An access, kept if a range asks for it.
    pub(crate) fn record(&mut self, access: IopAccess) {
        let end = access.address.saturating_add(u32::from(access.size));
        let wanted = self.ranges.iter().any(|r| {
            access.address < r.range.end
                && r.range.start < end
                && if access.write { r.writes } else { r.reads }
        });
        if !wanted {
            return;
        }
        if self.records.len() < IOP_ACCESS_LOG_LIMIT {
            self.records.push(access);
        } else {
            self.dropped += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(address: u32, write: bool) -> IopAccess {
        IopAccess { pc: 0x1000, address, size: 1, write, value: 0, code: 0 }
    }

    #[test]
    fn keeps_only_what_its_ranges_ask_for() {
        let mut log = IopAccessLog::new(vec![IopAccessRange {
            range: 0x1f40_2016..0x1f40_2019,
            reads: false,
            writes: true,
        }]);
        log.record(access(0x1f40_2016, true));
        log.record(access(0x1f40_2016, false)); // a read: not asked for
        log.record(access(0x1f40_2019, true)); // past the range
        let (records, dropped) = log.take();
        assert_eq!((records, dropped), (vec![access(0x1f40_2016, true)], 0));
        assert!(log.take().0.is_empty(), "taken records are gone");
    }
}
