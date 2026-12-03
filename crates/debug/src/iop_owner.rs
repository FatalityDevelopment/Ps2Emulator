//! Which IOP module an instruction belonged to when it ran, for IOP access
//! traces: records name the module that ran, which an IOP reboot may have
//! replaced by the time anyone reads them.
//!
//! `loadcore`'s list alone cannot say. A module joins it only once its start
//! routine returns, and while the IOP reboots (in software: nothing resets
//! the chip) the list in RAM still names the last boot's modules as the next
//! boot loads over them, including a short-lived module that reads the
//! NVRAM configuration where `thbase` then goes. So a record keeps the
//! instruction it ran and the module the list placed it in, and when the
//! trace stops it keeps that module only if the instruction is the module's
//! own code: the version of the module's text the list showed for the most
//! fields. Code that sat under a stale entry for a moment does not match, so
//! it goes unnamed rather than misnamed.
//!
//! The list is read once a field, and sooner when a record's `pc` is outside
//! every module listed (a module loaded since), so a field run in many
//! slices does not read it for every slice. Only modules records were made
//! in are copied.

use std::collections::HashMap;

use ps2_system::System;

use crate::{
    AddressSpace,
    os::{self, Module},
    space,
};

/// IOP RAM is 2 MiB.
const IOP_RAM_MASK: u32 = 0x001f_ffff;
/// EE cycles between readings of the list: a field.
const READ_EVERY: u64 = 294_912_000 / 60;
/// Versions of one module's text kept, at most (the least seen go first).
const MAX_VERSIONS: usize = 8;

/// A listed module's identity: its name and where its text is.
type Key = (String, u32);

/// The module whose text holds `pc`, by index into `list`.
fn holder(list: &[Module], pc: u32) -> Option<usize> {
    let pc = pc & IOP_RAM_MASK;
    list.iter().position(|m| {
        let text = m.text & IOP_RAM_MASK;
        (text..text.saturating_add(m.text_size)).contains(&pc)
    })
}

/// The copies of one module's text the list showed, each with how many
/// readings showed it.
#[derive(Debug, Default)]
struct Versions(Vec<(Vec<u8>, u32)>);

impl Versions {
    fn saw(&mut self, text: Vec<u8>) {
        if let Some((_, seen)) = self.0.iter_mut().find(|(v, _)| *v == text) {
            *seen += 1;
            return;
        }
        if self.0.len() == MAX_VERSIONS {
            let least = (0..self.0.len()).min_by_key(|&k| self.0[k].1).unwrap_or(0);
            self.0.swap_remove(least);
        }
        self.0.push((text, 1));
    }

    /// Whether `word` is what the module's text held at `pc` for the most
    /// readings. (Whole copies cannot be compared: a short-lived module may
    /// cover only the start of a stale entry's range, the rest still holding
    /// the last boot's copy of the same module.)
    fn own(&self, text: u32, pc: u32, word: u32) -> bool {
        let mut seen: Vec<(u32, u32)> = Vec::new();
        for (copy, n) in &self.0 {
            let offset = (pc & IOP_RAM_MASK).wrapping_sub(text & IOP_RAM_MASK) as usize;
            let Some(b) = copy.get(offset..offset + 4) else { continue };
            let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            match seen.iter_mut().find(|(x, _)| *x == w) {
                Some((_, total)) => *total += n,
                None => seen.push((w, *n)),
            }
        }
        let most = seen.iter().map(|&(_, n)| n).max().unwrap_or(0);
        let mine = seen.iter().find(|&&(w, _)| w == word).map_or(0, |&(_, n)| n);
        mine > 0 && mine == most && seen.iter().filter(|&&(_, n)| n == most).count() == 1
    }
}

/// The IOP's modules as last read, and the code of those records ran in.
#[derive(Debug, Default)]
pub(crate) struct IopOwners {
    list: Vec<Module>,
    /// The text of each module records were made in, each time it was listed.
    code: HashMap<Key, Versions>,
    /// EE cycle count at the last reading.
    read_at: Option<u64>,
}

impl IopOwners {
    /// The modules as last read.
    pub(crate) fn list(&self) -> &[Module] {
        &self.list
    }

