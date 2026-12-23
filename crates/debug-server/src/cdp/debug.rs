//! CDP's Breakpoints, Memory, Registers and Code services over the engine.

use ps2_debug::{
    AccessKind, Action, AddressSpace, BreakpointSpec, ClientId, EeRegisters, IopRegisters,
    MemoryError, PointId, Processor, Rule, WatchSpec, registers, space,
};
use ps2_ee::Instruction;
use tonic::{Request, Response, Status};

use ps2_analysis::hints::HintLevel;

use super::{Cdp, Reply, describe};
use crate::{
    MAX_MESSAGE_BYTES,
    cdp_proto::{
        self as cdp, BreakpointAction, BreakpointKind, InstructionFlow,
        breakpoints_server::Breakpoints, code_server::Code, memory_server::Memory,
        registers_server::Registers,
    },
    convert::debug_error,
    hints,
    proto::IndexRegion,
};
use describe::{EE, IOP};

/// Most instructions one `Disassemble` returns.
const MAX_LINES: u32 = 4096;
/// Space for a reply's framing around the data (per read).
const READ_OVERHEAD: u64 = 64;
/// Most reads in one `ReadMany`.
const MAX_BATCH: usize = 65536;

pub(super) fn space_of(id: &str) -> Result<AddressSpace, Status> {
    AddressSpace::from_id(id).ok_or_else(|| Status::not_found(format!("no memory space {id:?}")))
}

fn address32(address: u64) -> Result<u32, Status> {
    u32::try_from(address).map_err(|_| Status::invalid_argument("PS2 addresses are 32-bit"))
}

/// Watchpoints are on the EE's virtual addresses, main RAM or the boot ROM.
fn watch_space(cpu: Processor, id: &str) -> Result<AddressSpace, Status> {
    match (cpu, space_of(id)?) {
        (
            Processor::Ee,
            space @ (AddressSpace::EeVirtual | AddressSpace::EeRam | AddressSpace::Bios),
        )
        | (Processor::Iop, space @ (AddressSpace::IopRam | AddressSpace::IopBus)) => Ok(space),
        (Processor::Ee, _) => Err(Status::unimplemented(
            "EE watchpoints work on the ee, ee-ram and bios spaces (the scratchpad is not on the bus)",
        )),
        (Processor::Iop, _) => {
            Err(Status::unimplemented("IOP watchpoints work on the iop-ram and iop spaces"))
        }
    }
}

/// The processor a breakpoint names (the EE when it names none).
fn processor(cpu: &str) -> Result<Processor, Status> {
    match cpu {
        "" | EE => Ok(Processor::Ee),
        IOP => Ok(Processor::Iop),
        other => Err(Status::not_found(format!("no CPU {other:?}"))),
    }
}

/// The CPU id a processor is described by.
pub(super) fn cpu_id(cpu: Processor) -> &'static str {
    match cpu {
        Processor::Ee => EE,
        Processor::Iop => IOP,
    }
}

fn action_from_wire(action: i32) -> Action {
    match BreakpointAction::try_from(action) {
        Ok(BreakpointAction::Log) => Action::Log,
        _ => Action::Break,
    }
}

fn action_to_wire(action: Action) -> i32 {
    match action {
        Action::Break => BreakpointAction::Pause,
        Action::Log => BreakpointAction::Log,
    }
    .into()
}

