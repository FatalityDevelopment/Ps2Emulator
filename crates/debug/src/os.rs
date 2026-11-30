//! What the guest's kernels keep about threads and modules, read in
//! place: EE threads (the EE kernel's thread table), IOP threads
//! (`thbase`'s list) and IOP modules (`loadcore`'s list).
//!
//! The structures and how to find them are what PCSX2's debugger uses
//! (`BiosDebugData`, its BIOS hooks); here they are found by searching
//! memory, so they read the same whenever asked. A kernel that is not up
//! yet, or not where expected, gives an empty list.

use ps2_system::System;

use crate::{AddressSpace, space};

/// Threads in the EE kernel's table.
const EE_THREADS: u32 = 256;
/// Bytes of one EE thread entry.
const EE_THREAD_SIZE: u32 = 0x4c;
/// Kernel code searched for the instructions that address the table.
const EE_KERNEL_SEARCH: u32 = 0x5000;
/// `sw v0, 0(v0); nop; nop`, a few instructions before the table's
/// address is built.
const EE_TABLE_PATTERN: [u32; 3] = [0xac42_0000, 0, 0];
/// List entries followed at most (a broken list ends there).
const LIST_LIMIT: usize = 1000;
/// IOP RAM is 2 MiB.
const IOP_MASK: u32 = 0x001f_ffff;

/// An EE thread's state, as the kernel numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadStatus {
    /// On the CPU.
    Running,
    /// Waiting for the CPU.
    Ready,
    /// Waiting for something (a semaphore, a sleep).
    Waiting,
    /// Suspended.
    Suspended,
    /// Waiting and suspended.
    WaitingSuspended,
    /// Created, not started (or exited).
    Dormant,
    /// A value the kernel does not use.
    Other(u32),
}

impl ThreadStatus {
    fn from_ee(status: u32) -> Self {
        match status {
            0x01 => Self::Running,
            0x02 => Self::Ready,
            0x04 => Self::Waiting,
            0x08 => Self::Suspended,
            0x0c => Self::WaitingSuspended,
            0x10 => Self::Dormant,
            other => Self::Other(other),
        }
    }
}

/// An EE or IOP thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    /// The kernel's thread id.
    pub id: u32,
    /// Its state.
    pub status: ThreadStatus,
    /// Where it runs, or will resume.
    pub pc: u32,
    /// Its stack pointer and return address (saved, or the CPU's for the
    /// running thread); 0 when not known.
    pub sp: u32,
    /// See `sp`.
    pub ra: u32,
    /// Where it started.
    pub entry: u32,
    /// Its current priority.
    pub priority: u32,
    /// What it waits for: a kind (kernel-specific) and the object's id.
    pub wait_kind: u32,
    /// See `wait_kind`.
    pub wait_id: u32,
    /// Its stack's lowest address and size.
    pub stack: u32,
    /// See `stack`.
    pub stack_size: u32,
}

/// A loaded IOP module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    /// Its name, as it registered.
    pub name: String,
    /// Major and minor version, a byte each.
    pub version: u16,
    /// Entry point.
    pub entry: u32,
    /// Its `gp`.
    pub gp: u32,
    /// Where its code is, and the sizes of its sections.
    pub text: u32,
    /// See `text`.
    pub text_size: u32,
    /// See `text`.
    pub data_size: u32,
    /// See `text`.
    pub bss_size: u32,
}

