# Remote debugging and analysis for Code Designer — plan

Status: **plan agreed in outline** (decisions in §7). Stage 1 (the
engine, `crates/debug`) and stage 2 are implemented: the protocol core
(`crates/debug-server`, `--debug-server`), the emulator MCP server on
stdio (`crates/mcp`, `ps2 mcp`) and over HTTP (`--mcp`), and Code
Designer's direct client (branch `ps2debug-direct` there). Stage 3's
emulator side (symbols and the code index), stage 4 (state hints),
stage 5 (search and memory tools), stage 6 (dynamic analysis and OS
views), stage 7's patches, pads and network, and stage 8 (the old
stack retired) are implemented. PINE (PR #61)
is paused: Code Designer's UI and Bridge are being rebuilt against this
plan instead.

Stage 1 as built:
- **EE only.** IOP breakpoints need a hook inside the IOP's catch-up
  loop (`System::run_iop`), so they get their own benchmarked change.
- **Watchpoints see EE loads and stores** on the bus. They do not see
  the scratchpad (inside the core) or DMA.
- **GS local memory and the boot ROM are read-only** in `space`.

Stage 2 as built (protocol core):
- **Schema:** `proto/ps2debug.proto` v1 defines the `Session`,
  `Execution`, `Breakpoints`, `Memory`, `Registers`, `Code` and `Media`
  services.
- **Server:** `crates/debug-server`, tonic on a single-threaded Tokio
  runtime.
- **Frontend:** `ps2 bios|elf … --debug-server <port | addr:port>`,
  headless or with `--window`.
- **Emulator MCP server:** `crates/mcp`, a client of the debug server
  with 16 tools:
  - status;
  - pause, resume, step, run to, and waiting for a pause;
  - memory: hex dumps, batched value reads, writes;
  - registers, read and written;
  - disassembly;
  - breakpoints and watchpoints, listed and removed.

  Two transports share the tool table:
  - **stdio:** `ps2 mcp [--attach addr] [--readonly]`, a gRPC client of
    a running emulator;
  - **streamable HTTP:** `ps2 bios|elf … --debug-server <addr> --mcp
    [--readonly]` serves `http://<addr>/mcp` on the gRPC port. Its tools
    call the gRPC services in-process (a `Transport` over the server's
    own routes), so there is no second network hop. It accepts loopback
    `Host` names (and the bound address when it is a specific one) and
    no browser `Origin`, against DNS rebinding.

  `--readonly` leaves out the tools that write memory or registers.
  Tools are written by hand for now; generating them from schema
  annotations, as planned, can come once the schema settles.
- **Cargo feature:** `debug-server` (on by default) in `crates/frontend`.
  Built with `--no-default-features`, `ps2` has no networking code, and
  `--debug-server` and `ps2 mcp` say so at run time.
- **`Code.Disassemble` with `words`:** disassembles instruction words
  the client already holds (a file, a buffer) as if at an address,
  without a job on the emulation thread.
- **Code Designer** (branch `ps2debug-direct`, `client/vscode`):
  - `src/ps2debug/ps2DebugClient.ts`: a TypeScript client
    (`@grpc/grpc-js`, schema parsed at run time from a vendored copy of
    the `.proto`), following `Events` instead of polling;
  - `BridgeClient` hands its live calls (memory, batched reads, writes,
    registers, pause/resume/step, run-to, breakpoints, disassembly) to it
    while it is attached. The views are unchanged;
  - **CodeDesigner: Connect to Ps2Emulator** (setting
    `codedesigner.ps2Emulator.debugServer`, default `127.0.0.1:28100`)
    attaches it; no Bridge is needed to browse, step and break.
  - Without the Bridge: no labels, data-format overrides or analyzer
    comments in disassembly (stage 3, workspace service), and no VU0
    Q/P/I/flags or GS privileged registers (not in schema v1).
- **Not yet:**
  - the C# client, for the workspace service that pushes labels
    (stage 3);
  - the extension's console and game view on `Media` (the views read
    console text and frames through the Bridge today).
- **Adaptive slicing:** while a client is active (a request in the last
  250 ms), fields run in 1024 slices so requests are served promptly.
  Otherwise a field runs in one slice, as without a server. Slicing
  continuously cost about 34% of gameplay speed, which is why it is
  adaptive.

Stage 2 gates, measured on the development machine (Windows, i7 with
Intel UHD 630), SOCOM II booting under `ps2 bios … --debug-server`:

| Gate | Target | Measured | |
|---|---|---|---|
| Small read round trip, game running | < 200 µs | median 238–330 µs across runs | missed |
| 256 small reads in one `ReadMany`, game running | — | median 549 µs per call, 2.1 µs per read | |
| Small read round trip, paused | — | median 174 µs | |
| 32 MiB main RAM read | < 100 ms | 114 ms (89 ms against a spin loop) | just over |
| Listening, no client | within noise | 30 G cycles: 55.9 s vs 58.4 s without the server | passes |
| Server off | identical | the run path is unchanged (`--icount` needs valgrind, not on this machine) | |

For comparison, a raw TCP echo round trip on the same machine is 74 µs.
About 100 µs goes to gRPC (HTTP/2, Tokio) and the hand-off to the
emulation thread.

Decision: batch instead of shaving the single round trip.
- `Memory.ReadMany` serves many reads in one round trip, all from the
  same moment of emulation.
- Memory views, watch lists and structure dumps use it, so their cost is
  one round trip per refresh, not one per value.
- A raw TCP front end stays possible: the schema and engine do not depend
  on gRPC.

Stage 3 as built (symbols and code index):
- **`crates/analysis`:** the code index, a port of the Bridge's
  `XrefIndexService` (calls, jumps, branches, `lui`+`addiu`/`ori`
  addresses and the loads and stores through them, pointers, switch
  cases; functions; jump, pointer and float tables), with its own
  instruction classifier (`usage`, after `GprUsage`). Its tests are the
  Bridge's `TestXrefIndex` cases.
- **Matches the Bridge exactly** on SOCOM II's main RAM (field 2636, in
  game code): 909,153 references, 15,312 functions and 201 tables, none
  different. Built in 434 ms, against 1,637 ms for the C# reference scan
  alone.
- **Symbols:** `crates/debug` `SymbolMap` (one name per address and
  source; a client's wins over the ELF's) and an ELF `.symtab` reader.
