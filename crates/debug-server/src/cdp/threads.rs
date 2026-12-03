//! CDP's Threads service: the EE kernel's and IOP `thbase`'s threads, read
//! in place, and the calls a thread is in, walked from its registers (the
//! walk `ps2debug.v1`'s `Os.StackWalk` makes, for both CPUs here).

use ps2_analysis::Cpu;
use ps2_debug::{
    AddressSpace,
    os::{self, ThreadStatus},
};
use tonic::{Request, Response, Status};

use super::{
    Cdp, Reply,
    describe::{EE, IOP, space_id},
};
use crate::{
    cdp_proto::{
        self as cdp, AddressRange, CallStackReply, CallStackRequest, ListThreadsReply,
        ListThreadsRequest, ThreadState, threads_server::Threads,
    },
    proto::IndexRegion,
    trace::walk_stack,
};

/// The CPU a request names: the EE when it names none.
fn cpu(id: &str) -> Result<Cpu, Status> {
    match id {
        "" | EE => Ok(Cpu::Ee),
        IOP => Ok(Cpu::Iop),
        other => Err(Status::not_found(format!("no CPU {other:?}"))),
    }
}

fn state(status: ThreadStatus) -> ThreadState {
    match status {
        ThreadStatus::Running => ThreadState::Running,
        ThreadStatus::Ready => ThreadState::Ready,
        ThreadStatus::Waiting => ThreadState::Waiting,
        ThreadStatus::Suspended => ThreadState::Suspended,
        ThreadStatus::WaitingSuspended => ThreadState::WaitingSuspended,
        ThreadStatus::Dormant => ThreadState::Dormant,
        ThreadStatus::Other(_) => ThreadState::Unspecified,
    }
}

/// What a waiting thread waits for, in the kernels' own numbering (PCSX2's
/// `EEWaitStatus` and `IOPWaitStatus`). The EE kernel's ids are table
/// indexes; `thbase` makes its ids from the object's address, so those
/// read better in hex.
fn wait(cpu: Cpu, t: &os::Thread) -> String {
    if !matches!(t.status, ThreadStatus::Waiting | ThreadStatus::WaitingSuspended) {
        return String::new();
    }
    let id = match cpu {
        Cpu::Ee => t.wait_id.to_string(),
        Cpu::Iop => format!("{:#x}", t.wait_id),
    };
    match (cpu, t.wait_kind) {
        (_, 1) => "sleep".into(),
        (Cpu::Ee, 2) | (Cpu::Iop, 3) => format!("semaphore {id}"),
        (Cpu::Iop, 2) => "delay".into(),
        (Cpu::Iop, 4) => format!("event flag {id}"),
        (Cpu::Iop, 5) => format!("mailbox {id}"),
        (Cpu::Iop, 6) => format!("variable pool {id}"),
        (Cpu::Iop, 7) => format!("fixed pool {id}"),
        (_, kind) => format!("wait type {kind}"),
    }
}

fn to_wire(cpu: Cpu, t: &os::Thread) -> cdp::Thread {
    let (cpu_id, space, mask) = match cpu {
        Cpu::Ee => (EE, AddressSpace::EeVirtual, u32::MAX),
        Cpu::Iop => (IOP, AddressSpace::IopRam, 0x001f_ffff),
    };
    let stack = (t.stack_size > 0).then(|| AddressRange {
        space: space_id(space).into(),
        address: u64::from(t.stack & mask),
        length: u64::from(t.stack_size),
    });
    cdp::Thread {
        id: t.id.to_string(),
        cpu: cpu_id.into(),
        name: String::new(),
        state: state(t.status).into(),
        pc: u64::from(t.pc),
        sp: u64::from(t.sp),
        entry: u64::from(t.entry),
        priority: t.priority,
        wait: wait(cpu, t),
        stack,
    }
}

#[tonic::async_trait]
impl Threads for Cdp {
    async fn list(&self, request: Request<ListThreadsRequest>) -> Reply<ListThreadsReply> {
        let cpu = cpu(&request.into_inner().cpu)?;
        let threads = self
            .0
            .host
            .call(move |system, _| match cpu {
                Cpu::Ee => os::ee_threads(system),
                Cpu::Iop => os::iop_threads(system),
            })
            .await?;
        Ok(Response::new(ListThreadsReply {
            threads: threads.iter().map(|t| to_wire(cpu, t)).collect(),
        }))
    }

    async fn call_stack(&self, request: Request<CallStackRequest>) -> Reply<CallStackReply> {
        let request = request.into_inner();
        let cpu = cpu(&request.cpu)?;
        let thread = match request.thread.as_str() {
            "" => None,
            id => Some(id.parse::<u32>().map_err(|_| {
                Status::invalid_argument(format!("{id:?} is not a thread id from Threads.List"))
            })?),
        };
        let region = match cpu {
            Cpu::Ee => IndexRegion::IndexEeRam,
            Cpu::Iop => IndexRegion::IndexIopRam,
        };
        let index = self.0.shared.analysis.indexes[region as usize].ready();
        let frames = self
            .0
            .host
            .call(move |system, _| walk_stack(system, cpu, thread, index.as_deref()))
            .await??;
        // The symbol map holds the EE program's symbols.
        let symbols = self.0.shared.analysis.symbols();
        let name = |entry: Option<u32>| match cpu {
            Cpu::Ee => entry.and_then(|e| symbols.at(e)).map(|s| s.name.clone()),
            Cpu::Iop => None,
        };
        let frames = frames
            .into_iter()
            .map(|f| cdp::StackFrame {
                pc: u64::from(f.pc),
                sp: u64::from(f.sp),
                function: f.entry.map(u64::from),
                function_name: name(f.entry).unwrap_or_default(),
                frame_size: f.stack_size,
            })
            .collect();
        Ok(Response::new(CallStackReply { frames }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(status: ThreadStatus, wait_kind: u32, wait_id: u32) -> os::Thread {
        os::Thread {
            id: 7,
            status,
            pc: 0x10_0000,
            sp: 0x1f0_0000,
            ra: 0,
            entry: 0x10_0000,
            priority: 64,
            wait_kind,
            wait_id,
            stack: 0x81_0000,
            stack_size: 0x4000,
        }
    }

    #[test]
    fn waits_are_named_in_each_kernel_numbering() {
        let waiting = |cpu, kind| wait(cpu, &thread(ThreadStatus::Waiting, kind, 4));
        assert_eq!(waiting(Cpu::Ee, 1), "sleep");
        assert_eq!(waiting(Cpu::Ee, 2), "semaphore 4");
        assert_eq!(waiting(Cpu::Iop, 2), "delay");
        assert_eq!(waiting(Cpu::Iop, 3), "semaphore 0x4");
        assert_eq!(waiting(Cpu::Iop, 4), "event flag 0x4");
        assert_eq!(wait(Cpu::Ee, &thread(ThreadStatus::Ready, 2, 4)), "", "not waiting");
    }

    #[test]
    fn iop_stacks_are_in_iop_ram() {
        let wire = to_wire(Cpu::Iop, &thread(ThreadStatus::Ready, 0, 0));
        let stack = wire.stack.unwrap();
        assert_eq!((wire.id.as_str(), wire.cpu.as_str()), ("7", IOP));
        assert_eq!(
            (stack.space.as_str(), stack.address, stack.length),
            ("iop-ram", 0x1_0000, 0x4000)
        );
        assert_eq!(wire.state, ThreadState::Ready as i32);
    }
}
