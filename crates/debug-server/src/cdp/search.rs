//! CDP's Search service: first scan / next scan over memory kept in the
//! emulator, and pointer chains to an address. It runs on the same scan
//! engine as `ps2debug.v1`'s Search (sessions in `search.rs`); CDP has one
//! search per server, so starting one ends the last.
//!
//! CDP values are bytes; the engine parses typed text, so a value is
//! written out as the text a user would type for its type.

use ps2_analysis::{
    address,
    pointers::PointerScan,
    scan::{Compare, Query, ValueType},
};
use ps2_debug::AddressSpace;
use tonic::{Request, Response, Status};

use super::{Cdp, Reply, describe::space_id, snapshots::snapshot_place};
use crate::cdp_proto::{self as cdp, ScanComparison, ScanValueType, search_server::Search};

/// Results a page returns by default and at most.
const DEFAULT_PAGE: u32 = 100;
const MAX_PAGE: u32 = 10_000;
/// Pointer search limits.
const MAX_DEPTH: u32 = 8;
const DEFAULT_CHAINS: u32 = 1000;
const MAX_CHAINS: u32 = 100_000;
/// EE RAM's size, where pointer chains are looked for.
const EE_RAM_SIZE: u32 = 0x0200_0000;

/// The engine's value type and signedness for a CDP scan type.
fn value_type(t: ScanValueType) -> Result<(ValueType, bool), Status> {
    use ScanValueType as T;
    Ok(match t {
        T::U8 => (ValueType::Int(1), false),
        T::U16 => (ValueType::Int(2), false),
        T::U32 | T::Unspecified => (ValueType::Int(4), false),
        T::U64 => (ValueType::Int(8), false),
        T::I8 => (ValueType::Int(1), true),
        T::I16 => (ValueType::Int(2), true),
        T::I32 => (ValueType::Int(4), true),
        T::I64 => (ValueType::Int(8), true),
        T::F32 => (ValueType::F32, false),
        T::F64 => (ValueType::F64, false),
        T::Bytes => (ValueType::Bytes, false),
        T::String => (ValueType::String, false),
    })
}

fn comparison(c: ScanComparison) -> Compare {
    use ScanComparison as C;
    match c {
        C::Equal | C::Unspecified => Compare::Exact,
        C::NotEqual => Compare::Not,
        C::Greater => Compare::Greater,
        C::Less => Compare::Less,
        C::Between => Compare::Between,
        C::Changed => Compare::Changed,
        C::Unchanged => Compare::Unchanged,
        C::Increased => Compare::Increased,
        C::Decreased => Compare::Decreased,
        C::IncreasedBy => Compare::IncreasedBy,
        C::DecreasedBy => Compare::DecreasedBy,
        C::Unknown => Compare::Unknown,
    }
}

/// A value's little-endian bytes, `size` of them (from `u64` when it has no
/// bytes).
fn value_bytes(v: &cdp::Value, size: usize) -> Vec<u8> {
    if v.bytes.is_empty() {
        let mut b = v.u64.unwrap_or(0).to_le_bytes().to_vec();
        b.truncate(size.min(8));
        b
    } else {
        v.bytes.clone()
    }
}

/// A value as the text the engine parses for its type: integers in decimal,
/// floats as their shortest exact form, strings as Latin-1, byte patterns as
/// hex. An absent value is empty text (comparisons that need none).
pub(crate) fn value_text(v: Option<&cdp::Value>, value_type: ValueType, signed: bool) -> String {
    let Some(v) = v else { return String::new() };
    match value_type {
        ValueType::Int(size) => {
            let size = usize::from(size);
            let b = value_bytes(v, size);
            let mut word = [0u8; 8];
            word[..b.len().min(size)].copy_from_slice(&b[..b.len().min(size)]);
            let raw = u64::from_le_bytes(word);
            if signed && size < 8 {
                let shift = 64 - 8 * size as u32;
                (((raw << shift) as i64) >> shift).to_string()
            } else if signed {
                (raw as i64).to_string()
            } else {
                raw.to_string()
            }
        }
        ValueType::F32 => {
            let b = value_bytes(v, 4);
            let mut w = [0u8; 4];
            w[..b.len().min(4)].copy_from_slice(&b[..b.len().min(4)]);
            f32::from_le_bytes(w).to_string()
        }
        ValueType::F64 => {
            let b = value_bytes(v, 8);
            let mut w = [0u8; 8];
            w[..b.len().min(8)].copy_from_slice(&b[..b.len().min(8)]);
            f64::from_le_bytes(w).to_string()
        }
        ValueType::String => v.bytes.iter().map(|&b| char::from(b)).collect(),
        ValueType::Bytes => {
            v.bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
        }
    }
}