- **Schema additions** (fields only added): `Symbols` (`Set`, `Remove`,
  `LoadElf`, `Lookup`, `List`), `Index` (`Build`, `Status`, `RefsTo`,
  `Functions`, `Tables`), and `Line` gains `label`, `code_refs`,
  `data_refs`, `function_start`, `target_label` and `table`.
- **Off the emulation thread:** symbols and built indexes live with the
  server; only the snapshot copy (32 MiB) is a job, and the index builds
  on a thread of its own while the game runs.
- **MCP tools:** `ps2_build_index`, `ps2_xrefs`, `ps2_functions`,
  `ps2_symbols`, `ps2_set_labels`, `ps2_load_elf`; addresses can be
  symbol names, and disassembly shows labels, reference counts and branch
  targets' names.
- **Not yet:**
  - refreshing the index when the JIT invalidates code pages (its own
    benchmarked hook in `crates/jit`); rebuild by hand for now;
  - data-format overrides pushed from Code Designer influencing the
    index;
  - the workspace service (C#) pushing label sets on save.

Stage 4 as built (state hints):
- **`crates/analysis` `hints`:** what each instruction of a stretch of EE
  code does with the values it sees, for the disassembler's comment
  column. The rows run one at a time on the **EE interpreter itself**, on
  a private copy of the CPU, over an overlay bus: loads read real memory
  and see the copy's own stores, which never leave it. A value is shown
  only when the simulation knows it (set by an instruction it ran from
  known inputs, or taken from the paused CPU); stores of unknown values
  make that memory unknown, device registers keep nothing that is stored
  to them, and code reached by a jump or at a function's entry starts
  over (`gp` aside). The wording is Code Designer's (`MipsAnalyzer`,
  `CpuHelpers`), so its comment column reads the same either way: values,
  built addresses, loads with their value and the string or pointer
  chain there, calls with their arguments (the delay slot run first),
  stack frames, syscalls by name, device registers by name, labels in
  place of the addresses they name, and `[TAKEN]`/`[NOT TAKEN]` from the
  paused PC to the next branch. Levels `full`, `addresses`, `off`, as in
  Code Designer.
- **Seeding, as the Bridge does:** while paused, the CPU's registers
  apply fully from the PC on; before it, `gp` everywhere and `sp`, `fp`,
  `s0`–`s7` in the PC's function. The simulation starts at the entry of
  the function the lines are in (index permitting, at most 16 KiB back;
  else 128 bytes), and resets at every function entry it meets.
- **Protocol** (fields only added): `DisassembleRequest.hints`
  (`HintLevel`, none by default) and `Line.hint`. Hints are computed in
  the same job that reads the lines, on the emulation thread: 256 lines
  take 9.9 ms with hints against 4.3 ms without, 24 lines when paused
  2.2 ms (SOCOM II in game).
- **MCP:** `ps2_disassemble` shows hints (`hints`: `full` by default,
  `addresses`, `none`).
- **Code Designer:** the direct client asks for hints at the
  disassembler's level (`disasm.hintLevel`, kept locally without the
  Bridge) and shows them in the comment column.
- **Compared with `MipsAnalyzer`** on SOCOM II's main RAM (the stage 3
  dump), every function the index finds hinted from a blank state, the
  Bridge's way (7.4 million rows: 2.8 s here, 11.6 s in C#). Of the 2.11
  million rows where both say something, after the differences below,
  **98.7 % read identically**. Every sampled remaining row is one of
  those cases (mostly values the C# analyzer took from loads it could
  not do). The differences, and why:
  - *C# shows values it never had.* Its analysis state is zeros where
    it knows nothing, and several hints read that state without asking
    whether it is known: `HI`/`LO` (`mfhi`, `mflo`, `mthi`, `div`), `SA`,
    the FPU condition (`bc1f`/`bc1t` print `CC=False`), FPU registers
    (`swc1` prints `$f0 = 0x00000000 (0)`), COP0 (`eret` returns to `PC =
    0`), traps, `cache`, VU0 and most MMI operations (283,606 rows, plus
    28,517 for FPU registers). Ps2Emulator tracks `HI`/`LO`, `SA`, the
    condition, the accumulator and every FPR, so `mult` then `mfhi` shows
    the real high word, and says nothing it does not know.
  - *C# repeats a value.* After a load's value or a store it appends the
    word memory holds there (`v1 ← [0x80018E80] = 0x00000003 =
    0x00000003`, or after a store the destination's old contents, which
    read like the stored value). Left out (28,692 rows).
  - *Data words.* Function ranges include data, which decodes to
    instructions writing `zero`; C# describes them, Ps2Emulator does not
    (376,215 rows).
  - *Loads C# cannot do.* Its bus reads unaligned, unmapped and
    unbacked addresses (IOP RAM, `0x4000_0000` and up) as 0 and then
    treats the result as known. Ps2Emulator follows its own address
    translation and leaves a failed load unknown.
  - *Device registers through KSEG1.* C# names only physical addresses
    (`0x1000F000`); Ps2Emulator names `0xB000F000` too, and a load from
    one has no value (memory has none) (650 rows).
  - *Its decoder is stricter.* `mfc1`/`cfc1`/`mtc1`/`ctc1` with low bits
    set, and branches with reserved `rt`, are data to both and get no
    hint.
- **Not yet:** IOP code (the hints are the EE's); hints for client-held
  words use memory for loads and the lead-in, as if the words were
  there.

Stage 5 as built (search and memory tools):
- **`crates/analysis` `scan`:** value scans as Code Designer's scanner
  (`ValueScanEngine`, after Cheat Engine) does them: exact, not, greater,
  less, between and unknown first scans; changed, unchanged, increased,
  decreased, increased/decreased by next scans; integers of 1–8 bytes,
  signed or not, floats and doubles (equal when they round to the value
  as typed), Latin-1 strings and byte patterns with `??`. A set keeps a
  copy of the region and a bit per slot while it is large, offsets and
  values once at most a million candidates are left. `scan::diff`
  compares two copies in words.
- **`crates/analysis` `pointers`:** pointer chains from base addresses
  to a target, searched backwards level by level from a snapshot (each
  location once, at its shortest depth), and `resolve` to follow a chain
  in memory now. Pointer values fold their aliases and must be
  word-aligned (objects are; the offset after one need not be).
- **Protocol** (only additions): `Search` (`NewScan`, `NextScan`,
  `UndoScan`, `ScanResults`, `EndScan`, `ListScans`, `FindPointers`,
  `CheckPointers`), `Snapshots` (`Take`, `List`, `Drop`, `Diff`,
  `History`) and `Memory.Watch` (items' bytes as they change, sampled
  every 16 ms or more). Sessions (at most 8), snapshots (at most 8) and
  the copies they compare with stay in the emulator: a job copies memory,
  the comparing runs on the blocking pool, and clients page through
  results.
- **MCP:** `ps2_scan` (first and next scans), `ps2_scan_results`,
  `ps2_undo_scan`, `ps2_end_scan`, `ps2_find_pointers`,
  `ps2_check_pointers`, `ps2_snapshot`, `ps2_diff`.
- **Code Designer:** with Ps2Emulator connected directly, the Cheat
  Scanner's sessions run in the emulator (first and next scans, undo,
  paging); two commands find pointer chains to an address and check them
  again later.
