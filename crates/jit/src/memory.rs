//! Executable memory: the workspace's only `unsafe` code.
//!
//! [`Code`] maps a region of pages that blocks of machine code are
//! appended to. Pages are writable only while code is being copied into
//! them and read-and-execute otherwise (never writable and executable at
//! once). The region is private to the `Code` and unmapped when it is
//! dropped.
#![allow(unsafe_code)]

use std::{io, ptr::NonNull};

/// Mapping granularity: lengths are rounded up to whole pages.
const PAGE: usize = 4096;

/// A region of executable memory.
#[derive(Debug)]
pub(crate) struct Code {
    start: NonNull<u8>,
    /// Mapped length in bytes (a multiple of [`PAGE`]).
    mapped: usize,
}

// SAFETY: the mapping is owned by this value alone and changed only
// through `&mut self` (`write`), so moving it to another thread or running
// it from several at once is fine.
unsafe impl Send for Code {}
// SAFETY: see `Send`; shared references only run the code.
unsafe impl Sync for Code {}

/// The entry trampoline at the start of every region, a System V
/// `fn(state, memory, second, entry) -> u64`: it saves every callee-saved
/// register blocks use (`rbx`, `rbp` and `r12` to `r15`), puts the
/// second memory's pointer there for the block (which only reads it), calls
/// the block at `entry` with the state and memory pointers still in `rdi`
/// and `rsi`, restores those registers and returns the block's result.
const TRAMPOLINE: [u8; 26] = [
    0x53, // push rbx
    0x55, // push rbp
    0x41, 0x54, // push r12
    0x41, 0x55, // push r13
    0x41, 0x56, // push r14
    0x41, 0x57, // push r15
    0x48, 0x89, 0xd3, // mov rbx, rdx
    0xff, 0xd1, // call rcx
    0x41, 0x5f, // pop r15
    0x41, 0x5e, // pop r14
    0x41, 0x5d, // pop r13
    0x41, 0x5c, // pop r12
    0x5d, // pop rbp
    0x5b, // pop rbx
    0xc3, // ret
];

impl Code {
    /// Bytes at the start of the region taken by the trampoline: code is
    /// written after them.
    pub(crate) const RESERVED: usize = TRAMPOLINE.len();

    /// Maps a region of at least `capacity` bytes, with the trampoline.
    pub(crate) fn new(capacity: usize) -> io::Result<Self> {
        let mapped = (capacity + Self::RESERVED).max(1).div_ceil(PAGE) * PAGE;
        let start = NonNull::new(os::map_writable(mapped)?)
            .ok_or_else(|| io::Error::other("the system mapped code at address zero"))?;
        let mut code = Self { start, mapped };
        // On failure `code` is dropped here, which unmaps the pages.
        os::make_executable(start.as_ptr(), mapped)?;
        code.write(0, &TRAMPOLINE)?;
        Ok(code)
    }

    /// The region's length in bytes.
    pub(crate) fn capacity(&self) -> usize {
        self.mapped
    }

    /// The address of the byte at `offset`, for code that jumps there.
    pub(crate) fn address(&self, offset: usize) -> u64 {
        debug_assert!(offset < self.mapped, "inside the region");
        (self.start.as_ptr() as usize + offset) as u64
    }

