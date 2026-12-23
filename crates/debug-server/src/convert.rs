//! Conversions between the wire types and the engine's.

use ps2_debug::{
    AccessKind, Action, AddressSpace, Breakpoint, Compare, Condition, DebugError, Event, Numbered,
    Operand, PointId, Processor, Register, StopReason, WatchHit, Watchpoint,
};
use tonic::Status;

use crate::proto::{self, paused::Reason, set_register_request::File};

pub(crate) fn u128_to_wire(value: u128) -> proto::U128 {
    proto::U128 { lo: value as u64, hi: (value >> 64) as u64 }
}

pub(crate) fn u128_from_wire(value: proto::U128) -> u128 {
    u128::from(value.lo) | (u128::from(value.hi) << 64)
}

pub(crate) fn space_from_wire(space: i32) -> Result<AddressSpace, Status> {
    use proto::AddressSpace as W;
    Ok(match W::try_from(space).unwrap_or(W::Unspecified) {
        W::EeVirtual => AddressSpace::EeVirtual,
        W::EeRam => AddressSpace::EeRam,
        W::Scratchpad => AddressSpace::Scratchpad,
        W::Bios => AddressSpace::Bios,
        W::IopRam => AddressSpace::IopRam,
        W::Vu0Code => AddressSpace::Vu0Code,
        W::Vu0Data => AddressSpace::Vu0Data,
        W::Vu1Code => AddressSpace::Vu1Code,
        W::Vu1Data => AddressSpace::Vu1Data,
        W::GsLocal => AddressSpace::GsLocal,
        W::IopBus => AddressSpace::IopBus,
        W::Unspecified => return Err(Status::invalid_argument("unknown address space")),
    })
}

pub(crate) fn space_to_wire(space: AddressSpace) -> proto::AddressSpace {
    use proto::AddressSpace as W;
    match space {
        AddressSpace::EeVirtual => W::EeVirtual,
        AddressSpace::EeRam => W::EeRam,
        AddressSpace::Scratchpad => W::Scratchpad,
        AddressSpace::Bios => W::Bios,
        AddressSpace::IopRam => W::IopRam,
        AddressSpace::Vu0Code => W::Vu0Code,
        AddressSpace::Vu0Data => W::Vu0Data,
        AddressSpace::Vu1Code => W::Vu1Code,
        AddressSpace::Vu1Data => W::Vu1Data,
        AddressSpace::GsLocal => W::GsLocal,
        AddressSpace::IopBus => W::IopBus,
    }
}

pub(crate) fn action_from_wire(action: i32) -> Action {
    match proto::Action::try_from(action) {
        Ok(proto::Action::Log) => Action::Log,
        _ => Action::Break,
    }
}

pub(crate) fn action_to_wire(action: Action) -> i32 {
    match action {
        Action::Break => proto::Action::Break,
        Action::Log => proto::Action::Log,
    }
    .into()
}

pub(crate) fn kind_from_wire(kind: i32) -> AccessKind {
    match proto::AccessKind::try_from(kind) {
        Ok(proto::AccessKind::Write) => AccessKind::Write,
        Ok(proto::AccessKind::ReadWrite) => AccessKind::ReadWrite,
        _ => AccessKind::Read,
    }
}

pub(crate) fn kind_to_wire(kind: AccessKind) -> i32 {
    match kind {
        AccessKind::Read => proto::AccessKind::Read,
        AccessKind::Write => proto::AccessKind::Write,
        AccessKind::ReadWrite => proto::AccessKind::ReadWrite,
    }
    .into()
}

fn operand_from_wire(operand: Option<proto::Operand>) -> Result<Operand, Status> {
    use proto::operand::Kind;
    let missing = || Status::invalid_argument("a condition operand is missing");
    Ok(match operand.and_then(|o| o.kind).ok_or_else(missing)? {
        Kind::Constant(value) => Operand::Const(value),
        Kind::Gpr(index) => {
            let index = u8::try_from(index).ok().filter(|&i| i < 32);
            Operand::Gpr(index.ok_or_else(|| Status::invalid_argument("no such GPR"))?)
        }
        Kind::Pc(_) => Operand::Pc,
        Kind::Memory(memory) => Operand::Memory {
            space: space_from_wire(memory.space)?,
            offset: memory.offset,
            size: match memory.size {
                size @ (1 | 2 | 4 | 8) => size as u8,
                _ => {
                    return Err(Status::invalid_argument("memory operands are 1, 2, 4 or 8 bytes"));
                }
            },
        },
    })
}

fn operand_to_wire(operand: Operand) -> proto::Operand {
    use proto::operand::Kind;
    let kind = match operand {
        Operand::Const(value) => Kind::Constant(value),
        Operand::Gpr(index) => Kind::Gpr(u32::from(index)),
        Operand::Pc => Kind::Pc(true),
        Operand::Memory { space, offset, size } => Kind::Memory(proto::MemoryOperand {
            space: space_to_wire(space).into(),
            offset,
            size: u32::from(size),
        }),
    };
    proto::Operand { kind: Some(kind) }
}

pub(crate) fn condition_from_wire(condition: proto::Condition) -> Result<Condition, Status> {
    use proto::condition::Compare as W;
    let compare = match W::try_from(condition.compare).unwrap_or(W::Equal) {
        W::Equal => Compare::Equal,
        W::NotEqual => Compare::NotEqual,
        W::Less => Compare::Less,
        W::LessOrEqual => Compare::LessOrEqual,
        W::Greater => Compare::Greater,
        W::GreaterOrEqual => Compare::GreaterOrEqual,
    };
    Ok(Condition {
        left: operand_from_wire(condition.left)?,
        compare,
        right: operand_from_wire(condition.right)?,
    })
}