#[tonic::async_trait]
impl Breakpoints for Cdp {
    async fn set(
        &self,
        request: Request<cdp::SetBreakpointRequest>,
    ) -> Reply<cdp::SetBreakpointReply> {
        let mut breakpoint = request
            .into_inner()
            .breakpoint
            .ok_or_else(|| Status::invalid_argument("no breakpoint given"))?;
        if breakpoint.temporary {
            return Err(Status::unimplemented(
                "temporary breakpoints are not supported (use RunTo)",
            ));
        }
        let at = breakpoint.address.clone().unwrap_or_default();
        let action = action_from_wire(breakpoint.action);
        let hit_count = u32::try_from(breakpoint.hit_target).unwrap_or(u32::MAX);
        let kind = BreakpointKind::try_from(breakpoint.kind).unwrap_or(BreakpointKind::Unspecified);
        let cpu = processor(&breakpoint.cpu)?;
        let watch = !matches!(kind, BreakpointKind::Execute | BreakpointKind::Unspecified);
        let mut rule = Rule::new(cpu, watch, &breakpoint.condition, &breakpoint.log_format)
            .map_err(Status::invalid_argument)?;
        if watch {
            rule.hit_count = hit_count;
        }
        let id = match kind {
            BreakpointKind::Execute | BreakpointKind::Unspecified => {
                let code = match cpu {
                    Processor::Ee => matches!(at.space.as_str(), "" | "ee"),
                    Processor::Iop => matches!(at.space.as_str(), "" | "iop-ram" | "iop"),
                };
                if !code {
                    return Err(Status::unimplemented(
                        "execution breakpoints are on code addresses: space \"ee\" for the EE, \"iop-ram\" or \"iop\" for the IOP",
                    ));
                }
                let spec = BreakpointSpec {
                    cpu,
                    address: address32(at.address)?,
                    condition: None,
                    hit_count,
                    action,
                };
                self.0
                    .host
                    .call(move |system, debugger| {
                        let id = debugger.set_breakpoint(system, ClientId(0), spec);
                        debugger.set_rule(id, rule).map(|()| id)
                    })
                    .await?
                    .map_err(debug_error)?
            }
            BreakpointKind::Read | BreakpointKind::Write | BreakpointKind::Access => {
                let default = if cpu == Processor::Iop { "iop-ram" } else { "ee" };
                let space =
                    watch_space(cpu, if at.space.is_empty() { default } else { &at.space })?;
                let spec = WatchSpec {
                    space,
                    offset: at.address,
                    len: breakpoint.length.max(1),
                    kind: match kind {
                        BreakpointKind::Read => AccessKind::Read,
                        BreakpointKind::Write => AccessKind::Write,
                        _ => AccessKind::ReadWrite,
                    },
                    value: None,
                    action,
                };
                self.0
                    .host
                    .call(move |system, debugger| {
                        let id = debugger.set_watchpoint(system, ClientId(0), spec)?;
                        debugger.set_rule(id, rule).map(|()| id)
                    })
                    .await?
                    .map_err(debug_error)?
            }
        };
        if !breakpoint.enabled {
            self.0
                .host
                .call(move |_, debugger| debugger.set_enabled(id, false))
                .await?
                .map_err(debug_error)?;
        }
        breakpoint.id = u64::from(id.0);
        breakpoint.hits = 0;
        breakpoint.cpu = cpu_id(cpu).into();
        Ok(Response::new(cdp::SetBreakpointReply { breakpoint: Some(breakpoint) }))
    }

    async fn remove(
        &self,
        request: Request<cdp::RemoveBreakpointRequest>,
    ) -> Reply<cdp::RemoveBreakpointReply> {
        let id = point(request.into_inner().id)?;
        self.0
            .host
            .call(move |system, debugger| debugger.remove(system, id))
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(cdp::RemoveBreakpointReply {}))
    }

    async fn set_enabled(
        &self,
        request: Request<cdp::SetBreakpointEnabledRequest>,
    ) -> Reply<cdp::SetBreakpointEnabledReply> {
        let request = request.into_inner();
        let (id, enabled) = (point(request.id)?, request.enabled);
        self.0
            .host
            .call(move |_, debugger| debugger.set_enabled(id, enabled))
            .await?
            .map_err(debug_error)?;
        Ok(Response::new(cdp::SetBreakpointEnabledReply {}))
    }

    async fn list(
        &self,
        _: Request<cdp::ListBreakpointsRequest>,
    ) -> Reply<cdp::ListBreakpointsReply> {
        let breakpoints = self
            .0
            .host
            .call(|_, debugger| {
                let execute = debugger.breakpoints().map(|b| cdp::Breakpoint {
                    id: u64::from(b.id.0),
                    kind: BreakpointKind::Execute.into(),
                    cpu: cpu_id(b.spec.cpu).into(),
                    address: Some(cdp::Address {
                        space: if b.spec.cpu == Processor::Iop { "iop-ram" } else { "ee" }.into(),
                        address: u64::from(b.spec.address),
                    }),
                    length: 4,
                    condition: rule_text(debugger.rule(b.id), Rule::condition),
                    log_format: rule_text(debugger.rule(b.id), Rule::log_format),
                    action: action_to_wire(b.spec.action),
                    enabled: b.enabled,
                    hits: u64::from(b.hits),
                    hit_target: u64::from(b.spec.hit_count),
                    ..Default::default()
                });
                let watch = debugger.watchpoints().map(|w| cdp::Breakpoint {
                    id: u64::from(w.id.0),
                    kind: match w.spec.kind {
                        AccessKind::Read => BreakpointKind::Read,
                        AccessKind::Write => BreakpointKind::Write,
                        AccessKind::ReadWrite => BreakpointKind::Access,
                    }
                    .into(),
                    cpu: cpu_id(w.cpu).into(),
                    address: Some(cdp::Address {
                        space: w.spec.space.id().into(),
                        address: w.spec.offset,
                    }),
                    length: w.spec.len,
                    action: action_to_wire(w.spec.action),
                    enabled: w.enabled,
                    hits: u64::from(w.hits),
                    condition: rule_text(debugger.rule(w.id), Rule::condition),
                    log_format: rule_text(debugger.rule(w.id), Rule::log_format),
                    hit_target: debugger.rule(w.id).map_or(0, |r| u64::from(r.hit_count)),
                    ..Default::default()
                });
                execute.chain(watch).collect()
            })
            .await?;
        Ok(Response::new(cdp::ListBreakpointsReply { breakpoints }))
    }
}

