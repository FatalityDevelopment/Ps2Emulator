//! Record of accesses no device handled, for boot diagnostics.

use std::collections::BTreeMap;

/// What the bus did not know how to handle at an address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnhandledAccess {
    /// Number of reads.
    pub reads: u64,
    /// Number of writes.
    pub writes: u64,
    /// Last value written (low 32 bits for wider writes).
    pub last_write: u32,
}

/// Maximum number of distinct addresses tracked. A runaway guest (e.g.
/// executing unmapped memory) must not grow host memory without bound.
pub const MAX_ADDRESSES: usize = 1024;

/// Unhandled accesses by physical address.
#[derive(Debug, Clone, Default)]
pub struct UnhandledLog {
    entries: BTreeMap<u32, UnhandledAccess>,
    overflow: u64,
}

impl UnhandledLog {
    /// Records one access (`write` holds the value for writes).
    #[cold]
    #[inline(never)]
    pub fn record(&mut self, addr: u32, write: Option<u32>) {
        if self.entries.len() >= MAX_ADDRESSES && !self.entries.contains_key(&addr) {
            self.overflow += 1;
            return;
        }
        let entry = self.entries.entry(addr).or_default();
        match write {
            Some(value) => {
                entry.writes += 1;
                entry.last_write = value;
            }
            None => entry.reads += 1,
        }
    }

    /// All recorded accesses, by address.
    pub fn entries(&self) -> &BTreeMap<u32, UnhandledAccess> {
        &self.entries
    }

    /// Accesses to new addresses dropped once [`MAX_ADDRESSES`] was reached.
    pub fn overflow(&self) -> u64 {
        self.overflow
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.overflow == 0
    }

    /// The `count` most frequently accessed addresses.
    pub fn top(&self, count: usize) -> Vec<(u32, UnhandledAccess)> {
        let mut entries: Vec<_> = self.entries.iter().map(|(&a, &e)| (a, e)).collect();
        entries.sort_by_key(|(_, e)| std::cmp::Reverse(e.reads + e.writes));
        entries.truncate(count);
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_distinct_addresses() {
        let mut log = UnhandledLog::default();
        for addr in 0..(MAX_ADDRESSES as u32 + 10) {
            log.record(addr, None);
        }
        log.record(0, Some(5));
        assert_eq!(log.entries().len(), MAX_ADDRESSES);
        assert_eq!(log.overflow(), 10);
        assert_eq!(log.entries()[&0].writes, 1, "known addresses still update");
    }
}