    /// Reads the list when a field has passed since the last reading.
    pub(crate) fn tick(&mut self, system: &mut System) {
        let now = system.ee.cycles();
        if self.read_at.is_none_or(|at| now.saturating_sub(at) >= READ_EVERY) {
            self.read(system);
        }
    }

    fn read(&mut self, system: &mut System) {
        self.read_at = Some(system.ee.cycles());
        self.list = os::iop_modules(system);
        for m in &self.list {
            if let Some(versions) = self.code.get_mut(&(m.name.clone(), m.text)) {
                versions.saw(text(system, m));
            }
        }
    }

    /// For each `pc`, the listed module that holds it (an index into
    /// [`Self::list`]), which [`Self::confirms`] checks when the trace stops.
    pub(crate) fn owners(
        &mut self,
        system: &mut System,
        pcs: impl Iterator<Item = u32>,
    ) -> Vec<Option<usize>> {
        let mut read = false;
        pcs.map(|pc| {
            let mut found = holder(&self.list, pc);
            if found.is_none() && !read {
                // Loaded since the last reading, perhaps: read once more.
                read = true;
                self.read(system);
                found = holder(&self.list, pc);
            }
            if let Some(m) = found.map(|i| &self.list[i]) {
                self.code.entry((m.name.clone(), m.text)).or_insert_with(|| {
                    let mut versions = Versions::default();
                    versions.saw(text(system, m));
                    versions
                });
            }
            found
        })
        .collect()
    }

    /// Whether `word`, run at `pc`, was the code of the module named
    /// `name` with its text at `text`: what the list showed there most.
    pub(crate) fn confirms(&self, name: &str, text: u32, pc: u32, word: u32) -> bool {
        self.code.get(&(name.to_owned(), text)).is_some_and(|v| v.own(text, pc, word))
    }
}

/// A module's text as it is now.
fn text(system: &mut System, m: &Module) -> Vec<u8> {
    let start = m.text & IOP_RAM_MASK;
    let mut text = vec![0; m.text_size.min(IOP_RAM_MASK + 1 - start) as usize];
    match space::read(system, AddressSpace::IopRam, u64::from(start), &mut text) {
        Ok(()) => text,
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &str, text: u32) -> Module {
        Module {
            name: name.into(),
            version: 0x101,
            entry: text,
            gp: 0,
            text,
            text_size: 0x100,
            data_size: 0,
            bss_size: 0,
        }
    }

    #[test]
    fn code_is_placed_by_the_list_and_confirmed_by_what_it_held_most() {
        let list = [module("thbase", 0xaa30), module("cdvdman", 0x2_0000)];
        assert_eq!(holder(&list, 0x8000_aa40), Some(0), "any KSEG");
        assert_eq!(holder(&list, 0x2_00ff), Some(1));
        assert_eq!(holder(&list, 0x9_0000), None);

        // thbase's code, and a short-lived module's start under its stale
        // entry, the rest of the range still the last boot's thbase.
        let code = |word: u32| {
            let mut text = vec![0x11; 0x100];
            text[0x10..0x14].copy_from_slice(&word.to_le_bytes());
            text
        };
        let mut versions = Versions::default();
        versions.saw(code(0xa082_0016));
        for _ in 0..3 {
            versions.saw(code(0x0c00_18ae));
        }
        versions.saw(code(0xa082_0016));
        let mut owners = IopOwners::default();
        owners.code.insert(("thbase".into(), 0xaa30), versions);
        assert!(owners.confirms("thbase", 0xaa30, 0xaa40, 0x0c00_18ae), "seen most");
        assert!(
            !owners.confirms("thbase", 0xaa30, 0xaa40, 0xa082_0016),
            "the short-lived module's store, under thbase's stale entry"
        );
        assert!(owners.confirms("thbase", 0xaa30, 0xaa50, 0x1111_1111), "unchanged words");
        assert!(!owners.confirms("cdvdman", 0x2_0000, 0x2_0000, 0), "no copy: not confirmed");
    }

    #[test]
    fn a_tie_is_not_confirmed() {
        let mut versions = Versions::default();
        versions.saw(vec![1, 0, 0, 0]);
        versions.saw(vec![2, 0, 0, 0]);
        assert!(!versions.own(0, 0, 1) && !versions.own(0, 0, 2));
    }
}