fn wire_value(bytes: Vec<u8>) -> cdp::Value {
    let u64 = (bytes.len() <= 8).then(|| {
        let mut w = [0u8; 8];
        w[..bytes.len()].copy_from_slice(&bytes);
        u64::from_le_bytes(w)
    });
    cdp::Value { bytes, u64 }
}

/// The space and the [start, end) offsets a scan covers: one range, or all
/// of EE RAM when none is given.
fn scan_range(ranges: &[cdp::AddressRange]) -> Result<(AddressSpace, u64, u64), Status> {
    match ranges {
        [] => Ok((AddressSpace::EeRam, 0, 0)),
        [r] => {
            let (space, at) = snapshot_place(&r.space, r.address)?;
            Ok((space, at as u64, if r.length == 0 { 0 } else { at as u64 + r.length }))
        }
        _ => Err(Status::invalid_argument("a search covers one range")),
    }
}

impl Cdp {
    /// The search this server's CDP clients share.
    fn current_search(&self) -> Result<u32, Status> {
        self.0
            .shared
            .search
            .cdp_search()
            .ok_or_else(|| Status::failed_precondition("no search has been started"))
    }

    async fn search_status(&self, id: u32) -> Reply<cdp::SearchStatus> {
        let s = self.0.scan_status(id).await?;
        Ok(Response::new(cdp::SearchStatus { results: s.count, scans: s.scans }))
    }
}

