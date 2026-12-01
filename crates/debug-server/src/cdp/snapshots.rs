//! CDP's Snapshots service: copies of memory kept in the emulator, the same
//! store `ps2debug.v1`'s Snapshots uses, so a snapshot taken through either
//! protocol shows in both. A snapshot holds a whole memory space (EE RAM,
//! IOP RAM or the scratchpad); an address in the EE's virtual space is
//! folded to the memory it reaches.

use ps2_analysis::address;
use ps2_debug::AddressSpace;
use tonic::{Request, Response, Status};

use super::{
    Cdp, Reply,
    describe::{space_from_id, space_id},
};
use crate::{
    cdp_proto::{self as cdp, snapshots_server::Snapshots},
    search::{MAX_HISTORY_BYTES, SnapshotMeta},
};

/// Spans a diff returns by default, and spans it counts at most.
const DEFAULT_CHANGES: u32 = 1000;
const MAX_CHANGES: usize = 100_000;
/// The EE's scratchpad, as its virtual space maps it.
const SCRATCHPAD_BASE: u32 = 0x7000_0000;
const SCRATCHPAD_SIZE: u32 = 0x4000;
/// EE RAM's size.
const EE_RAM_SIZE: u32 = 0x0200_0000;

/// The memory space a snapshot of an address holds, and the address's
/// offset in it.
pub(crate) fn snapshot_place(space: &str, address: u64) -> Result<(AddressSpace, usize), Status> {
    let space = space_from_id(if space.is_empty() { "ee-ram" } else { space })
        .ok_or_else(|| Status::not_found(format!("no memory space {space:?}")))?;
    let refuse = || {
        Status::invalid_argument(
            "snapshots hold EE RAM, IOP RAM or the scratchpad, and this is none",
        )
    };
    let at = u32::try_from(address).map_err(|_| refuse())?;
    match space {
        AddressSpace::EeRam | AddressSpace::IopRam | AddressSpace::Scratchpad => {
            Ok((space, at as usize))
        }
        AddressSpace::EeVirtual => {
            if (SCRATCHPAD_BASE..SCRATCHPAD_BASE + SCRATCHPAD_SIZE).contains(&at) {
                return Ok((AddressSpace::Scratchpad, (at - SCRATCHPAD_BASE) as usize));
            }
            let physical = address::normalize(at, false);
            if physical < EE_RAM_SIZE {
                Ok((AddressSpace::EeRam, physical as usize))
            } else {
                Err(refuse())
            }
        }
        _ => Err(refuse()),
    }
}

fn info(m: &SnapshotMeta) -> cdp::SnapshotInfo {
    cdp::SnapshotInfo {
        id: m.id.to_string(),
        name: m.name.clone(),
        frame: m.field,
        bytes: m.size,
        taken_ms: m.taken_ms,
    }
}

fn snapshot_id(id: &str) -> Result<u32, Status> {
    id.parse().map_err(|_| Status::not_found(format!("no snapshot {id:?}")))
}

#[tonic::async_trait]
impl Snapshots for Cdp {
    async fn take(&self, request: Request<cdp::TakeSnapshotRequest>) -> Reply<cdp::SnapshotInfo> {
        let r = request.into_inner();
        // The space the ranges are in; a snapshot holds one whole space.
        let mut space = None;
        for range in &r.ranges {
            let (s, _) = snapshot_place(&range.space, range.address)?;
            if space.is_some_and(|other| other != s) {
                return Err(Status::invalid_argument("a snapshot holds one memory space here"));
            }
            space = Some(s);
        }
        let space = space.unwrap_or(AddressSpace::EeRam);
        let name = if r.name.is_empty() {
            format!("snapshot {}", self.0.snapshots().len() + 1)
        } else {
            r.name
        };
        Ok(Response::new(info(&self.0.take_snapshot(name, space).await?)))
    }

    async fn list(&self, _: Request<cdp::ListSnapshotsRequest>) -> Reply<cdp::ListSnapshotsReply> {
        let snapshots = self.0.snapshots().iter().map(info).collect();
        Ok(Response::new(cdp::ListSnapshotsReply { snapshots }))
    }

    async fn drop(
        &self,
        request: Request<cdp::DropSnapshotRequest>,
    ) -> Reply<cdp::DropSnapshotReply> {
        self.0.drop_snapshot(snapshot_id(&request.into_inner().id)?)?;
        Ok(Response::new(cdp::DropSnapshotReply {}))
    }

    async fn diff(
        &self,
        request: Request<cdp::DiffSnapshotsRequest>,
    ) -> Reply<cdp::DiffSnapshotsReply> {
        let r = request.into_inner();
        let to = if r.to.is_empty() { None } else { Some(snapshot_id(&r.to)?) };
        let limit = match r.limit {
            0 => DEFAULT_CHANGES,
            n => n,
        } as usize;
        // Counted up to MAX_CHANGES for `total`; the first `limit` are sent.
        let (space, spans, next) =
            self.0.diff_snapshots(snapshot_id(&r.from)?, to, 4, 0, MAX_CHANGES).await?;
        let total = spans.len() as u64 + u64::from(next.is_some());
        let changes = spans
            .into_iter()
            .take(limit)
            .map(|c| cdp::SnapshotChange {
                range: Some(cdp::AddressRange {
                    space: space_id(space).into(),
                    address: c.offset as u64,
                    length: c.length as u64,
                }),
                before: c.before,
                after: c.after,
            })
            .collect();
        Ok(Response::new(cdp::DiffSnapshotsReply { changes, total }))
    }

    async fn history(
        &self,
        request: Request<cdp::SnapshotHistoryRequest>,
    ) -> Reply<cdp::SnapshotHistoryReply> {
        let range =
            request.into_inner().range.ok_or_else(|| Status::invalid_argument("no range given"))?;
        if range.length as usize > MAX_HISTORY_BYTES {
            return Err(Status::invalid_argument(format!(
                "a history shows at most {MAX_HISTORY_BYTES} bytes"
            )));
        }
        let (space, offset) = snapshot_place(&range.space, range.address)?;
        let values = self
            .0
            .snapshot_history(space, offset, range.length.max(1) as usize)
            .into_iter()
            .map(|(m, data)| cdp::SnapshotValue { snapshot: Some(info(&m)), data })
            .collect();
        Ok(Response::new(cdp::SnapshotHistoryReply { values }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_addresses_fold_to_the_memory_they_reach() {
        assert_eq!(snapshot_place("ee", 0x0012_3450).unwrap(), (AddressSpace::EeRam, 0x12_3450));
        assert_eq!(snapshot_place("ee", 0x8012_3450).unwrap(), (AddressSpace::EeRam, 0x12_3450));
        assert_eq!(snapshot_place("ee", 0x2012_3450).unwrap(), (AddressSpace::EeRam, 0x12_3450));
        assert_eq!(snapshot_place("ee", 0x7000_0010).unwrap(), (AddressSpace::Scratchpad, 0x10));
        assert_eq!(snapshot_place("iop-ram", 0x1000).unwrap(), (AddressSpace::IopRam, 0x1000));
        assert_eq!(snapshot_place("", 0x40).unwrap(), (AddressSpace::EeRam, 0x40));
        let io = snapshot_place("ee", 0x1000_0000).unwrap_err();
        assert_eq!(io.code(), tonic::Code::InvalidArgument);
        assert_eq!(snapshot_place("nope", 0).unwrap_err().code(), tonic::Code::NotFound);
    }
}
