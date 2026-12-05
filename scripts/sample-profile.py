"""Sampling profiler for Windows (no admin rights, nothing to install).

usage: python scripts/sample-profile.py [--lines N] [--filter TEXT] [--callers TEXT] [--thread NAME] -- <exe> <args...>
       python scripts/sample-profile.py [--lines N] [--filter TEXT] [--thread NAME] --pid PID --seconds S --exe <exe>

Starts the program (or attaches to a running one for S seconds), samples its main thread's instruction pointer about
once a millisecond (SuspendThread/GetThreadContext) and resolves the
addresses through dbghelp (needs the .pdb beside the exe; the release
profile keeps line tables). Prints the top functions and source lines.

`--callers TEXT` also counts, for samples in functions whose name contains
TEXT, the function the return address at the top of the stack lies in:
the caller of a leaf function that keeps no frame (the C runtime's
`memcpy`, which dbghelp may name after a nearby export such as
`_NLG_Return2` when the runtime DLL has no symbols).

`--thread NAME` samples the thread named NAME instead of the main one
(the emulator names its threads: `emulator` with --window, `vu1-gs`, `gs`);
it waits up to 10 s for that thread to appear.

Inlined code is charged to the line of the outermost call that was not
inlined, so to split a hot function mark its callees `#[inline(never)]`
for the measurement (and expect that to cost a little itself).
"""
import collections
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time

k32 = ctypes.WinDLL("kernel32", use_last_error=True)
# The debugger kit's dbghelp reads current PDBs; the system one is the fallback.
KIT_DBGHELP = "C:/Program Files (x86)/Windows Kits/10/Debuggers/x64/dbghelp.dll"
dbghelp = ctypes.WinDLL(KIT_DBGHELP if os.path.exists(KIT_DBGHELP) else "dbghelp", use_last_error=True)