- **On SOCOM II** (intro running, through Code Designer's client): an
  unknown scan of main RAM from 0x100000 (8.1 million candidates, 10 ms),
  then five rounds of frame-advancing and scanning *increased*, then
  *unchanged* while paused, left the game's two frame counters
  (`0x0044f1bc`, `0x0044f23c`); the first narrowing took 200 ms, the
  rest 1–2 ms. A pointer scan to one found 1000+ chains in 51 ms (into
  the static block that holds it), and after three more seconds of play
  999 of them still led to it. Nothing but results crossed to the client.
- **Not yet:**
  - the plan's health value: taking damage needs pad input (stage 7);
  - Code Designer's memory diff and watch list views on `Snapshots` and
    `Watch` (its snapshot manager still writes files);
  - a smarter default for pointer bases (the main ELF's data), which
    needs the ELF's segments.

Stage 6 as built (dynamic analysis and OS views):
- **`crates/debug` `trace`:** traces recorded inside the run loop:
  coverage (a bit per RAM word), calls with the arguments the callee got
  (after the delay slot) and returns, taken branches and jumps, every
  instruction, and loads and stores to chosen ranges ("who writes this",
  without the instruction's own fetch). Records are bounded (65536 by
  default, 4 million at most), later ones counted. A trace arms the
  debugger like a breakpoint does: interpreted while it runs (about 5.7
  million instructions a second on SOCOM II in a release build), full
  speed again when the last one stops. Nothing in `ee`, `system` or
  `jit` changed.
- **`crates/debug` `os`:** EE threads (the kernel's table, found from the
  code that addresses it), IOP threads (`thbase`'s list, from its export
  table) and IOP modules (`loadcore`'s list), read in place with
  PCSX2's layouts. **`crates/analysis` `stack`:** stack walks from a PC,
  `ra` and `sp` (PCSX2's `MipsStackWalk`), with function starts from the
  EE index.
- **Protocol** (only additions): `Trace` (`Start` with a field count to
  stop by itself, `Stop`, `Status`, `List`, `Records`, `Coverage` with
  an optional trace to leave out, `CallGraph`, `Drop`), `Os`
  (`EeThreads`, `IopThreads`, `IopModules`, `StackWalk`), and the
  `REF_OBSERVED` reference kind: when a trace stops, the calls and jumps
  through registers it saw join `Index.RefsTo`.
- **MCP:** `ps2_trace_start`, `ps2_trace_stop`, `ps2_trace_records`,
  `ps2_coverage`, `ps2_call_graph`, `ps2_threads`, `ps2_modules`,
  `ps2_stack`; `ps2_xrefs` knows kind `observed`.
- **Code Designer:** with Ps2Emulator connected directly, the
  disassembler's Threads and Modules tabs read the emulator's OS views
  and its Call Stack tab shows the emulator's walk (its guess from the
  stack bytes stays without one); commands trace who writes an address
  and record coverage to show what ran only the second time.
- **On SOCOM II** (intro running, through Code Designer's client):
  - writes to a 4 KiB block of game data over 10 fields found
    `0x0044f240` written by `swc1 $f12` at `0x002da974`; the frame counter
    stage 5 found (`0x0044f1bc`) is not written by EE code (DMA);
  - two 30-field coverage traces, 3 s apart: 12,171 and 12,183 distinct
    instructions, 12 only in the second;
  - 5 EE threads, 29 IOP threads, 38 IOP modules; a stack walk from the
    PC eight frames deep, through the index's functions;
  - a 10-field calls trace: 39,858 records, 465 calls through registers
    (now observed references) and a 347-edge call graph.
- **Not yet:**
  - the plan's "what code runs when I fire": firing needs pad input
    (stage 7); the coverage diff it needs works;
  - DMA writes in access logs (DMA moves data without the EE);
  - IOP traces and IOP stack walks;
  - Code Designer views for trace records and the call graph (commands
    and MCP for now).

Stage 7 as built so far (patches and pads):
- **`crates/debug` `patch`:** raw (decrypted) PS2 cheat codes, translated
  and run as Code Designer's cheat engine does (its `RawCodeTranslator`
  and the MIPS engine it injects): constant writes (0, 1, 2), increments
  and decrements (3), serial writes (4), copies (5), pointer writes (6),
  bitwise operations (7), the timer (B), compares that guard the rest of
  their cheat (C, D) or the lines after them (E), all unsigned, and writes
  to IOP RAM (F0, F1, F2); hook codes (9, other F codes) are not needed
  and ignored. The emulator applies enabled patches
  at the start of every field through the bus (so patched code is
  recompiled), with nothing injected into or hooked in the game.
- **Pads:** clients hold buttons and sticks on a port, or press them for
  some fields, on top of the frontend's own controller (a button held by
  either is held). Applied at the start of each field; the override comes
  off by itself when released, whether or not the frontend sets the
  input every field.
- **Protocol** (only additions): `Patches` (`Set`, `List`, `Enable`,
  `Remove`) and `Pads` (`Hold`, `Press`, `Release`, `Get`).
- **MCP:** `ps2_set_patch`, `ps2_patches`, `ps2_enable_patch`,
  `ps2_remove_patch`, `ps2_press`, `ps2_hold`, `ps2_release` (setting
  patches and holding buttons are left out read-only).
- **Code Designer:** with Ps2Emulator connected directly, its cheat
  engine (inject, update, remove, status) is a patch the emulator applies
  itself, so no hook address is needed; one-shot "apply cheats" is a
  patch removed after its first field; its virtual controller (PINE pad
  calls) holds buttons and sticks through `Pads`.
- **On SOCOM II, through Code Designer's client and nothing else:** pad
  presses took the game from the memory card prompt through the menus
  (rank, controller configuration, the mission briefing) into the first
  mission. There, a scan for the ammo count (exact 27; fire with R1;
  *decreased*; *unchanged*) went from 569 candidates to one,
  `0x0170dd24`, the HUD's count; a pointer scan to it found 200+ chains in
  170 ms; and the patch `2170dd24 0000001E` held it at 30 while firing,
  the HUD showing 30/30.

Stage 7's network part:
- **`crates/dev9`, `crates/net`** (from PR #61's branch, without PINE):
  the expansion-bay network adapter (SPEED, SMAP, EEPROM, a capture queue
  and a dissector) and a user-mode NAT behind it (ARP, DHCP, DNS, UDP and
  TCP through host sockets), attached with `--network`.
- **Protocol** (only additions): `Network` (`Status`, `SetCapture`,
  `SetFilter`, `TakeCaptured`, `Inject`). Captured frames carry their
  bytes and the dissector's line per layer; injected frames go out of the
  PS2 to the NAT or into the PS2 as if received.
- **MCP:** `ps2_network` (adapter, addresses, counters) and
  `ps2_capture` (capture for some seconds, a line per frame).
- **Code Designer:** with Ps2Emulator connected directly, its network
  panel's status, counters, capture (start, stop, filters, draining into
  the packet table) and plain injection go through `Network`; the table's
  rows are built from the dissector's lines. Payload rewrites and TCP
  continuation before injecting, the SCERT/Medius dissector and the
  message catalog stay with the Bridge.
- **On SOCOM II, with `--network`, through Code Designer's client:** an
  ARP request and a DNS query (`example.com`) sent out of the PS2 were
  answered by the NAT's gateway (`192.0.2.1`), the query resolved by the
  host; all four frames came back as packet table rows (`TX UDP
  192.0.2.100:49152 -> 192.0.2.1:53`, ...), and an ARP-only filter kept
  only the ARP frames.
- **Audio** came later: the SPU2 plays its voices, input buffers and
  reverb, and CDP's `Media.Audio` streams the 48 kHz stereo mix, a chunk
  each field. The SPU2 only keeps it while a client listens.
- **Not yet:** the `State` service (with the save-state project) and
  Code Designer's save-state panel.

Stage 8, the emulator's side (the emulator MCP covers what Code
Designer's emulator tools did, except save states):
- **Protocol** (only additions): `Media.Screenshot`, the frame displayed
  now (also while paused), and a `backlog` flag on `Media.Console` that
  first sends the last 64 KiB of console text, so a client that connects
  late still sees what the BIOS and the game printed.
- **MCP:** `ps2_screenshot` (a PNG, optionally halved), `ps2_console`
  (the backlog, optionally listening longer) and `ps2_frame_advance`.
- **On SOCOM II:** a screenshot while paused showed the memory card
  prompt; the console backlog held the IOP modules' 10 KB of boot output.
- **Code Designer's emulator tools and their replacements:**
  `memory_*`, `scan_*`, `get_xrefs`, `find_code_references` → the memory,
  search, index and xref tools; `debug_*`, `get_registers`, `set_register`
  → execution, breakpoint and register tools; `pcsx2_get_symbol*`,
  `pcsx2_list_functions` → `ps2_symbols`, `ps2_functions`;
  `pcsx2_get_call_stack`, threads and modules → `ps2_stack`,
  `ps2_threads`, `ps2_modules`; `pcsx2_*_watch` → watchpoints and
  `ps2_read_values`; `pcsx2_save_screenshot`, `get_gs_frame` →
  `ps2_screenshot`; `pcsx2_frame_advance`, `pcsx2_step_*` →
  `ps2_frame_advance`, `ps2_step`; `pad_*` → `ps2_press`, `ps2_hold`;
  `net_*` → `ps2_network`, `ps2_capture`; `apply_cheats`,
  `*_cheat_engine` → patches. Left: save states (the save-state project),
  reset, speed and audio controls.

Stage 8, Code Designer's side (branch `ps2debug-direct` there):
- **Retired:** the C# emulator (`CodeDesigner.Ps2.Emulator`,
  `CodeDesigner.Ps2.EmulatorCore`), `PineClient`, `InternalEmulatorClient`,
  the Bridge's emulator services and GS stream forwarder, the PCSX2 build,
  package and installer component. The `pcsx2` submodule stays as source
  for Code Designer's label generators only.
- **The Bridge is the workspace service:** analysis of bytes the client
  sends (strings, functions, references, the call graph), CDS compile,
  cheats and the porter, labels pushed to the emulator, snapshot records,
  the SCERT/Medius dissector, discs, cards, assets, agents.
- **The extension** calls Ps2Emulator for everything live and fails with
  "Ps2Emulator is not connected" without it. Run launches
  `ps2 bios … --debug-server …` (with `--network` when set) and connects.
  Snapshots (memory dumps and a screenshot), watchpoints, CDS asserts, the
  cheat engine image's hooked words and packet capture go through it;
  captured frames are dissected by the Bridge.
- **Code Designer's MCP** keeps 149 workspace tools in 8 domains; its 94
  emulator tools and the `Debug`, `Pcsx2` and `Pad` domains are gone. The
  skills (`cd-reverse-function`, `cd-cds-patch`, `cd-cheat-port`,
  `cd-packet-flow`, `cd-session-bootstrap`) and the agent personas use the
  `ps2_*` tools for live work. `ps2_capture` gained `bytes` for them.
- **Checked on SOCOM II** through Code Designer's real client
  (`SocketClient`) with the Bridge and Ps2Emulator running: disassembly,
  region reads, 1,500 strings and 1,385 functions found by the Bridge
  from Ps2Emulator's bytes, a watchpoint, a screenshot, a snapshot
  written and reloaded, a CDS assert passing and a failing one aborting
  the codes, the cheat engine image embedding the hooked `jr ra`, and an
  ARP request and its reply captured and dissected.
- **Not carried over:** save states and `.p2s` files (the save-state
  project), audio, reset (Restart relaunches), speed limits, IOP module
  export labels and continuing a live TCP flow when injecting.

## Goal

Ps2Emulator becomes the emulator behind Code Designer. It replaces the
PCSX2 fork, PINE and Code Designer's own C# emulator. We are free to
redesign both sides:

- **Code Designer's Bridge** can be rewritten.
- **The MCP server** behind the AI features can be rewritten.
- **Earlier drafts**, including PINE and PR #61, don't constrain the
  design.

The question is what the best design is: which work belongs in the
emulator, which in Code Designer, and what protocol connects them. Two
constraints:

- **Performance comes first.** The debugger is opt-in, and it costs
  nothing when off.
- **Every Code Designer ability keeps working.** Live disassembly,
  breakpoints, watches, scans, labels, cheats, tracing, network,
  game view and AI tools.

## 1. What we learned from today's Code Designer

Code Designer's emulator use goes through its Bridge
(`F:\Projects\CodeDesigner\CodeDesigner.Ps2.Bridge`):
- about 300 JSON commands on port 8765;
- served by `PineClient` (PCSX2 fork) or `InternalEmulatorClient` (its
  C# emulator);
- plus a second bare emulator process that only holds a copy of memory
  for the analyzer.

The analysis itself is C# in the Bridge:
- `MipsAnalyzer` (`CodeDesigner.Ps2.Common/Analyzer`);
- `XrefIndexService`, `CodeAnalysisService`, `ReferenceScanner`;
- `ValueScanService`, `StringScanner`;
- snapshot diffing.

All of it needs emulator data over a socket. Lessons:

| Problem | Where it shows | Lesson for the new design |
|---|---|---|
| Analysis far from the data | 38 MB copied into a second process at every pause (`AnalysisStateService.cs`); every scan and xref build re-reads its range in 16 KiB packets (`PineClient.cs:131`, `MemoryService.cs`) | **Run analysis where the memory is.** Only results cross the wire |
| Execution observed from outside | `TRACECALLS` steps one instruction per round trip (`WatchpointTraceService.cs`) | **Observation runs inside the emulator** and streams results |
| Polling | UI timers at 500 ms and 3 s (`disassembler-logic.ts:21`, `gameContext.ts:15`, `disasmPanelProvider.ts:2177`), `RUNUNTILPC` every 10 ms | **The server pushes events and changes** |
| No discovery, whole-packet failure | PINE's bare `IPC_FAIL`; colliding opcodes between backends (`InternalPineSocket.cs:60-89`) | **Typed schema, method discovery, per-request errors** |
| One address space for everything | `AddressTranslator.cs` folds IOP RAM into `0xBC000000`, rewrites KSEG aliases, misses `0x30000000`; VU, GS and SPU2 memory are unreachable | **Explicit address spaces** |
| Cheats by guest-code injection | `INJECTCHEATENGINE` writes a cheat engine into game RAM | **The emulator applies patches natively** at vblank |
| Two hops for every UI update | Extension → Bridge (JSON) → PINE → emulator | **Live views talk to the emulator directly** |

## 2. Where each ability should live

The rule: **work that needs live machine state, execution observation or
bulk memory goes in the emulator.** Work that needs the project database,
domain knowledge, editing or UI stays in Code Designer. The emulator
knows the machine; Code Designer knows the project.

### In the emulator

| Area | Abilities | Why here |
|---|---|---|
| **Execution control** | Pause, resume, step into/over/out, run to, frame advance, reset, speed limiter, EE and IOP | Only the emulator can |
| **Breakpoints** | PC breakpoints with conditions, hit counts and actions (break / log / run a patch); EE and IOP | Conditions evaluated in-process: no stop and round trip per hit |
| **Watchpoints** | Read/write ranges in any address space; break or log; value filters | Needs every memory access |
| **State access** | All registers of EE, COP0, FPU, VU0/VU1, IOP and GS privileged; memory in every address space | — |
| **Disassembly** | Structured rows: instruction, operands, branch target, symbol, xref count, data/code classification, and **state hints** | Hints need live registers and memory |
| **State hints** (today's `MipsAnalyzer`) | For a paused CPU, run the **reference interpreter** forward from the current state on a scratch overlay bus (reads see guest memory, writes stay private, I/O refused). Report taken/not taken, resolved pointers, strings and call arguments | Uses the real instruction semantics instead of a second implementation in C# that can disagree. Possible because `Ee::step` is generic over `Bus` |
| **Code index** | Functions, basic blocks, xrefs (calls, branches, `lui`+`addiu` pairs, loads, stores, pointers), jump and pointer tables, strings | Needs all of memory. Can merge **dynamic facts** (executed code, observed indirect-call targets), which a remote analyzer never sees |
| **Searches** | Value scans as sessions (first scan, then next scan: changed/unchanged/greater/equal…), pattern, string and float search, **pointer-chain scan** | Candidate lists stay in the emulator; only counts and result pages cross the wire. Pointer scans are heavy compute, so Rust and threads |
| **Memory snapshots** | Named in-memory snapshots, compressed; diff between snapshots or against live memory | Today this is 38 MB dumps to disk |
| **Dynamic analysis** | Traces (calls, returns, branches, PCs, memory accesses), coverage and coverage diff, "who writes/reads X" logs, call graph from observed calls | Observation inside the run loop |
| **OS views** | EE and IOP threads, IOP modules, semaphores and event flags, stack walk with symbols | Kernel structures in guest memory, read in place |
| **Symbols** | A symbol and data-type map: from the ELF symbol table, map files, and **what Code Designer pushes** (its label sets and data formats) | Disassembly, stack walks and the code index need names and code/data boundaries where they are computed |
| **Patches / cheats** | Raw code lists (GameShark/CodeBreaker types, joker button conditions, frame-loop writes) applied natively per vblank; enable and disable per list | Replaces guest-code injection |
| **Save states** | Save and load to file; in-memory slots; later, rewind (periodic slots) | Only the emulator can serialise itself |
| **Devices** | Pads (override and read), DEV9 network (status, capture, inject, filters, counters), audio mute, console output (EE/IOP), video frames, screenshots | Hardware |

### In Code Designer

| Area | Stays because |
|---|---|
| **Project database:** label sets, groups, structs, data formats, comments, notes, address history | Owned by the user, long-lived, shared across games and sessions. Pushed into the emulator's symbol map on attach and on edit |
| **CDS language and assembler** (`CdsLanguage`, `AssemblerService`) | Authoring tools. Their output (code bytes, patch lists) is sent to the emulator |
| **Cheat archive, porter, converter, joker builder** | Domain data and editing. Compiled lists go to the emulator's patch engine |
| **Asset editors** (Zipper models, maps, animations) | Game-specific file formats |
| **Media managers** (memory cards, HDD, ISO, compatibility list) | File tools; no live state needed |
| **SOCOM online servers, Medius/DME dissection** | Game-protocol knowledge. The emulator gives raw frames and injection |
| **Recompiler** (ELF → C++) | Offline tool |
| **AI layer:** profiles, agents, orchestration, chat, memories | Coordination. It calls the emulator API and the workspace API |
| **UI** | VS Code extension and webviews |

Grey areas:

- **Data formats:** the user's code/data overrides influence xref
  analysis, so they are pushed to the emulator. Their rendering stays in
  Code Designer.
- **Medius dissection** could move later if it is wanted in the
  emulator's own window. For now the emulator's dissector stops at
  IP/TCP/UDP.

## 3. Architecture

```
                      ┌──────────────── ps2 (emulator process) ─────────────────┐
                      │                                                          │
VS Code extension ────┼─▶ debug server (gRPC, opt-in) ─▶ debug engine ─▶ System  │
  (TS, live views)    │        │                          │    ▲                 │
                      │        │                          ▼    │ snapshots       │
MCP server ───────────┼────────┤                     analysis workers           │
  (AI tools)          │        │                     (code index, scans,        │
                      │        │                      pointer scan, diff)       │
Workspace service ────┼────────┘                                                │
  (C#, was the Bridge)└──────────────────────────────────────────────────────────┘
        │  project DB, CDS, cheats, assets, online servers
        ▲
VS Code extension and MCP server also call the workspace service for project data
```

- **Clients talk to the emulator directly** for live work: the
  extension for its disassembler, memory views and game view; the MCP
  server for AI debugging tools; scripts. No relay hop.
- **The workspace service** replaces the Bridge's non-emulator half. It
  owns the database and authoring tools, and pushes symbols, data
  formats and patch lists to the emulator through the same API.
- **Several clients at once.** The UI and several AI agents can be
  connected together:
  - events are broadcast to every client;
  - breakpoints, watches, scans and traces belong to the client that
    created them and can be listed by everyone;
  - execution control is shared, and each pause event says which client
    or which breakpoint caused it.

### Emulator crates

| Crate | Contents | Depends on |
|---|---|---|
| `crates/debug` | The engine: run modes, pause and step kinds, breakpoints, watchpoints, conditions, event bus, address spaces, register files, OS views, symbol map, patch engine, traces, coverage, state slots | `ps2-system` |
| `crates/analysis` | Pure analysis over memory images: code index, xrefs, tables, strings, searches, pointer scan, snapshot diff, hint simulation over an overlay bus. No knowledge of sockets; tested on fixed images | `ps2-ee` (decode, interpreter) |
| `crates/debug-server` | The protocol: schema, transport, sessions, subscriptions, mapping to engine calls. The only crate with networking dependencies | `debug`, `analysis` |
| `crates/mcp` | The emulator MCP server (`ps2 mcp`): a gRPC client of `debug-server` whose tools are generated from the schema's annotations | the generated client |
| `crates/frontend` | `--debug-server[=addr]` (and a toggle in the window); without it the debug crates are not even initialised | — |

The window frontend can later build its own debugger panels on
`crates/debug` directly, without a socket.

### Threads

- The **emulation thread** stays the only owner of `System`. The server
  thread queues commands, and the emulation thread runs them at
  run-slice boundaries.
- While a command waits, slices are short (about 0.5 ms of emulated
  time), so replies take about a millisecond, not a field. Without
  waiting commands, slices are as long as today.
- **Analysis runs on worker threads** over a **snapshot**: a copy of the
  memory spaces taken at a slice boundary, about 38 MB of `memcpy`, a
  few milliseconds. The game keeps running while an index builds or a
  pointer scan runs. Results are tagged with the snapshot they came
  from.
- **Live subscriptions** (watch lists, registers on pause) are gathered
  by the emulation thread at vblank or at the pause, and are small.

## 4. Performance: opt-in, no cost when off

| Mode | How | Cost |
|---|---|---|
| **Off** (default) | No flag | **None.** No server, no engine, no threads. The frontend loop calls `System::run` as today. Checked with `scripts/bench-ab.sh --icount` against `main` (identical counts) and wall-clock |
| **Listening** | `--debug-server` | One relaxed atomic load per run slice. The JIT runs at full speed. Snapshot analysis runs on other cores |
| **Observing** | A breakpoint, watchpoint, trace or coverage is armed | The engine runs the **interpreter** with a wrapping bus while anything is armed, and returns to `System::run` when the last is removed. `Ee::step<B: Bus>` is generic, so a watch bus or overlay bus is a separate monomorphised path; the normal path is unchanged |

Rules:
- Nothing in `crates/ee`, `crates/system` or `crates/jit` checks whether
  debugging is on.
- A hook those crates really need gets its own benchmarked change. Two
  candidates:
  - `System::step_with(bus wrapper)`, so devices stay in sync while
    watching;
  - a notification when the JIT invalidates a code page, so the code
    index can be refreshed.
- Debug memory (snapshots, candidate lists, coverage bitmaps, trace
  buffers) is allocated on demand, bounded and freed with its owner.
- A Cargo feature `debug-server` (on by default) can compile the
  networking out entirely.
- Later (optional): breakpoints inside recompiled code (blocks end at
  armed addresses), so PC breakpoints stop forcing interpretation.
  Benchmarked before it lands.

## 5. Protocol

### One API, several ways in

There are several ways to connect, so the API is not tied to one wire
format:
- **One schema** (`proto/ps2debug.proto`) defines every request,
  response and event.
- **One implementation:** `crates/debug` implements it as plain Rust
  calls on the generated types.
- **Front ends only translate.** They map their wire format onto those
  calls and contain no debugger logic.

| Front end | For | Where |
|---|---|---|
| gRPC | Code Designer's new UI and workspace service, scripts, remote debuggers | `crates/debug-server` |
| MCP over streamable HTTP | AI hosts that connect to a URL, remote agents | `crates/debug-server`, path `/mcp` on the same port, calling the engine in-process (no extra hop) |
| MCP over stdio | AI hosts that launch a command (`ps2 mcp --attach addr`) | `crates/mcp`, a gRPC client |
| GDB remote, DAP (later) | Ghidra, IDA, gdb, VS Code's own debugger | Their own small crates |

### Decision: gRPC (Protocol Buffers over HTTP/2)

The reasons, given that several front ends are needed:
- **The HTTP stack is needed anyway.** MCP over HTTP needs an HTTP
  server in the emulator. gRPC (`tonic`) and the MCP endpoint share one
  stack (`tokio`/`hyper`) on one port. A hand-written binary protocol
  would add a second server beside it, not replace one.
- **Every client language is already covered:** C# (`Grpc.Net.Client`),
  TypeScript in the VS Code extension (`@grpc/grpc-js`), Python and Rust.
  A custom protocol needs a transport written and maintained in each.
- **What the plan needs is built in:** streams for events and frames,
  cancellation for long jobs, deadlines, several clients, typed status.

The costs, and how they are contained:
- **Dependencies and build time:** only `crates/debug-server` depends on
  `tokio`/`tonic`, behind the `debug-server` Cargo feature.
- **Runtime:** nothing starts without `--debug-server`. When it is on,
  the runtime uses one or two threads that sleep while idle; the
  emulation thread never runs async code.
- **Per-call overhead:** loopback gRPC is typically tens to a little over
  a hundred microseconds. It is measured in stage 2 against the gates
  below. If it misses them, the fallback is a raw TCP front end for the
  same schema: protobuf messages with a length prefix and request ids.
  This is possible because the engine does not depend on gRPC.

**Gates for stage 2** (direct connections are only kept if they hold):
- **Latency:** median round trip for a small request (read 16 bytes) is
  under 200 µs on loopback, with the game running. Measured with a
  bench client in the repo.
- **Bulk reads:** 32 MiB of EE RAM is read in under 100 ms.
- **Idle cost:** with `--debug-server` on and no client, emulator speed
  is within noise of the server off, and the server threads use no
  measurable CPU.
- **Off means off:** `bench-ab --icount` is identical to `main` with the
  server off.

### Comparison

| Option | For | Against |
|---|---|---|
| **gRPC** (`tonic` in Rust) | One `.proto` schema; generated clients for C# (Bridge/MCP), TypeScript (extension) and Python (scripts); unary and streaming calls; per-call deadlines and cancellation; many clients per server; typed errors; `grpcurl` and reflection for poking at it by hand | Pulls `tokio`/`hyper`/`tonic` into one crate (compile time, binary size). Mitigated by the crate boundary and the Cargo feature |
| Custom framing + protobuf over TCP | Small dependencies | Multiplexing, streaming, cancellation and a client per language written by hand: rebuilding gRPC, badly |
| WebSocket + JSON-RPC (DevTools style) | Browser-friendly | JSON for megabytes of memory; schema by convention |
| Debug Adapter Protocol | VS Code's built-in debugging UI | No scans, analysis, frames or patches. Good as an **adapter on top** later, not as the core |
| GDB remote protocol | Ghidra, IDA and gdb could attach | Same: a later **adapter** |

Loopback gRPC round trips are well under a millisecond. The slowness
today comes from round-trip count and data volume, which the design
removes, not from per-call overhead.

### Shape

- **Services** (one per area):
  - `Session`: hello, capabilities, clients, events;
  - `Execution`, `Breakpoints`, `Watchpoints`, `Memory`, `Registers`;
  - `Code`: disassembly, hints;
  - `Index`: functions, xrefs, tables, strings;
  - `Search`: scan sessions, pointer scan;
  - `Snapshots`, `Trace`: traces, coverage, logs;
  - `Os`, `Symbols`, `Patches`, `State`;
  - `Input`, `Network`, `Media`: frames, screenshots, audio, console.
- **Addresses** are `(space, offset)`, with spaces `EeVirtual`, `EeRam`,
  `Scratchpad`, `Bios`, `IopVirtual`, `IopRam`, `Vu0/1Code/Data`,
  `GsLocal`, `Spu2Ram`, `EeIo`, `IopIo` and `GsPrivileged`.
  - Register-space reads with side effects (FIFOs) need an explicit
    flag.
  - `Translate` gives the aliases of a location for display.
  - PCs are reported exactly as executed.
- **Errors:**
  - per call, with gRPC status plus a detail message: `Unmapped{space,
    offset}`, `NotPaused`, `Unavailable{reason}`, …;
  - reads return partial data with valid ranges instead of failing;
  - `Hello` lists services, spaces, limits and features, such as
    "symbols loaded" or "network adapter present".
- **Streams instead of polling:**
  - `Events`: pause/resume with reason and client, breakpoint and watch
    hits, exceptions, state loaded, reset, module loaded, code
    invalidated;
  - `Watch(list)`: values pushed on change, at most once per field;
  - `Console`, `Frames(format, max fps)` (the slow subscriber drops
    frames), `NetCapture(filter)`, `TraceRecords(id)`, and progress of
    long jobs (index, pointer scan).
- **Long jobs:** index builds, scans and pointer scans are jobs. The
  client gets an id, a progress stream, a result in pages, and can
  cancel.
- **Bulk data:** `bytes` fields. Memory reads of any size stream in
  1 MiB chunks. Paged results everywhere (functions, xrefs, scan
  results).
- **Remote use:** binds `127.0.0.1` by default. `--debug-server
  0.0.0.0:port --token …` allows a debugger on another machine, with
  TLS optional. Because analysis runs in the emulator, a remote client
  over a LAN only moves results, not memory images.
- **Versioning:** the schema lives in this repo (`proto/ps2debug.proto`)
  and is published as a versioned artifact. Fields are only ever added.
  `Hello` reports the version.

### MCP: two servers

The AI layer is split along the same line as the features:

| Server | Lives in | Tools | Talks to |
|---|---|---|---|
| **Emulator MCP** | This repo, two transports with the same tools: stdio (`crates/mcp`, `ps2 mcp [--attach addr]`) and streamable HTTP (`/mcp` on the debug server's port) | Everything live: execution, breakpoints, memory, registers, disassembly with hints, index and xrefs, scans, pointer scan, snapshots, traces, coverage, OS views, symbols, patches, state, pads, network, screenshots | The emulator's gRPC API, as one more client |
| **Code Designer MCP** | Code Designer (rewrite of `CodeDesigner.AI`) | Project database (labels, structs, data formats, notes), CDS compile and patch, cheat archive, porter and converter, assets, media managers, online servers, agent coordination, memories and orchestration | The workspace service and the database |

Why split:
- **The emulator MCP works without Code Designer.** Any MCP client can
  debug a game with nothing but `ps2`. It also stays small (token
  economy), and it is versioned with the schema it wraps, so tools can't
  drift from the API.
- **Code Designer's MCP stops carrying emulator plumbing.** It keeps
  what is specific to Code Designer.

How the emulator MCP works:
- **Tools come from the schema.** Custom options in the `.proto` give
  each method its tool name, a short description, a domain and a risk
  level (read-only, writes memory, dangerous). The emulator MCP builds
  its tool list from them.
- **Profiles work as Code Designer's do.** Domains and a risk cap, the
  idea of `ToolProfile`/`ToolRisk` (for example `--profile live-debug`,
  `--readonly`).
- **Long jobs** (index, scans, pointer scan, traces) return a job id the
  agent awaits or checks.
- **Two transports share one tool table** (built from the schema):
  - **stdio** (`ps2 mcp`) is an ordinary gRPC client and adds nothing
    to the emulator process;
  - **HTTP** runs in the debug server and calls the engine directly.

  Both are off unless asked for.

How the two servers cooperate:
- **Shared vocabulary.** Both use the same address notation (`space:offset`, e.g.
  `ee:0x1234560`) and symbol names. An agent can find a function with
  emulator tools and save a label with Code Designer tools.
- **Labels reach the emulator through the workspace service.** When a
  label is saved, the service pushes it to the emulator's symbol map,
  so the emulator MCP's disassembly shows it at once. The agent does
  not copy anything between the servers.
- **Coordination stays in Code Designer's MCP.** Multi-agent sessions,
  orchestration and memories stay there. Agents attach the emulator MCP
  alongside it.

Code Designer's skills (`cd-reverse-function`, `cd-cheat-port`, …) are
rewritten to use both servers.

## 6. Plan

Each stage is a PR in Ps2Emulator. Code Designer gets the matching
client work, tested with SOCOM II (`F:\Games`), and every Ps2Emulator
PR reports benchmarks with the server off and listening. Stages 3–6 can
proceed in parallel once Stage 2 is in.

| Stage | Emulator | Code Designer | Done when |
|---|---|---|---|
| **1. Engine** | `crates/debug`: run modes, pause and step kinds, EE and IOP breakpoints with conditions, watchpoints through a wrapping bus, address spaces, register files, event bus. Unit tests against small programs (the `emulator-testing` helpers) | — | Engine tests pass; `bench-ab --icount` identical with it off |
| **2. Protocol core** | `crates/debug-server` (tonic), schema v1: `Session`, `Execution`, `Breakpoints`, `Watchpoints`, `Memory`, `Registers`, `Code` (plain disassembly), `Events`, `Console`, `Frames`; `--debug-server` | Generated C# and TS clients. The extension's disassembler, memory view, registers, breakpoints, console and game view on the new API, direct | A paused game is browsable and steppable from VS Code with no Bridge involved; event latency measured |
| **3. Symbols and code index** | `Symbols` (ELF symtab, map files, pushed labels and data formats); `crates/analysis` code index on snapshots with page-invalidation refresh; disassembly rows with symbols, xrefs and code/data | Workspace service (new Bridge) pushes label sets and formats; xref and function views on `Index` | Xrefs and function list for SOCOM II's main ELF match or beat today's Bridge output |
| **4. State hints** | Hint simulation with the interpreter on an overlay bus; hints in `Code` rows | Disassembler comment column from the server | Hints match today's `MipsAnalyzer` on sample functions, with any differences explained (expected where the C# analyzer is wrong) |
| **5. Search and memory tools** | Scan sessions, pattern/string/float search, pointer scan, snapshots and diff, `Watch` subscriptions | Scanner, memory diff, watch lists and pointer UI on the new API | A health-value scan, then a pointer chain to it, in SOCOM II without moving RAM to the client |
| **6. Dynamic analysis and OS views** | Traces, coverage and diff, who-writes/reads logs, observed indirect calls fed into the index, threads, modules, stack walk | Trace, coverage and call-stack views | "What code runs when I fire" and "who writes the health value" in one run each |
| **7. Patches and devices** | Patch engine; pads; DEV9 network (reusing the adapter and NAT from PR #61's branch); audio; `State` service wired to the save-state project once it lands (slots, rewind) | Cheat engine moves from guest injection to `Patches`; pad, network and save-state panels | A cheat list applies natively; pads and network work from the UI |
| **8. Retire the old stack** | Emulator MCP complete (it grows from stage 2: each stage adds its tools) | Code Designer MCP rewritten for workspace tools only; skills use both servers; old Bridge, `PineClient`, `InternalEmulatorClient` and the C# emulator retired | Today's AI workflows (`cd-reverse-function`, `cd-cheat-port`, …) run on the two new servers |
| **9. Adapters (optional)** | GDB remote stub (Ghidra/IDA), DAP adapter, breakpoints in recompiled code | — | — |

**Save states are a separate project**, with their own design doc, and
not a stage of this plan:
- Every device crate has to serialise its state, versioned, with
  round-trip tests ("save, load, run N cycles, compare with an unbroken
  run").
- They help emulator testing as much as debugging.
- The debugger's `State` service (file, slots, rewind) is a thin layer
  on top, added when the project lands.

The emulator MCP (`crates/mcp`, `ps2 mcp`) starts in stage 2 with the
core tools. Each later stage adds its own tools in the same PR, so AI
debugging is usable early and stage 8 is about retiring the old stack.

## 7. Decisions

| # | Question | Decision |
|---|---|---|
| 1 | PR #61 (PINE) | **Paused.** Code Designer's UI and Bridge are rebuilt against this plan. Parts of the branch worth reusing: the DEV9 adapter and user-mode NAT, the GS stream's frame encoding, and the debugger memory accessors on `Ee` |
| 2 | Protocol | **gRPC**, behind a transport-neutral engine (§5). Kept only if the stage-2 latency and idle-cost gates hold; otherwise a raw TCP front end for the same schema |
| 3 | Direct clients | **Yes**, under the same stage-2 gates. The cost to the emulator is the same whichever client connects; going direct removes the relay hop |
| 4 | Code Designer's C# emulator | **Retired** in stage 8, with `PineClient` and `InternalEmulatorClient` |
| 5 | Emulator MCP transport | **Both:** stdio (`ps2 mcp`) and streamable HTTP (`/mcp` on the debug server) |
| 6 | Save states | **A project of their own**, outside these stages; `State` is wired up when it lands |

Still open, to settle when the stage starts:
- the port number;
- the address notation used in tools (`ee:0x…`);
- whether the GDB and DAP adapters are wanted at all.