fn condition_to_wire(condition: Condition) -> proto::Condition {
    use proto::condition::Compare as W;
    let compare = match condition.compare {
        Compare::Equal => W::Equal,
        Compare::NotEqual => W::NotEqual,
        Compare::Less => W::Less,
        Compare::LessOrEqual => W::LessOrEqual,
        Compare::Greater => W::Greater,
        Compare::GreaterOrEqual => W::GreaterOrEqual,
    };
    proto::Condition {
        left: Some(operand_to_wire(condition.left)),
        compare: compare.into(),
        right: Some(operand_to_wire(condition.right)),
    }
}

pub(crate) fn breakpoint_to_wire(breakpoint: &Breakpoint) -> proto::BreakpointInfo {
    proto::BreakpointInfo {
        id: breakpoint.id.0,
        client: breakpoint.owner.0,
        address: breakpoint.spec.address,
        condition: breakpoint.spec.condition.map(condition_to_wire),
        hit_count: breakpoint.spec.hit_count,
        action: action_to_wire(breakpoint.spec.action),
        hits: breakpoint.hits,
        enabled: breakpoint.enabled,
    }
}

pub(crate) fn watchpoint_to_wire(watch: &Watchpoint) -> proto::WatchpointInfo {
    proto::WatchpointInfo {
        id: watch.id.0,
        client: watch.owner.0,
        space: space_to_wire(watch.spec.space).into(),
        offset: watch.spec.offset,
        length: watch.spec.len,
        kind: kind_to_wire(watch.spec.kind),
        value: watch.spec.value.map(u128_to_wire),
        action: action_to_wire(watch.spec.action),
        hits: watch.hits,
        enabled: watch.enabled,
    }
}

fn hit_to_wire(hit: &WatchHit, message: String) -> proto::WatchHit {
    proto::WatchHit {
        id: hit.id.0,
        pc: hit.pc,
        address: hit.address,
        size: u32::from(hit.size),
        write: hit.write,
        value: Some(u128_to_wire(hit.value)),
        action: action_to_wire(hit.action),
        iop: hit.cpu == Processor::Iop,
        message,
    }
}

pub(crate) fn event_to_wire(numbered: Numbered) -> proto::Event {
    use proto::event::Kind;
    let kind = match numbered.event {
        Event::Paused { reason, pc, cpu, message } => {
            let mut paused =
                proto::Paused { pc, iop: cpu == Processor::Iop, message, ..Default::default() };
            let code = match reason {
                StopReason::Requested(client) => {
                    paused.client = client.0;
                    Reason::Requested
                }
                StopReason::Breakpoint(PointId(id)) => {
                    paused.breakpoint = id;
                    Reason::Breakpoint
                }
                StopReason::Watchpoint(hit) => {
                    paused.watch = Some(hit_to_wire(&hit, String::new()));
                    Reason::Watchpoint
                }
                StopReason::Step => Reason::Step,
                StopReason::RunTo => Reason::RunTo,
                StopReason::FrameAdvance => Reason::FrameAdvance,
                StopReason::Error(error) => {
                    paused.error = error.to_string();
                    Reason::Error
                }
            };
            paused.reason = code.into();
            Kind::Paused(paused)
        }
        Event::Resumed => Kind::Resumed(true),
        Event::BreakpointLogged { id, pc, cpu, message } => {
            Kind::BreakpointLogged(proto::BreakpointLogged {
                id: id.0,
                pc,
                iop: cpu == Processor::Iop,
                message,
            })
        }
        Event::WatchLogged { hit, message } => Kind::WatchLogged(hit_to_wire(&hit, message)),
    };
    proto::Event { sequence: numbered.sequence, kind: Some(kind) }
}

pub(crate) fn debug_error(error: DebugError) -> Status {
    match error {
        DebugError::NotPaused => Status::failed_precondition(error.to_string()),
        DebugError::NoSuchPoint(_) => Status::not_found(error.to_string()),
        DebugError::NotWatchable => Status::invalid_argument(error.to_string()),
    }
}

pub(crate) fn register_from_wire(file: i32, index: u32) -> Result<Register, Status> {
    let index = u8::try_from(index).map_err(|_| Status::invalid_argument("no such register"))?;
    Ok(
        match File::try_from(file).map_err(|_| Status::invalid_argument("unknown register file"))? {
            File::EePc => Register::EePc,
            File::EeGpr => Register::EeGpr(index),
            File::EeHi => Register::EeHi,
            File::EeLo => Register::EeLo,
            File::EeCop0 => Register::EeCop0(index),
            File::EeFpr => Register::EeFpr(index),
            File::EeFcr31 => Register::EeFcr31,
            File::Vu0Vf => Register::Vu0Vf(index),
            File::Vu0Vi => Register::Vu0Vi(index),
            File::IopPc => Register::IopPc,
            File::IopGpr => Register::IopGpr(index),
            File::IopCop0 => Register::IopCop0(index),
        },
    )
}

pub(crate) fn vector(words: [u32; 4]) -> proto::Vector {
    let [x, y, z, w] = words;
    proto::Vector { x, y, z, w }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_values_round_trip() {
        let value = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
        assert_eq!(u128_from_wire(u128_to_wire(value)), value);
    }

    #[test]
    fn every_space_round_trips() {
        for space in AddressSpace::ALL {
            assert_eq!(space_from_wire(space_to_wire(space).into()).unwrap(), space);
        }
        assert!(space_from_wire(0).is_err(), "unspecified is refused");
    }
}
