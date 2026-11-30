//! CDP's Symbols service: names for EE code and data, in the "ee" space.
//!
//! They come from the analysis' symbol map (the game's ELF, and what
//! `ps2debug` clients pushed) and from the EE kernel as it is in RAM now:
//! its syscall handlers (source "os:kernel") and the game's syscall stubs
//! ("os:syscalls"), named as PCSX2 names the syscalls.

use ps2_debug::{
    symbols::{Symbol, SymbolKind},
    syscalls,
};
use tonic::{Request, Response, Status};

use super::{Cdp, Reply};
use crate::cdp_proto::{
    self as cdp, Address, ListSymbolsReply, ListSymbolsRequest, LookupSymbolReply,
    LookupSymbolRequest, lookup_symbol_request::Key, symbols_server::Symbols,
};

/// The space symbols are in: the EE's virtual addresses.
const SPACE: &str = "ee";

fn to_wire(address: u32, s: &Symbol) -> cdp::Symbol {
    let kind = match s.kind {
        SymbolKind::Function => cdp::SymbolKind::Function,
        SymbolKind::Object => cdp::SymbolKind::Data,
        SymbolKind::Label => cdp::SymbolKind::Label,
    };
    cdp::Symbol {
        name: s.name.clone(),
        address: Some(Address { space: SPACE.into(), address: address.into() }),
        size: s.size.into(),
        kind: kind.into(),
        source: s.source.clone(),
    }
}

/// The symbol of `list` that covers `address`: at it, or the nearest
/// before it whose size reaches it.
fn covering(list: &[(u32, Symbol)], address: u32) -> Option<&(u32, Symbol)> {
    list.iter()
        .filter(|(at, s)| *at == address || (*at < address && address - at < s.size))
        .max_by_key(|(at, _)| *at)
}

impl Cdp {
    async fn all_symbols(&self) -> Result<Vec<(u32, Symbol)>, Status> {
        let mut all: Vec<(u32, Symbol)> = {
            let symbols = self.0.shared.analysis.symbols();
            symbols.iter_from(0).map(|(at, s)| (at, s.clone())).collect()
        };
        all.extend(self.0.host.call(|system, _| syscalls::ee_os_symbols(system)).await?);
        Ok(all)
    }
}

#[tonic::async_trait]
impl Symbols for Cdp {
    async fn list(&self, request: Request<ListSymbolsRequest>) -> Reply<ListSymbolsReply> {
        let r = request.into_inner();
        let filter = r.filter.to_lowercase();
        let limit = if r.limit == 0 { usize::MAX } else { r.limit as usize };
        let symbols = self
            .all_symbols()
            .await?
            .iter()
            .filter(|(_, s)| filter.is_empty() || s.name.to_lowercase().contains(&filter))
            .take(limit)
            .map(|(at, s)| to_wire(*at, s))
            .collect();
        Ok(Response::new(ListSymbolsReply { symbols }))
    }

    async fn lookup(&self, request: Request<LookupSymbolRequest>) -> Reply<LookupSymbolReply> {
        let all = self.all_symbols().await?;
        let found = match request.into_inner().key {
            Some(Key::Name(name)) => all.iter().find(|(_, s)| s.name == name),
            Some(Key::Address(a)) if a.space == SPACE => {
                let address = u32::try_from(a.address)
                    .map_err(|_| Status::invalid_argument("EE addresses are 32-bit"))?;
                covering(&all, address)
            }
            Some(Key::Address(a)) => {
                return Err(Status::invalid_argument(format!(
                    "symbols are in the \"{SPACE}\" space, not \"{}\"",
                    a.space
                )));
            }
            None => return Err(Status::invalid_argument("look up a name or an address")),
        };
        Ok(Response::new(LookupSymbolReply { symbol: found.map(|(at, s)| to_wire(*at, s)) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_covering_symbol_is_the_nearest_that_reaches() {
        let symbol = |name: &str, size| Symbol {
            name: name.into(),
            size,
            kind: SymbolKind::Function,
            source: "test".into(),
        };
        let list = [(0x100, symbol("a", 0x10)), (0x200, symbol("b", 0)), (0x108, symbol("c", 4))];
        assert_eq!(covering(&list, 0x10a).map(|(_, s)| s.name.as_str()), Some("c"));
        assert_eq!(covering(&list, 0x10c).map(|(_, s)| s.name.as_str()), Some("a"));
        assert_eq!(covering(&list, 0x200).map(|(_, s)| s.name.as_str()), Some("b"));
        assert!(covering(&list, 0x204).is_none(), "a sizeless symbol names its address only");
    }
}