fn rule_text(rule: Option<&Rule>, text: impl Fn(&Rule) -> &str) -> String {
    rule.map(|r| text(r).to_owned()).unwrap_or_default()
}

fn point(id: u64) -> Result<PointId, Status> {
    u32::try_from(id).map(PointId).map_err(|_| Status::not_found(format!("no breakpoint {id}")))
}

/// One read: the bytes, with device registers peeked and what could not be read zeroed and reported.
fn read(
    system: &mut ps2_system::System,
    space: AddressSpace,
    address: u64,
    length: u64,
) -> cdp::ReadMemoryReply {
    let mut data = vec![0; length as usize];
    let unreadable = space::peek(system, space, address, &mut data)
        .into_iter()
        .map(|(offset, length)| cdp::ByteSpan { offset, length })
        .collect();
    cdp::ReadMemoryReply { data, unreadable }
}

fn checked_range(range: Option<cdp::AddressRange>) -> Result<(AddressSpace, u64, u64), Status> {
    let range = range.ok_or_else(|| Status::invalid_argument("no range given"))?;
    if range.length > MAX_MESSAGE_BYTES as u64 - READ_OVERHEAD {
        return Err(Status::invalid_argument("read longer than the largest message"));
    }
    Ok((space_of(&range.space)?, range.address, range.length))
}

#[tonic::async_trait]
impl Memory for Cdp {
    async fn read(&self, request: Request<cdp::ReadMemoryRequest>) -> Reply<cdp::ReadMemoryReply> {
        // Every read is a peek: device registers are read without side effects.
        let (space, address, length) = checked_range(request.into_inner().range)?;
        let reply = self.0.host.call(move |system, _| read(system, space, address, length)).await?;
        Ok(Response::new(reply))
    }

    async fn read_many(&self, request: Request<cdp::ReadManyRequest>) -> Reply<cdp::ReadManyReply> {
        let ranges = request.into_inner().ranges;
        if ranges.len() > MAX_BATCH {
            return Err(Status::invalid_argument("more reads than a batch holds"));
        }
        let total = ranges.iter().fold(0u64, |sum, r| sum.saturating_add(r.length + READ_OVERHEAD));
        if total > MAX_MESSAGE_BYTES as u64 {
            return Err(Status::invalid_argument("reads longer than the largest message"));
        }
        let reads =
            ranges.into_iter().map(|r| checked_range(Some(r))).collect::<Result<Vec<_>, _>>()?;
        let results = self
            .0
            .host
            .call(move |system, _| {
                reads.into_iter().map(|(s, a, l)| read(system, s, a, l)).collect()
            })
            .await?;
        Ok(Response::new(cdp::ReadManyReply { results }))
    }

    async fn write(
        &self,
        request: Request<cdp::WriteMemoryRequest>,
    ) -> Reply<cdp::WriteMemoryReply> {
        let request = request.into_inner();
        let at = request.address.ok_or_else(|| Status::invalid_argument("no address given"))?;
        let space = space_of(&at.space)?;
        let (address, data) = (at.address, request.data);
        let length = data.len() as u64;
        let written =
            self.0.host.call(move |system, _| space::write(system, space, address, &data)).await?;
        let written = match written {
            Ok(()) => length,
            Err(MemoryError::Unmapped { offset }) => offset.saturating_sub(address),
            Err(MemoryError::ReadOnly) => {
                return Err(Status::permission_denied(format!("{} is read-only", at.space)));
            }
        };
        Ok(Response::new(cdp::WriteMemoryReply { written }))
    }

    type WatchStream = super::Streamed<cdp::MemoryChange>;

    async fn watch(&self, _: Request<cdp::WatchMemoryRequest>) -> Reply<Self::WatchStream> {
        Err(Status::unimplemented("memory watch is in ps2debug.v1 (Memory.Watch) for now"))
    }

    async fn translate(&self, _: Request<cdp::TranslateRequest>) -> Reply<cdp::TranslateReply> {
        Err(Status::unimplemented("address translation is not available yet"))
    }
}