    /// Copies `bytes` to `offset`.
    ///
    /// Writing code is harmless; what makes running it sound is the
    /// contract of [`Code::run_verified`], so only `block.rs` calls this,
    /// with code it has generated and checked, at offsets from
    /// [`Code::RESERVED`] (and `new`, for the trampoline).
    ///
    /// # Panics
    ///
    /// If the bytes do not fit the region.
    pub(crate) fn write(&mut self, offset: usize, bytes: &[u8]) -> io::Result<()> {
        let end = offset.checked_add(bytes.len()).filter(|&end| end <= self.mapped);
        let end = end.expect("code fits its region");
        // The whole pages the bytes touch.
        let first = offset / PAGE * PAGE;
        let length = end.div_ceil(PAGE) * PAGE - first;
        // SAFETY: `first + length <= mapped`, so the range lies in this
        // mapping, whose pages are always mapped.
        let pages = unsafe { self.start.as_ptr().add(first) };
        os::make_writable(pages, length)?;
        // SAFETY: `offset..end` lies in the mapping, which `&mut self`
        // keeps anything else from running or reading, and `bytes` cannot
        // overlap it (it is never handed out as data).
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.start.as_ptr().add(offset),
                bytes.len(),
            );
        }
        os::make_executable(pages, length)
    }

    /// Runs the code at `offset` on `state`, `memory` and `second` and
    /// returns its result.
    ///
    /// The caller (`Arena::run`) guarantees that `offset` is the entry of
    /// code produced by the block compiler for at most `state.len()` slots,
    /// exactly `memory.len()` bytes of memory and exactly `second.len()`
    /// bytes of second memory: a System V `fn(*mut u64, *mut u8) -> u64`
    /// that also takes the second memory's pointer in `rbx`, reads and
    /// writes only those slots and bytes, writes only caller-saved
    /// registers, `rbp` and `r12` to `r15` (it reads `rbx`, never writes
    /// it; every SSE register is caller-saved in System V, and it leaves
    /// `MXCSR` alone), uses no
    /// stack and returns.
    /// It may continue, through the arena's link table, into other such
    /// code for the same slots and bytes: the table only ever points at the
    /// entries of blocks compiled for the same layout or at return stubs
    /// of the block owning the slot.
    ///
    /// It is called through [`TRAMPOLINE`], written at offset 0 by
    /// [`Code::new`] and never overwritten (code is written after
    /// [`Code::RESERVED`]), which saves `rbx`, `rbp` and `r12` to `r15`,
    /// sets `rbx` and restores them all, so
    /// the call keeps every register the System V convention says it must.
    pub(crate) fn run_verified(
        &self,
        offset: usize,
        state: &mut [u64],
        memory: &mut [u8],
        second: &mut [u8],
    ) -> u64 {
        assert!(
            (Self::RESERVED..self.mapped).contains(&offset),
            "entry inside the region, after the trampoline"
        );
        // SAFETY: `offset` lies in the mapping (checked above).
        let entry = unsafe { self.start.as_ptr().add(offset) };
        // SAFETY: offset 0 holds `TRAMPOLINE` (written by `new`; `write`
        // is only given offsets from `RESERVED` by `block.rs`), a function
        // with the signature below. A function pointer and a data pointer
        // have the same size and representation on x86-64.
        let trampoline: extern "sysv64" fn(*mut u64, *mut u8, *mut u8, *const u8) -> u64 =
            unsafe { std::mem::transmute::<*mut u8, _>(self.start.as_ptr()) };
        // The code only touches `state`'s slots, `memory`'s bytes and
        // `second`'s bytes, which are borrowed mutably for the duration of
        // the call, and `entry` is code with the contract above.
        trampoline(state.as_mut_ptr(), memory.as_mut_ptr(), second.as_mut_ptr(), entry)
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        os::unmap(self.start.as_ptr(), self.mapped);
    }
}

#[cfg(windows)]
mod os {
    use std::{ffi::c_void, io};

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
        fn VirtualProtect(address: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
        fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
        fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
    }

