//! Executable memory: the workspace's only `unsafe` code.
//!
//! [`Code`] maps pages, copies machine code into them while they are
//! writable and then makes them read-and-execute only (never writable and
//! executable at once). The pages are private to the `Code` and unmapped
//! when it is dropped.
#![allow(unsafe_code)]

use std::{io, ptr::NonNull};

/// Mapping granularity: lengths are rounded up to whole pages.
const PAGE: usize = 4096;

/// Machine code in executable memory.
#[derive(Debug)]
pub(crate) struct Code {
    start: NonNull<u8>,
    /// Mapped length in bytes (a multiple of [`PAGE`]).
    mapped: usize,
}

// SAFETY: the mapping is owned by this value alone, is never written after
// `new` returns and is freed only in `drop`, so moving it to another thread
// or running it from several at once is fine.
unsafe impl Send for Code {}
// SAFETY: see `Send`; the code is immutable once created.
unsafe impl Sync for Code {}

impl Code {
    /// Copies `bytes` into fresh executable memory.
    ///
    /// Creating a `Code` is harmless; what makes running it sound is the
    /// contract of [`Code::run_verified`], so only `block.rs` calls this,
    /// with code it has generated and checked.
    pub(crate) fn new(bytes: &[u8]) -> io::Result<Self> {
        let mapped = bytes.len().max(1).div_ceil(PAGE) * PAGE;
        let start = NonNull::new(os::map_writable(mapped)?)
            .ok_or_else(|| io::Error::other("the system mapped code at address zero"))?;
        let code = Self { start, mapped };
        // SAFETY: `start` points to `mapped >= bytes.len()` writable bytes
        // that nothing else refers to, and `bytes` cannot overlap a mapping
        // created just now.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), start.as_ptr(), bytes.len()) };
        // On failure `code` is dropped here, which unmaps the pages.
        os::make_executable(start.as_ptr(), mapped)?;
        Ok(code)
    }

    /// Runs the code with `state` as its only argument and returns its
    /// result.
    ///
    /// The caller (`Block::run`) guarantees that the code was produced by
    /// the block compiler for at most `state.len()` slots: a System V
    /// `fn(*mut u64) -> u64` that reads and writes only those slots,
    /// keeps to caller-saved registers, uses no stack and returns.
    pub(crate) fn run_verified(&self, state: &mut [u64]) -> u64 {
        // SAFETY: `start` is the entry of code with the signature below
        // (the contract above). A function pointer and a data pointer have
        // the same size and representation on x86-64.
        let entry: extern "sysv64" fn(*mut u64) -> u64 =
            unsafe { std::mem::transmute::<*mut u8, _>(self.start.as_ptr()) };
        // The code only touches `state`'s slots, which are borrowed
        // mutably for the duration of the call.
        entry(state.as_mut_ptr())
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

    /// Makes a mapping from [`map_writable`] read-and-execute only.
    pub(super) fn make_executable(start: *mut u8, length: usize) -> io::Result<()> {
        let mut old = 0;
        // SAFETY: `start`/`length` are a whole mapping from `map_writable`
        // (the callers in `Code` pass nothing else), `old` is a valid
        // out-pointer, and flushing the instruction cache of our own
        // process for that range has no other effect.
        let changed = unsafe {
            VirtualProtect(start.cast(), length, PAGE_EXECUTE_READ, &mut old) != 0
                && FlushInstructionCache(GetCurrentProcess(), start.cast(), length) != 0
        };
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

    /// Makes a mapping from [`map_writable`] read-and-execute only.
    pub(super) fn make_executable(start: *mut u8, length: usize) -> io::Result<()> {
        // SAFETY: `start`/`length` are a whole mapping from `map_writable`
        // (the callers in `Code` pass nothing else). x86-64 needs no
        // instruction cache flush.
        let changed = unsafe { mprotect(start.cast(), length, PROT_READ | PROT_EXEC) == 0 };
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

    pub(super) fn unmap(_start: *mut u8, _length: usize) {}
}