k32.OpenProcess.restype = wt.HANDLE
k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
k32.OpenThread.restype = wt.HANDLE
k32.OpenThread.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
k32.SuspendThread.argtypes = [wt.HANDLE]
k32.ResumeThread.argtypes = [wt.HANDLE]
k32.GetThreadContext.argtypes = [wt.HANDLE, ctypes.c_void_p]
k32.ReadProcessMemory.argtypes = [wt.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
k32.CloseHandle.argtypes = [wt.HANDLE]


class THREADENTRY32(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ThreadID", wt.DWORD),
        ("th32OwnerProcessID", wt.DWORD),
        ("tpBasePri", wt.LONG),
        ("tpDeltaPri", wt.LONG),
        ("dwFlags", wt.DWORD),
    ]


k32.Thread32First.argtypes = [wt.HANDLE, ctypes.POINTER(THREADENTRY32)]
k32.Thread32Next.argtypes = [wt.HANDLE, ctypes.POINTER(THREADENTRY32)]
k32.GetThreadDescription.argtypes = [wt.HANDLE, ctypes.POINTER(ctypes.c_wchar_p)]
k32.LocalFree.argtypes = [ctypes.c_void_p]


class SYMBOL_INFO(ctypes.Structure):
    _fields_ = [
        ("SizeOfStruct", wt.ULONG),
        ("TypeIndex", wt.ULONG),
        ("Reserved", ctypes.c_ulonglong * 2),
        ("Index", wt.ULONG),
        ("Size", wt.ULONG),
        ("ModBase", ctypes.c_ulonglong),
        ("Flags", wt.ULONG),
        ("Value", ctypes.c_ulonglong),
        ("Address", ctypes.c_ulonglong),
        ("Register", wt.ULONG),
        ("Scope", wt.ULONG),
        ("Tag", wt.ULONG),
        ("NameLen", wt.ULONG),
        ("MaxNameLen", wt.ULONG),
        ("Name", ctypes.c_char * 1024),
    ]


class IMAGEHLP_LINE64(ctypes.Structure):
    _fields_ = [
        ("SizeOfStruct", wt.DWORD),
        ("Key", ctypes.c_void_p),
        ("LineNumber", wt.DWORD),
        ("FileName", ctypes.c_char_p),
        ("Address", ctypes.c_ulonglong),
    ]


dbghelp.SymInitialize.argtypes = [wt.HANDLE, ctypes.c_char_p, wt.BOOL]
dbghelp.SymSetOptions.argtypes = [wt.DWORD]
dbghelp.SymFromAddr.argtypes = [
    wt.HANDLE,
    ctypes.c_ulonglong,
    ctypes.POINTER(ctypes.c_ulonglong),
    ctypes.POINTER(SYMBOL_INFO),
]
dbghelp.SymGetLineFromAddr64.argtypes = [
    wt.HANDLE,
    ctypes.c_ulonglong,
    ctypes.POINTER(wt.DWORD),
    ctypes.POINTER(IMAGEHLP_LINE64),
]
dbghelp.SymRefreshModuleList.argtypes = [wt.HANDLE]

CONTEXT_SIZE, CONTEXT_FLAGS_AT, RIP_AT, RSP_AT = 1232, 0x30, 0xF8, 0x98
CONTEXT_CONTROL = 0x00100001


def thread_name(tid):
    handle = k32.OpenThread(0x0800, False, tid)  # THREAD_QUERY_LIMITED_INFORMATION
    if not handle:
        return None
    text = ctypes.c_wchar_p()
    name = None
    if k32.GetThreadDescription(handle, ctypes.byref(text)) >= 0 and text.value is not None:
        name = text.value
        k32.LocalFree(ctypes.cast(text, ctypes.c_void_p))
    k32.CloseHandle(handle)
    return name


def main_thread(pid, name=None):
    """The process's first thread, or the one called `name`."""
    snapshot = k32.CreateToolhelp32Snapshot(0x4, 0)
    entry = THREADENTRY32()
    entry.dwSize = ctypes.sizeof(entry)
    found = None
    ok = k32.Thread32First(snapshot, ctypes.byref(entry))
    while ok:
        if entry.th32OwnerProcessID == pid:
            if name is None or thread_name(entry.th32ThreadID) == name:
                found = entry.th32ThreadID
                break
        ok = k32.Thread32Next(snapshot, ctypes.byref(entry))
    k32.CloseHandle(snapshot)
    return found


def main():
    args = sys.argv[1:]
    lines, needle, pid, seconds, exe, callers_of, wanted = 45, None, None, 10.0, None, None, None
    while args and args[0] != "--":
        if args[0] == "--lines":
            lines = int(args[1])
        elif args[0] == "--filter":
            needle = args[1]
        elif args[0] == "--pid":
            pid = int(args[1])
        elif args[0] == "--seconds":
            seconds = float(args[1])
        elif args[0] == "--exe":
            exe = args[1]
        elif args[0] == "--callers":
            callers_of = args[1]
        elif args[0] == "--thread":
            wanted = args[1]
        else:
            raise SystemExit(__doc__)
        args = args[2:]
    if pid is None:
        command = args[1:]
        process = subprocess.Popen(command, stdout=subprocess.DEVNULL)
        time.sleep(0.15)
        pid = process.pid
        running = lambda: process.poll() is None
    else:
        command = [exe]
        deadline = time.monotonic() + seconds
        running = lambda: time.monotonic() < deadline
    handle = k32.OpenProcess(0x1F0FFF, False, pid)
    tid = main_thread(pid, wanted)
    waited = time.monotonic()
    while tid is None and time.monotonic() - waited < 10:
        time.sleep(0.1)
        tid = main_thread(pid, wanted)
    if tid is None:
        raise SystemExit(f"no thread named {wanted!r}")
    thread = k32.OpenThread(0x1F03FF, False, tid)
    dbghelp.SymSetOptions(0x10 | 0x2)  # LOAD_LINES | UNDNAME
    # The .pdb is looked for beside the executable.
    folder = os.path.dirname(os.path.abspath(command[0]))
    if not dbghelp.SymInitialize(handle, folder.encode(), True):
        raise SystemExit(f"SymInitialize failed: {ctypes.get_last_error()}")

    raw = ctypes.create_string_buffer(CONTEXT_SIZE + 16)
    base = ctypes.addressof(raw)
    context = (base + 15) & ~15
    flags = ctypes.c_uint32.from_address(context + CONTEXT_FLAGS_AT)
    rip = ctypes.c_uint64.from_address(context + RIP_AT)
    rsp = ctypes.c_uint64.from_address(context + RSP_AT)
    callers = collections.Counter()

    samples = collections.Counter()
    names = {}

    def resolve(address):
        symbol = SYMBOL_INFO()
        symbol.SizeOfStruct = 88
        symbol.MaxNameLen = 1000
        displacement = ctypes.c_ulonglong()
        name = "?"
        if dbghelp.SymFromAddr(handle, address, ctypes.byref(displacement), ctypes.byref(symbol)):
            name = symbol.Name.decode(errors="replace")
        line = IMAGEHLP_LINE64()
        line.SizeOfStruct = ctypes.sizeof(line)
        offset = wt.DWORD()
        where = "?"
        if dbghelp.SymGetLineFromAddr64(handle, address, ctypes.byref(offset), ctypes.byref(line)):
            path = line.FileName.decode(errors="replace").replace("\\", "/")
            where = "/".join(path.split("/")[-3:]) + f":{line.LineNumber}"
        return name, where

    while running():
        if k32.SuspendThread(thread) != 0xFFFFFFFF:
            flags.value = CONTEXT_CONTROL
            if k32.GetThreadContext(thread, context):
                address = rip.value
                samples[address] += 1
                if address not in names:
                    names[address] = resolve(address)
                if callers_of is not None and callers_of in names[address][0]:
                    returns = ctypes.c_uint64()
                    if k32.ReadProcessMemory(handle, rsp.value, ctypes.byref(returns), 8, None):
                        caller = returns.value
                        if caller not in names:
                            names[caller] = resolve(caller)
                        callers[names[caller]] += 1
            k32.ResumeThread(thread)
        time.sleep(0.0005)

    total = sum(samples.values())
    by_function, by_line = collections.Counter(), collections.Counter()
    for address, count in samples.items():
        name, where = names[address]
        by_function[name] += count
        if needle is None or needle in name or needle in where:
            by_line[(where, name.split("::")[-1][:28])] += count
    print(f"{total} samples")
    print("--- functions")
    for name, count in by_function.most_common(18):
        print(f"{100 * count / total:6.2f}%  {name[-90:]}")
    print("--- lines")
    for (where, name), count in by_line.most_common(lines):
        print(f"{100 * count / total:6.2f}%  {where:48} {name}")
    # Code without symbols (JIT arenas, other modules), by 16 MiB region:
    # each recompiler's arena is one region of its own.
    regions = collections.Counter()
    for address, count in samples.items():
        if names[address][0] == "?":
            regions[address >> 24] += count
    if regions:
        print("--- samples without symbols, by 16 MiB region")
        for region, count in regions.most_common(8):
            print(f"{100 * count / total:6.2f}%  {region << 24:#014x}")
    if callers_of is not None:
        print(f"--- callers of {callers_of} (return address at the top of the stack)")
        for (name, where), count in callers.most_common(lines):
            print(f"{100 * count / total:6.2f}%  {where:48} {name[-60:]}")


main()
