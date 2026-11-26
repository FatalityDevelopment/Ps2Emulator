//! Pointer scans: chains of pointers from base addresses to a target, so a
//! value that moves (a player's health, in an object the game allocates)
//! can be found again from somewhere that does not.
//!
//! A chain is a base address and offsets: read the word at the base, add
//! the first offset, read the word there, add the next, and so on; after
//! the last offset the address reached is the target. [`find`] searches
//! backwards from the target in a memory image, a level per pointer;
//! [`resolve`] follows a chain in memory as it is now, which is how
//! chains found once are checked again after the game has moved things.
//!
//! Pointers are words whose value, with its aliases folded (KSEG0/KSEG1,
//! the uncached mirrors), lands in the image. Addresses here are in that
//! folded form.

use std::collections::HashMap;
use std::ops::Range;

use crate::address;

/// What a pointer scan looks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerScan {
    /// Pointers in a chain, at most.
    pub max_depth: usize,
    /// Largest offset added to a pointer (the field's distance into what
    /// it points to).
    pub max_offset: u32,
    /// Where a chain may start: memory that does not move (a game's static
    /// data).
    pub bases: Range<u32>,
    /// Pointers below this value are taken for numbers.
    pub floor: u32,
    /// Only word-aligned values are pointers (what objects are allocated
    /// on); the offset after one may still be odd.
    pub aligned: bool,
    /// Chains to find, at most.
    pub limit: usize,
}

impl Default for PointerScan {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_offset: 0x1000,
            bases: 0x0010_0000..0x0200_0000,
            floor: 0x0010_0000,
            aligned: true,
            limit: 1000,
        }
    }
}

/// Locations a level may hold, at most: deeper levels grow fast, and past
/// this many they say little.
const LEVEL_LIMIT: usize = 1 << 20;

/// A pointer chain: `[[base] + offsets[0]] + offsets[1] ...`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chain {
    /// Where the first pointer is.
    pub base: u32,
    /// What is added after each read, the target's offset last.
    pub offsets: Vec<u32>,
}

/// The address a chain leads to in memory as `read` (a word at an address,
/// `None` when it is not memory) sees it.
pub fn resolve(chain: &Chain, mut read: impl FnMut(u32) -> Option<u32>) -> Option<u32> {
    let mut at = chain.base;
    for &offset in &chain.offsets {
        at = address::normalize(read(at)?, false).wrapping_add(offset);
    }
    Some(at)
}

/// Chains in `image` (memory from `base`) that lead to `target`, the
/// shortest first.
pub fn find(image: &[u8], base: u32, target: u32, scan: &PointerScan) -> Vec<Chain> {
    let end = base.saturating_add(image.len() as u32);
    // Every pointer in the image: (folded value, where it is), by value.
    let mut pointers: Vec<(u32, u32)> = image
        .chunks_exact(4)
        .enumerate()
        .filter_map(|(k, word)| {
            let value = address::normalize(u32::from_le_bytes(word.try_into().ok()?), false);
            let pointer =
                value >= scan.floor.max(base) && value < end && (!scan.aligned || value % 4 == 0);
            pointer.then(|| (value, base + 4 * k as u32))
        })
        .collect();
    pointers.sort_unstable();

    // For each location found: the offset its pointer takes and where that
    // leads (the target, or a location found a level before).
    let mut links: HashMap<u32, (u32, u32)> = HashMap::new();
    let mut chains = Vec::new();
    let mut level = vec![target];
    for _ in 0..scan.max_depth {
        let mut next = Vec::new();
        for &node in &level {
            let low = node.saturating_sub(scan.max_offset);
            let from = pointers.partition_point(|&(value, _)| value < low);
            for &(value, location) in pointers[from..].iter().take_while(|&&(v, _)| v <= node) {
                if location == target || links.contains_key(&location) {
                    continue;
                }
                links.insert(location, (node - value, node));
                if scan.bases.contains(&location) {
                    chains.push(chain_from(location, &links, target));
                    if chains.len() >= scan.limit {
                        return chains;
                    }
                }
                if next.len() < LEVEL_LIMIT {
                    next.push(location);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        level = next;
    }
    chains
}

fn chain_from(location: u32, links: &HashMap<u32, (u32, u32)>, target: u32) -> Chain {
    let mut offsets = Vec::new();
    let mut at = location;
    while at != target {
        let (offset, next) = links[&at];
        offsets.push(offset);
        at = next;
    }
    Chain { base: location, offsets }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 MiB of RAM from 0x100000 with words set.
    fn image(words: &[(u32, u32)]) -> Vec<u8> {
        let mut image = vec![0u8; 0x10_0000];
        for &(at, value) in words {
            let at = (at - 0x10_0000) as usize;
            image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        image
    }

    fn read(image: &[u8]) -> impl FnMut(u32) -> Option<u32> + '_ {
        |a| {
            let at = a.checked_sub(0x10_0000)? as usize;
            Some(u32::from_le_bytes(image.get(at..at + 4)?.try_into().ok()?))
        }
    }

    #[test]
    fn finds_a_two_level_chain_and_follows_it() {
        // static 0x100010 -> player object 0x180000; +0x20 -> stats 0x190000; +0x8 is health.
        let img = image(&[(0x10_0010, 0x8018_0000), (0x18_0020, 0x0019_0000)]);
        let scan = PointerScan { bases: 0x10_0000..0x11_0000, ..PointerScan::default() };
        let chains = find(&img, 0x10_0000, 0x19_0008, &scan);
        let chain = Chain { base: 0x10_0010, offsets: vec![0x20, 0x8] };
        assert_eq!(chains, std::slice::from_ref(&chain));
        assert_eq!(resolve(&chain, read(&img)), Some(0x19_0008));

        // The game moves the player: the chain follows, its target is new.
        let moved = image(&[(0x10_0010, 0x001a_0000), (0x1a_0020, 0x001b_0000)]);
        assert_eq!(resolve(&chain, read(&moved)), Some(0x1b_0008));
    }

    #[test]
    fn bases_outside_the_range_are_not_chains() {
        let img = image(&[(0x18_0000, 0x0019_0000)]);
        let scan = PointerScan { bases: 0x10_0000..0x11_0000, ..PointerScan::default() };
        assert!(find(&img, 0x10_0000, 0x19_0004, &scan).is_empty());
        let anywhere = PointerScan { bases: 0..u32::MAX, ..scan };
        assert_eq!(
            find(&img, 0x10_0000, 0x19_0004, &anywhere),
            [Chain { base: 0x18_0000, offsets: vec![4] }]
        );
    }

    #[test]
    fn unaligned_values_are_not_pointers_unless_asked() {
        let img = image(&[(0x10_0010, 0x0019_0002)]);
        let scan = PointerScan { bases: 0..u32::MAX, ..PointerScan::default() };
        assert!(find(&img, 0x10_0000, 0x19_0004, &scan).is_empty());
        let any = PointerScan { aligned: false, ..scan };
        assert_eq!(
            find(&img, 0x10_0000, 0x19_0004, &any),
            [Chain { base: 0x10_0010, offsets: vec![2] }]
        );
    }

    #[test]
    fn offsets_past_the_limit_are_not_followed() {
        let img = image(&[(0x10_0010, 0x0019_0000)]);
        let scan = PointerScan { max_offset: 0x10, bases: 0..u32::MAX, ..PointerScan::default() };
        assert!(find(&img, 0x10_0000, 0x19_0100, &scan).is_empty());
    }
}