#[tonic::async_trait]
impl Registers for Cdp {
    async fn read(
        &self,
        request: Request<cdp::ReadRegistersRequest>,
    ) -> Reply<cdp::ReadRegistersReply> {
        let request = request.into_inner();
        let groups = request.groups;
        let (values, isa) = match request.cpu.as_str() {
            "" | EE => {
                let r = self.0.host.call(|system, _| EeRegisters::capture(system)).await?;
                let values = describe::ee_values(&r).into_iter().filter(|(id, _)| {
                    groups.is_empty() || groups.iter().any(|g| g == describe::ee_group_of(id))
                });
                (values.collect(), "mips-r5900")
            }
            IOP => {
                let r = self.0.host.call(|system, _| IopRegisters::capture(system)).await?;
                let values = describe::iop_values(&r).into_iter().filter(|(id, _)| {
                    groups.is_empty() || groups.iter().any(|g| g == describe::iop_group_of(id))
                });
                (values.collect(), "mips-r3000")
            }
            other => return Err(Status::not_found(format!("no CPU {other:?}"))),
        };
        Ok(Response::new(cdp::ReadRegistersReply { values, isa: isa.into() }))
    }

    async fn write(
        &self,
        request: Request<cdp::WriteRegisterRequest>,
    ) -> Reply<cdp::WriteRegisterReply> {
        let request = request.into_inner();
        let cpu = if request.cpu.is_empty() { EE } else { request.cpu.as_str() };
        let register = describe::engine_register(cpu, &request.register).ok_or_else(|| {
            Status::invalid_argument(format!(
                "{cpu} has no writable register {:?}",
                request.register
            ))
        })?;
        let value = request.value.as_ref().map_or(0, describe::value_to_u128);
        self.0
            .host
            .call(move |system, _| registers::set_register(system, register, value))
            .await?
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        Ok(Response::new(cdp::WriteRegisterReply {}))
    }
}

/// How control leaves an instruction, from its disassembly.
fn flow(mnemonic: &str, operands: &str) -> InstructionFlow {
    match mnemonic {
        "jal" | "jalr" | "bltzal" | "bgezal" | "bltzall" | "bgezall" => InstructionFlow::Call,
        "jr" if operands == "ra" => InstructionFlow::Return,
        "eret" => InstructionFlow::Return,
        "j" | "jr" => InstructionFlow::Jump,
        "syscall" => InstructionFlow::Syscall,
        ".word" => InstructionFlow::Invalid,
        m if m.starts_with('b') && m != "break" => InstructionFlow::Branch,
        _ => InstructionFlow::Normal,
    }
}

