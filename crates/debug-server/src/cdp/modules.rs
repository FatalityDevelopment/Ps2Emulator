//! CDP's Modules service: the IOP modules `loadcore` has registered, read
//! in place, with where each one's sections are. Clients name a module's
//! code from its export and import tables (the PS2 pack in Code Designer
//! Studio does), so the names are right wherever a game loads it.
//!
//! While a client follows `Session.Events`, the list is read again every
//! [`MODULE_CHECK_FIELDS`] fields and loads and unloads are sent as
//! `ModuleEvent`s.

use ps2_debug::os::{self, Module};
use tonic::{Request, Response};

use super::{
    Cdp, Reply,
    describe::{IOP, space_id},
};
use crate::cdp_proto::{
    self as cdp, AddressRange, ListModulesReply, ListModulesRequest, ModuleSection,
    modules_server::Modules,
};
use ps2_debug::AddressSpace;

/// How often (in fields) the module list is compared while clients follow
/// events: a quarter of a second, cheap next to a field's emulation.
pub(crate) const MODULE_CHECK_FIELDS: u64 = 15;

/// A module's id, stable while it stays loaded.
pub(crate) fn module_id(name: &str, text: u32) -> String {
    format!("iop:{name}@{text:#x}")
}

/// The modules seen last time, to tell what loaded and unloaded since.
#[derive(Debug, Default)]
pub(crate) struct ModuleWatch {
    known: Option<Vec<String>>,
}

impl ModuleWatch {
    /// Forgets the list (no one is following events); the next check takes
    /// a new one without reporting it.
    pub(crate) fn reset(&mut self) {
        self.known = None;
    }

    /// The modules loaded and unloaded since the last check.
    pub(crate) fn check(&mut self, now: Vec<String>) -> Vec<cdp::ModuleEvent> {
        let Some(before) = self.known.replace(now.clone()) else { return Vec::new() };
        let gone = before.iter().filter(|id| !now.contains(id));
        let new = now.iter().filter(|id| !before.contains(id));
        gone.map(|id| cdp::ModuleEvent { loaded: false, module: id.clone() })
            .chain(new.map(|id| cdp::ModuleEvent { loaded: true, module: id.clone() }))
            .collect()
    }
}

/// A module as CDP lists it: its sections in IOP RAM, one after another.
fn to_wire(m: &Module) -> cdp::Module {
    let space = space_id(AddressSpace::IopRam);
    let mut at = u64::from(m.text);
    let sections = [("text", m.text_size), ("data", m.data_size), ("bss", m.bss_size)]
        .into_iter()
        .filter(|&(_, size)| size > 0)
        .map(|(name, size)| {
            let range = AddressRange { space: space.into(), address: at, length: u64::from(size) };
            at += u64::from(size);
            ModuleSection { name: name.into(), range: Some(range) }
        })
        .collect();
    cdp::Module {
        id: module_id(&m.name, m.text),
        name: m.name.clone(),
        version: format!("{}.{}", m.version >> 8, m.version & 0xff),
        cpu: IOP.into(),
        sections,
        sha1: String::new(),
        source: String::new(),
    }
}

#[tonic::async_trait]
impl Modules for Cdp {
    async fn list(&self, request: Request<ListModulesRequest>) -> Reply<ListModulesReply> {
        let cpu = request.into_inner().cpu;
        if !cpu.is_empty() && cpu != IOP {
            return Ok(Response::new(ListModulesReply::default()));
        }
        let modules = self.0.host.call(|system, _| os::iop_modules(system)).await?;
        Ok(Response::new(ListModulesReply { modules: modules.iter().map(to_wire).collect() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_unloads_are_reported_after_the_first_list() {
        let ids = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        let mut watch = ModuleWatch::default();
        assert!(watch.check(ids(&["a", "b"])).is_empty(), "the first list is the baseline");
        let events = watch.check(ids(&["a", "c"]));
        let events: Vec<_> = events.iter().map(|e| (e.loaded, e.module.as_str())).collect();
        assert_eq!(events, [(false, "b"), (true, "c")]);
        watch.reset();
        assert!(watch.check(ids(&["d"])).is_empty());
    }

    #[test]
    fn sections_follow_each_other() {
        let module = Module {
            name: "cdvdman".into(),
            version: 0x0105,
            entry: 0x2_1000,
            gp: 0,
            text: 0x2_0000,
            text_size: 0x1000,
            data_size: 0x100,
            bss_size: 0,
        };
        let wire = to_wire(&module);
        assert_eq!((wire.id.as_str(), wire.version.as_str()), ("iop:cdvdman@0x20000", "1.5"));
        let ranges: Vec<_> = wire
            .sections
            .iter()
            .map(|s| {
                let r = s.range.as_ref().unwrap();
                (s.name.as_str(), r.space.as_str(), r.address, r.length)
            })
            .collect();
        assert_eq!(
            ranges,
            [("text", "iop-ram", 0x2_0000, 0x1000), ("data", "iop-ram", 0x2_1000, 0x100)],
            "an empty bss is left out"
        );
    }
}