#[tonic::async_trait]
impl Search for Cdp {
    async fn start(&self, request: Request<cdp::StartSearchRequest>) -> Reply<cdp::SearchStatus> {
        let r = request.into_inner();
        if r.big_endian == Some(true) {
            return Err(Status::invalid_argument("the PS2's memory is little-endian"));
        }
        let (space, start, end) = scan_range(&r.ranges)?;
        let (value_type, signed) = value_type(r.r#type())?;
        let query = Query::parse(
            value_type,
            signed,
            false,
            comparison(r.comparison()),
            &value_text(r.value.as_ref(), value_type, signed),
            &value_text(r.value_to.as_ref(), value_type, signed),
        )
        .map_err(|e| Status::invalid_argument(e.0))?;
        // Patterns go byte by byte; unaligned numbers too.
        let step = if r.aligned { 0 } else { 1 };
        if let Some(old) = self.0.shared.search.take_cdp_search() {
            let _ = self.0.scan_end(old);
        }
        let id = self.0.scan_start(space, start, end, query, step).await?;
        self.0.shared.search.set_cdp_search(id);
        self.search_status(id).await
    }

    async fn next(&self, request: Request<cdp::NextSearchRequest>) -> Reply<cdp::SearchStatus> {
        let r = request.into_inner();
        let id = self.current_search()?;
        let how = comparison(r.comparison());
        self.0
            .scan_next(id, |value_type, signed| {
                Query::parse(
                    value_type,
                    signed,
                    false,
                    how,
                    &value_text(r.value.as_ref(), value_type, signed),
                    &value_text(r.value_to.as_ref(), value_type, signed),
                )
            })
            .await?;
        self.search_status(id).await
    }

    async fn undo(&self, _: Request<cdp::UndoSearchRequest>) -> Reply<cdp::SearchStatus> {
        let id = self.current_search()?;
        self.0.scan_undo(id).await?;
        self.search_status(id).await
    }

    async fn results(
        &self,
        request: Request<cdp::SearchResultsRequest>,
    ) -> Reply<cdp::SearchResultsReply> {
        let r = request.into_inner();
        let id = self.current_search()?;
        let limit = if r.limit == 0 { DEFAULT_PAGE } else { r.limit.min(MAX_PAGE) } as usize;
        let space = space_id(self.0.scan_status(id).await?.space);
        let (rows, set) = self.0.scan_page(id, r.offset as usize, limit, true).await?;
        let results = rows
            .into_iter()
            .map(|(address, previous, now)| cdp::SearchResult {
                address: Some(cdp::Address { space: space.into(), address }),
                value: now.map(wire_value),
                previous: Some(wire_value(previous)),
            })
            .collect();
        Ok(Response::new(cdp::SearchResultsReply { results, total: set.count() as u64 }))
    }

    async fn end(&self, _: Request<cdp::EndSearchRequest>) -> Reply<cdp::EndSearchReply> {
        if let Some(id) = self.0.shared.search.take_cdp_search() {
            let _ = self.0.scan_end(id);
        }
        Ok(Response::new(cdp::EndSearchReply {}))
    }

    async fn find_pointers(
        &self,
        request: Request<cdp::FindPointersRequest>,
    ) -> Reply<cdp::FindPointersReply> {
        let r = request.into_inner();
        let target = r.target.ok_or_else(|| Status::invalid_argument("no target given"))?;
        let ee_ram = |space: &str, at: u64| match snapshot_place(space, at)? {
            (AddressSpace::EeRam, at) => Ok(at as u32),
            _ => Err(Status::invalid_argument("pointer chains are looked for in EE RAM")),
        };
        let target = address::normalize(ee_ram(&target.space, target.address)?, false);
        let bases = match r.ranges.as_slice() {
            [] => PointerScan::default().bases,
            [range] => {
                let from = ee_ram(&range.space, range.address)?;
                from..from.saturating_add(range.length.min(u64::from(EE_RAM_SIZE)) as u32)
            }
            _ => return Err(Status::invalid_argument("pointers are looked for in one range")),
        };
        let scan = PointerScan {
            max_depth: if r.max_depth == 0 { 4 } else { r.max_depth.min(MAX_DEPTH) } as usize,
            max_offset: if r.max_offset == 0 {
                0x1000
            } else {
                r.max_offset.min(u64::from(u32::MAX)) as u32
            },
            bases,
            limit: if r.limit == 0 { DEFAULT_CHAINS } else { r.limit.min(MAX_CHAINS) } as usize,
            ..PointerScan::default()
        };
        let chains = self.0.pointer_chains(target, scan).await?;
        Ok(Response::new(cdp::FindPointersReply {
            chains: chains
                .into_iter()
                .map(|c| cdp::PointerChain {
                    base: Some(cdp::Address {
                        space: space_id(AddressSpace::EeRam).into(),
                        address: u64::from(c.base),
                    }),
                    offsets: c.offsets.into_iter().map(i64::from).collect(),
                })
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(b: &[u8]) -> cdp::Value {
        cdp::Value { bytes: b.to_vec(), u64: None }
    }

    #[test]
    fn values_become_the_text_the_engine_parses() {
        assert_eq!(value_text(Some(&bytes(&[0xff])), ValueType::Int(1), true), "-1");
        assert_eq!(value_text(Some(&bytes(&[0xff])), ValueType::Int(1), false), "255");
        assert_eq!(
            value_text(Some(&bytes(&[0x10, 0x27, 0, 0])), ValueType::Int(4), false),
            "10000"
        );
        let u = cdp::Value { bytes: Vec::new(), u64: Some(0xffff_fffe) };
        assert_eq!(value_text(Some(&u), ValueType::Int(4), true), "-2");
        assert_eq!(value_text(Some(&bytes(&1.5f32.to_le_bytes())), ValueType::F32, false), "1.5");
        assert_eq!(
            value_text(Some(&bytes(&(-0.25f64).to_le_bytes())), ValueType::F64, false),
            "-0.25"
        );
        assert_eq!(value_text(Some(&bytes(b"SOCOM")), ValueType::String, false), "SOCOM");
        assert_eq!(value_text(Some(&bytes(&[0xde, 0xad])), ValueType::Bytes, false), "de ad");
        assert_eq!(value_text(None, ValueType::Int(4), false), "");
    }

    #[test]
    fn every_value_text_parses() {
        for (t, v) in [
            (ScanValueType::I16, bytes(&[0x00, 0x80])),
            (ScanValueType::U64, bytes(&[1, 2, 3, 4, 5, 6, 7, 8])),
            (ScanValueType::F32, bytes(&0.1f32.to_le_bytes())),
            (ScanValueType::Bytes, bytes(&[0, 1, 0xff])),
        ] {
            let (value_type, signed) = value_type(t).unwrap();
            let text = value_text(Some(&v), value_type, signed);
            assert!(
                Query::parse(value_type, signed, false, Compare::Exact, &text, "").is_ok(),
                "{t:?} {text}"
            );
        }
    }

    #[test]
    fn a_search_covers_one_range() {
        assert_eq!(scan_range(&[]).unwrap(), (AddressSpace::EeRam, 0, 0));
        let r = |space: &str, address, length| cdp::AddressRange {
            space: space.into(),
            address,
            length,
        };
        assert_eq!(
            scan_range(&[r("ee-ram", 0x1000, 0x100)]).unwrap(),
            (AddressSpace::EeRam, 0x1000, 0x1100)
        );
        assert_eq!(
            scan_range(&[r("ee", 0x8010_0000, 0x10)]).unwrap(),
            (AddressSpace::EeRam, 0x10_0000, 0x10_0010)
        );
        assert!(scan_range(&[r("ee-ram", 0, 4), r("ee-ram", 8, 4)]).is_err());
    }
}