/// A disassembled instruction as CDP returns it.
pub(crate) fn instruction(address: u32, word: u32, after_branch: bool) -> cdp::Instruction {
    let text = ps2_ee::disassemble(Instruction(word), address);
    let (mnemonic, operands) = match text.split_once(char::is_whitespace) {
        Some((m, rest)) => (m.to_owned(), rest.trim().to_owned()),
        None => (text.clone(), String::new()),
    };
    let flow = flow(&mnemonic, &operands);
    let target = match flow {
        InstructionFlow::Branch | InstructionFlow::Call | InstructionFlow::Jump => operands
            .rsplit(", ")
            .next()
            .and_then(|last| last.strip_prefix("0x"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok()),
        _ => None,
    };
    cdp::Instruction {
        address: u64::from(address),
        bytes: word.to_le_bytes().to_vec(),
        mnemonic,
        operands,
        text,
        target,
        flow: flow.into(),
        in_delay_slot: after_branch,
        hint: String::new(),
    }
}

/// Whether the instruction after this one is in its delay slot (every
/// branch, jump, call and return but `eret`).
fn has_delay_slot(line: &cdp::Instruction) -> bool {
    matches!(
        InstructionFlow::try_from(line.flow),
        Ok(InstructionFlow::Branch
            | InstructionFlow::Call
            | InstructionFlow::Jump
            | InstructionFlow::Return)
    ) && line.mnemonic != "eret"
}

#[tonic::async_trait]
impl Code for Cdp {
    async fn disassemble(
        &self,
        request: Request<cdp::DisassembleRequest>,
    ) -> Reply<cdp::DisassembleReply> {
        let request = request.into_inner();
        let cpu = if request.cpu.is_empty() { EE } else { request.cpu.as_str() };
        let default_space = match cpu {
            EE => "ee",
            IOP => "iop-ram",
            other => return Err(Status::not_found(format!("no CPU {other:?}"))),
        };
        if !request.isa.is_empty() && !matches!(request.isa.as_str(), "mips-r5900" | "mips-r3000") {
            return Err(Status::unimplemented(format!("no {} disassembler here", request.isa)));
        }
        let at = request.address.unwrap_or_default();
        let space = space_of(if at.space.is_empty() { default_space } else { &at.space })?;
        // Bytes given: those, as if at the address, with no memory read and no hints.
        if !request.data.is_empty() {
            let start = (at.address & !3) as u32;
            let mut after_branch = false;
            let instructions = request
                .data
                .chunks_exact(4)
                .take(MAX_LINES as usize)
                .enumerate()
                .map(|(k, bytes)| {
                    let word = u32::from_le_bytes(bytes.try_into().expect("4-byte chunk"));
                    let line = instruction(start.wrapping_add(4 * k as u32), word, after_branch);
                    after_branch = has_delay_slot(&line);
                    line
                })
                .collect();
            return Ok(Response::new(cdp::DisassembleReply { instructions }));
        }
        let before = u64::from(request.before.min(MAX_LINES));
        let start = (at.address & !3).saturating_sub(4 * before);
        let count =
            u64::from(request.count.min(MAX_LINES)) + (at.address & !3).saturating_sub(start) / 4;
        // Hints run the code on a copy of the EE, so only EE code seen as the
        // EE sees it gets them.
        let level = match cdp::HintLevel::try_from(request.hints).unwrap_or_default() {
            _ if cpu != EE || space != AddressSpace::EeVirtual => None,
            cdp::HintLevel::None => None,
            cdp::HintLevel::Addresses => Some(HintLevel::Addresses),
            cdp::HintLevel::Full => Some(HintLevel::Full),
        };
        let shared = std::sync::Arc::clone(&self.0.shared);
        let index = shared.analysis.indexes[IndexRegion::IndexEeRam as usize].ready();
        let (words, hints) = self
            .0
            .host
            .call(move |system, debugger| {
                let mut words = Vec::with_capacity(count as usize);
                for k in 0..count {
                    let address = start + 4 * k;
                    let mut word = [0; 4];
                    if space::read(system, space, address, &mut word).is_err() {
                        break;
                    }
                    words.push((address, u32::from_le_bytes(word)));
                }
                let hints = level.map(|level| {
                    let lines: Vec<(u32, u32)> =
                        words.iter().map(|&(a, w)| (a as u32, w)).collect();
                    hints::hint(system, debugger, &lines, level, &shared.analysis, index.as_ref())
                });
                (words, hints.unwrap_or_default())
            })
            .await?;
        let mut hints = hints.into_iter();
        let mut after_branch = false;
        let instructions = words
            .into_iter()
            .map(|(address, word)| {
                let mut line = instruction(address as u32, word, after_branch);
                line.hint = hints.next().unwrap_or_default();
                after_branch = has_delay_slot(&line);
                line
            })
            .collect();
        Ok(Response::new(cdp::DisassembleReply { instructions }))
    }

    async fn search(
        &self,
        request: Request<cdp::CodeSearchRequest>,
    ) -> Reply<cdp::CodeSearchReply> {
        self.code_search(request).await
    }

    async fn assemble(&self, request: Request<cdp::AssembleRequest>) -> Reply<cdp::AssembleReply> {
        self.code_assemble(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disassembly_reports_flow_and_targets() {
        let call = instruction(0x8000_0000, 0x0c00_0400, false);
        assert_eq!(call.mnemonic, "jal");
        assert_eq!(call.flow, InstructionFlow::Call as i32);
        assert_eq!(call.target, Some(0x8000_1000));
        let branch = instruction(0x8000_1000, 0x1440_fffe, false);
        assert_eq!(branch.flow, InstructionFlow::Branch as i32);
        assert_eq!(branch.target, Some(0x8000_0ffc));
        assert_eq!(branch.operands, "v0, zero, 0x80000ffc");
        let ret = instruction(0, 0x03e0_0008, false);
        assert_eq!(ret.flow, InstructionFlow::Return as i32);
        assert_eq!(ret.target, None);
        assert_eq!(instruction(0, 0, true).flow, InstructionFlow::Normal as i32);
        assert!(instruction(0, 0, true).in_delay_slot);
        assert_eq!(instruction(0, 0x0000_000c, false).flow, InstructionFlow::Syscall as i32);
        assert_eq!(instruction(0, 0x4c00_0000, false).flow, InstructionFlow::Invalid as i32);
        assert_eq!(
            instruction(0, 0x0000_000d, false).flow,
            InstructionFlow::Normal as i32,
            "break is not a branch"
        );
    }
}