    /// Maps `length` bytes of private, zeroed, read-write memory.
    pub(super) fn map_writable(length: usize) -> io::Result<*mut u8> {
        // SAFETY: a fresh reservation at an address the system chooses
        // affects no existing memory.
        let start = unsafe {
            VirtualAlloc(std::ptr::null_mut(), length, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        };
        if start.is_null() { Err(io::Error::last_os_error()) } else { Ok(start.cast()) }
    }

    /// Makes whole pages of a mapping from [`map_writable`]
    /// read-and-execute only.
    pub(super) fn make_executable(start: *mut u8, length: usize) -> io::Result<()> {
        let mut old = 0;
        // SAFETY: `start`/`length` are whole pages of a mapping from
        // `map_writable` (the callers in `Code` pass nothing else), `old`
        // is a valid out-pointer, and flushing the instruction cache of our
        // own process for that range has no other effect.
        let changed = unsafe {
            VirtualProtect(start.cast(), length, PAGE_EXECUTE_READ, &mut old) != 0
                && FlushInstructionCache(GetCurrentProcess(), start.cast(), length) != 0
        };
        if changed { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Makes whole pages of a mapping from [`map_writable`] read-write.
    pub(super) fn make_writable(start: *mut u8, length: usize) -> io::Result<()> {
        let mut old = 0;
        // SAFETY: as for `make_executable`; nothing runs the pages while
        // they are writable (`Code::write` holds `&mut`).
        let changed =
            unsafe { VirtualProtect(start.cast(), length, PAGE_READWRITE, &mut old) != 0 };
        if changed { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Unmaps a mapping from [`map_writable`].
    pub(super) fn unmap(start: *mut u8, _length: usize) {
        // SAFETY: `start` is the base of a mapping from `map_writable`
        // that its owner is giving up; nothing refers to it any more.
        unsafe { VirtualFree(start.cast(), 0, MEM_RELEASE) };
    }
}

#[cfg(unix)]
mod os {
    use std::{ffi::c_void, io};

    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const PROT_EXEC: i32 = 4;
    const MAP_PRIVATE: i32 = 2;
    #[cfg(target_os = "linux")]
    const MAP_ANONYMOUS: i32 = 0x20;
    #[cfg(not(target_os = "linux"))]
    const MAP_ANONYMOUS: i32 = 0x1000;

    unsafe extern "C" {
        fn mmap(
            address: *mut c_void,
            length: usize,
            protection: i32,
            flags: i32,
            file: i32,
            offset: i64,
        ) -> *mut c_void;
        fn mprotect(address: *mut c_void, length: usize, protection: i32) -> i32;
        fn munmap(address: *mut c_void, length: usize) -> i32;
    }

    /// Maps `length` bytes of private, zeroed, read-write memory.
    pub(super) fn map_writable(length: usize) -> io::Result<*mut u8> {
        // SAFETY: a fresh anonymous mapping at an address the system
        // chooses affects no existing memory.
        let start = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        // MAP_FAILED is all ones.
        if start as usize == usize::MAX {
            Err(io::Error::last_os_error())
        } else {
            Ok(start.cast())
        }
    }

    /// Makes whole pages of a mapping from [`map_writable`]
    /// read-and-execute only.
    pub(super) fn make_executable(start: *mut u8, length: usize) -> io::Result<()> {
        // SAFETY: `start`/`length` are whole pages of a mapping from
        // `map_writable` (the callers in `Code` pass nothing else). x86-64
        // needs no instruction cache flush.
        let changed = unsafe { mprotect(start.cast(), length, PROT_READ | PROT_EXEC) == 0 };
        if changed { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Makes whole pages of a mapping from [`map_writable`] read-write.
    pub(super) fn make_writable(start: *mut u8, length: usize) -> io::Result<()> {
        // SAFETY: as for `make_executable`; nothing runs the pages while
        // they are writable (`Code::write` holds `&mut`).
        let changed = unsafe { mprotect(start.cast(), length, PROT_READ | PROT_WRITE) == 0 };
        if changed { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Unmaps a mapping from [`map_writable`].
    pub(super) fn unmap(start: *mut u8, length: usize) {
        // SAFETY: `start`/`length` are a whole mapping from `map_writable`
        // that its owner is giving up; nothing refers to it any more.
        unsafe { munmap(start.cast(), length) };
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    use std::io;

    pub(super) fn map_writable(_length: usize) -> io::Result<*mut u8> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no executable memory on this system"))
    }

    pub(super) fn make_executable(_start: *mut u8, _length: usize) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no executable memory on this system"))
    }

    pub(super) fn make_writable(_start: *mut u8, _length: usize) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no executable memory on this system"))
    }

    pub(super) fn unmap(_start: *mut u8, _length: usize) {}
}