fn word(system: &mut System, space: AddressSpace, at: u32) -> Option<u32> {
    let mut bytes = [0; 4];
    space::read(system, space, u64::from(at), &mut bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn ee(system: &mut System, at: u32) -> Option<u32> {
    word(system, AddressSpace::EeRam, at & 0x01ff_ffff)
}

fn iop(system: &mut System, at: u32) -> Option<u32> {
    word(system, AddressSpace::IopRam, at & IOP_MASK)
}

fn iop_string(system: &mut System, at: u32) -> String {
    let mut text = String::new();
    for k in 0..64 {
        let mut byte = [0];
        let at = u64::from((at + k) & IOP_MASK);
        if space::read(system, AddressSpace::IopRam, at, &mut byte).is_err() || byte[0] == 0 {
            break;
        }
        text.push(char::from(byte[0]));
    }
    text
}

/// Where the EE kernel's thread table is (physical), found from the code
/// that addresses it.
pub fn ee_thread_table(system: &mut System) -> Option<u32> {
    let mut code = vec![0u8; EE_KERNEL_SEARCH as usize + 32];
    space::read(system, AddressSpace::EeRam, 0, &mut code).ok()?;
    let at = |k: usize| u32::from_le_bytes(code[k..k + 4].try_into().expect("4 bytes"));
    (0..EE_KERNEL_SEARCH as usize).step_by(4).find_map(|k| {
        let found = (0..3).all(|i| at(k + 4 * i) == EE_TABLE_PATTERN[i]);
        // The sixth instruction on holds the table's offset from 0x80010000
        // (and points 8 bytes in).
        found.then(|| (0x8001_0000u32 + u32::from(at(k + 24) as u16) - 8) & 0x003f_ffff)
    })
}

/// The EE kernel's threads.
pub fn ee_threads(system: &mut System) -> Vec<Thread> {
    let Some(table) = ee_thread_table(system) else { return Vec::new() };
    let mut threads = Vec::new();
    for id in 0..EE_THREADS {
        let base = table + id * EE_THREAD_SIZE;
        let field = |system: &mut System, offset: u32| ee(system, base + offset).unwrap_or(0);
        let status = field(system, 0x08);
        if status == 0 {
            continue;
        }
        let status = ThreadStatus::from_ee(status);
        let context = field(system, 0x10);
        let priorities = field(system, 0x18);
        // Saved registers: SA, FCSR and two words, then the GPRs from at.
        let saved =
            |system: &mut System, reg: u32| ee(system, context + 16 + (reg - 1) * 16).unwrap_or(0);
        let (pc, sp, ra) = if status == ThreadStatus::Running {
            (system.ee.pc(), system.ee.gpr(29) as u32, system.ee.gpr(31) as u32)
        } else {
            (field(system, 0x0c), saved(system, 29), saved(system, 31))
        };
        threads.push(Thread {
            id,
            status,
            pc,
            sp,
            ra,
            entry: field(system, 0x30),
            priority: priorities >> 16,
            wait_kind: field(system, 0x1c),
            wait_id: field(system, 0x20),
            stack: field(system, 0x3c),
            stack_size: field(system, 0x40),
        });
    }
    threads
}

/// Where `loadcore` keeps the head of the module list (IOP address).
fn iop_module_list(system: &mut System) -> Option<u32> {
    let boot_modes = iop(system, 0x3f0)?;
    if boot_modes == 0 {
        return None;
    }
    // `PsIIload` (loadcore's name) shortly before what 0x3f0 points to.
    let name = (0..0x50 / 4).map(|k| boot_modes.wrapping_sub(4 * k)).find(|&at| {
        iop(system, at) == Some(0x4949_7350) && iop(system, at + 4) == Some(0x6461_6f6c)
    });
    let core = match name {
        Some(at) => at + 0x18,
        None => boot_modes.wrapping_sub(0x20),
    };
    Some(core + 0x10)
}

/// The IOP's loaded modules, in load order (`sysmem` first).
pub fn iop_modules(system: &mut System) -> Vec<Module> {
    let Some(list) = iop_module_list(system) else { return Vec::new() };
    let mut modules = Vec::new();
    let mut at = iop(system, list).unwrap_or(0);
    while at != 0 && at & IOP_MASK == at && modules.len() < LIST_LIMIT {
        let field = |system: &mut System, offset: u32| iop(system, at + offset).unwrap_or(0);
        let name = match field(system, 4) {
            0 => "(no name)".to_owned(),
            p => iop_string(system, p),
        };
        modules.push(Module {
            name,
            version: field(system, 8) as u16,
            entry: field(system, 0x10),
            gp: field(system, 0x14),
            text: field(system, 0x18),
            text_size: field(system, 0x1c),
            data_size: field(system, 0x20),
            bss_size: field(system, 0x24),
        });
        at = field(system, 0);
    }
    modules
}

/// `thbase`'s export table: its name 12 bytes in.
fn thbase_exports(system: &mut System) -> Option<u32> {
    let mut ram = vec![0u8; (IOP_MASK + 1) as usize];
    space::read(system, AddressSpace::IopRam, 0, &mut ram).ok()?;
    ram.windows(8)
        .enumerate()
        .step_by(4)
        .find(|(k, w)| *w == b"thbase\0\0" && *k >= 12)
        .map(|(k, _)| k as u32 - 12)
}

/// The IOP kernel's threads.
pub fn iop_threads(system: &mut System) -> Vec<Thread> {
    let Some(exports) = thbase_exports(system) else { return Vec::new() };
    let version = iop(system, exports + 8).unwrap_or(0);
    // Export 3 builds the thread manager's address with lui and ori/addiu.
    let function = iop(system, exports + 0x20).unwrap_or(0);
    let manager = ((iop(system, function).unwrap_or(0) & 0xffff) << 16)
        | (iop(system, function + 4).unwrap_or(0) & 0xffff);
    let list = manager + if version > 0x101 { 0x430 } else { 0x42c };
    let mut threads = Vec::new();
    let mut at = iop(system, list).unwrap_or(0);
    while at != 0 && threads.len() < LIST_LIMIT {
        let field = |system: &mut System, offset: u32| iop(system, at + offset).unwrap_or(0);
        if field(system, 8) & 0xffff != 0x7f01 {
            return Vec::new(); // not a thread: the list is not where expected
        }
        let context = field(system, 0x10);
        // thbase numbers states as the EE kernel does.
        let status = ThreadStatus::from_ee(field(system, 0xc) & 0xff);
        // The running thread's saved context is stale: it is on the CPU.
        let (pc, sp, ra) = if status == ThreadStatus::Running {
            (system.iop.pc(), system.iop.gpr(29), system.iop.gpr(31))
        } else {
            (
                iop(system, context + 0x8c).unwrap_or(0),
                iop(system, context + 0x74).unwrap_or(0),
                iop(system, context + 0x7c).unwrap_or(0),
            )
        };
        threads.push(Thread {
            id: field(system, 8) >> 16,
            status,
            pc,
            sp,
            ra,
            entry: field(system, 0x38),
            priority: field(system, 0xc) >> 16,
            wait_kind: field(system, 0x1c) & 0xffff,
            wait_id: field(system, 0x20),
            stack: field(system, 0x3c),
            stack_size: field(system, 0x40),
        });
        at = field(system, 0x24);
    }
    threads
}
