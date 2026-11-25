---
name: ps2-architecture
description: PS2 hardware overview, memory map and how this Rust emulator's crates map onto it. Use before designing or adding any new emulated component (EE, IOP, GS, VU, DMAC, timers, SIF, BIOS loading) or when deciding which crate a change belongs in.
---

# PS2 architecture and project layout

## Hardware at a glance

| Component | Role | Notes |
|---|---|---|
| EE (Emotion Engine) | Main CPU, MIPS R5900 @ ~294.912 MHz | 128-bit GPRs, MMI SIMD, COP0, COP1 (FPU), 16 KiB scratchpad |
| VU0 / VU1 | Vector units | VU0 also usable as COP2 ("macro mode") from the EE |
| GS | Graphics Synthesizer | Fed by the GIF (PATH1/2/3) |
| IPU | MPEG-2 decoder | |
| DMAC | EE DMA controller | 10 channels, drives `INT1` and `CPCOND0` |
| INTC | EE interrupt controller | drives `INT0` |
| IOP | I/O processor, MIPS R3000A @ ~36.864 MHz | PS1 CPU; runs SPU2, CDVD, pads, memcards, USB |
| SIF | EE <-> IOP link | |

## EE physical memory map

| Range | Contents |
|---|---|
| `0x0000_0000..0x0200_0000` | Main RAM, 32 MiB |
| `0x1000_0000..0x1001_0000` | EE hardware registers (timers `0x1000_0000`, IPU `0x1000_2000`, GIF `0x1000_3000`, VIF0/1 `0x1000_3800`/`0x1000_3c00`, DMAC `0x1000_8000`, INTC `0x1000_f000`, SIF `0x1000_f200`) |
| `0x1100_0000..0x1101_0000` | VU0/VU1 micro and data memory |
| `0x1200_0000..0x1200_2000` | GS privileged registers |
| `0x1a00_0000..0x1a01_0000` | DVE command interface ("BA0", 16-bit only; `system/src/dve.rs`, PCSX2's model) |
| `0x1f40_2000..0x1f40_2100` | CDVD registers, 8-bit only (the OSD polls the disc type here; same `Cdvd` as the IOP side) |
| `0x1c00_0000..0x1c20_0000` | IOP RAM (2 MiB) as seen from the EE |
| `0x1fc0_0000..0x2000_0000` | BIOS ROM (4 MiB) |

## IOP physical memory map

| Range | Contents |
|---|---|
| `0x0000_0000..0x0080_0000` | IOP RAM, 2 MiB mirrored ×4 |
| `0x1000_0000..0x1001_0000` | DEV9: SPEED `0x00..0x100`, SMAP `0x100..0x4800` (EMAC3 `+0x1f00`, descriptors `+0x2f00`); reads 0 without `--network` |
| `0x1d00_0000..0x1d00_0100` | SIF registers (IOP side) |
| `0x1f80_0000..0x1f80_0400` | Scratchpad, 1 KiB |
| `0x1f80_1070..0x1f80_107c` | IOP INTC (`I_STAT` AND-acknowledged, `I_CTRL` cleared on read) |
| `0x1f80_1080..0x1f80_1100` | IOP DMA channels 0–6, `DPCR`, `DICR` |
| `0x1f80_1100..0x1f80_1130` | IOP timers 0–2 (16-bit) |
| `0x1f80_1480..0x1f80_14b0` | IOP timers 3–5 (32-bit) |
| `0x1f80_1500..0x1f80_1580` | IOP DMA channels 7–13, `DPCR2`, `DICR2` |
| `0x1f80_146e` | `DEV9_R_REV` (`0x32`: expansion bay) |
| `0x1f40_2000..0x1f40_2100` | CDVD (byte registers; reads have side effects) |
| `0x1f80_8200..0x1f80_8284` | SIO2 (`DATAIN`/`FIFO` are byte ports) |
| `0x1f90_0000..0x1f90_0800` | SPU2 (16-bit registers; core 1 at `^ 0x400`) |
| `0x1fc0_0000..0x2000_0000` | BIOS ROM (shared with the EE) |
| `0xfffe_0130` | Cache control |

Virtual: KSEG0 `0x8000_0000` (cached) and KSEG1 `0xa000_0000` (uncached) map
the low 512 MiB; `0x7000_0000` is the scratchpad. The core currently uses a
fixed translation (see `crates/ee/src/memory.rs`) matching the TLB the BIOS
programs, including the kernel's KSEG3 window `0xffff_8000` → RAM
`0x7_8000`; the TLB is stored but not yet consulted.

## Crate layout

```
crates/
  ee/        ps2-ee: R5900 core (interpreter, COP0, FPU, scratchpad, disassembler).
             Talks to the rest of the system only through the `Bus` trait.
  system/    ps2-system: `System` (owns every component, runs events),
             `SystemBus` (EE physical memory map), `Memory<SIZE>`, BIOS/ROMDIR,
             `Scheduler`, EE timers, INTC, DMAC + SIF register files, MCH
             (RDRAM init handshake), ELF loader.
  gs/        ps2-gs: privileged registers, vsync/field, `VideoTiming`; GIF
             parser (PACKED/REGLIST/IMAGE); 4 MiB local memory with every
             PSM swizzle (`memory.rs`); reference rasterizer (`draw.rs`:
             points, lines, flat/Gouraud triangles, strips, fans, sprites;
             XYOFFSET, scissor, FBMSK); textures (`texture.rs`: CLUT,
             wrap modes, nearest/bilinear, TFX); pixel operations
             (`pixel.rs`: fog, alpha/destination alpha/depth tests,
             blending, FBA); host→local and local→local transfers;
             display capture.
  iop/       ps2-iop: R3000A core (load delay slots, COP0 mode stack/RFE,
             cache isolation). Talks to `ps2_iop::Bus`.
  cdvd/      ps2-cdvd: CDVD drive + MechaCon. Byte registers; N-commands
             (seek/stop/pause/standby, CD and DVD reads, GetToc, `0x0c`
             ReadKey: PCSX2's serial-derived disc key in registers
             `0x20..=0x39`, which the BIOS checks before booting) over
             `Disc` images (ISO, streamed per sector, type from SYSTEM.CNF,
             dual-layer PTP from layer 1's volume descriptor); S-commands
             (version, RTC, NVRAM, config, IDs, `0x36` region params; a new NVRAM
             gets PCSX2's PStwo region defaults for the BIOS region;
             `0x80..=0x88`/`0x8f` memory card auth always succeeds, as in
             PCSX2, otherwise MCMAN sees no PS2 card); 1 KiB NVRAM; RTC in
             emulated time. Reads/seeks/stop are timed jobs (`timing.rs`:
             PCSX2's spin-up, seek, rotation and CLV/CAV sector model, in
             EE cycles) pumped by `system/src/cdvd_dma.rs` (IOP DMA channel
             3) once `Cdvd::next_due` has passed.
  spu2/      ps2-spu2: SPU2 register file (reset values, ATTR/STATX), 2 MiB
             sound RAM via the TSA data port and DMA blocks (plain at TSA,
             24 IOP cycles/word; auto-DMA into the 0x2000/0x2400 input
             buffer, timed at 48 kHz). IRQA: DMA passes fire at completion,
             data-port hits at once; flags in SPDIF IRQINFO. Transfers run
             in `system/src/spu2_dma.rs` (IOP channels 4/7, completion via
             `Event::Spu2Dma`). No voices/reverb/audio output yet.
  sio2/      ps2-sio2: SIO2 command queue/FIFOs, a DualShock 2 (poll,
             config, mode switch, response bytes, motors) and an 8 MiB memory
             card (PCSX2 protocol, flash AND-writes, block erase, standard
             .ps2 images). Multitap reports missing. DMA blocks supported
             (IOP channels 11/12 run in `system/src/sio2_dma.rs`).
  vu/        ps2-vu: VU0/VU1 micro and data memories (`VuMemory`) and the
             VIF command processor (`Vif`: UNPACK with masks/modes/cycles,
             MPG, MSCAL double buffering, DIRECT to PATH2, stalls). The
             system maps VU memory at 0x1100_0000, VIF registers/FIFOs, and
             runs DMA channels 0/1 in `system/src/vif_dma.rs`. `Vu` is
             the micro-mode interpreter (`micro/`: upper/lower ops, PCSX2
             pair rules; `micro/pipeline.rs` models flag, Q/P and VI
             latencies and stalls, which vertex loops rely on); VIF
             `MSCAL` runs it to the E bit at once, pausing at each
             `XGKICK` so the PATH1 packet is read before its buffer is
             reused. Each GIF path has its own packet parser in the GS.
  ipu/       ps2-ipu: the IPU — registers, MSB-first checkpointed input
             bitstream (`bitstream.rs`), MPEG-2 VLC tables (`vlc/`,
             generated from PCSX2's tables), block decode/IDCT (`mpeg.rs`),
             IDEC/BDEC/VDEC phases (`decode.rs`), CSC/PACK (`colour.rs`).
  pine/      ps2-pine: PINE server for PCSX2 tools (Code Designer):
             `protocol.rs` (upstream opcodes 0x00-0x0f plus the
             FatalityDevelopment/pcsx2 debugger extensions up to 0x46,
             same layouts), `debugger.rs` (pause, breakpoints, frame
             advance, pad overrides; `Debugger::run` interprets only
             while breakpoints exist), `server.rs` (TCP on Windows, Unix
             socket elsewhere, packets handed to the emulation thread),
             `gs_stream.rs` (frames as JPEG to subscribers, port via
             0x40). Network messages 0x38-0x3f drive `ps2-dev9`.
  dev9/      ps2-dev9: the expansion-bay DEV9 (PCSX2's `DEV9.cpp`/
             `smap.cpp`): SPEED registers and interrupt, 93C46 EEPROM
             with the MAC (`eeprom.rs`), SMAP descriptors, FIFOs, EMAC3
             and PHY (`smap.rs`), packet capture and filters
             (`capture.rs`), the dissector (`dissect.rs`). Frames go
             through a `NetBackend`; absent without one. `ps2-system`
             maps it, runs DMA channel 8 and the IOP interrupt 13 at each
             IOP sync (`dev9_dma.rs`).
  net/       ps2-net: `Sockets`, a user-mode NAT on its own thread: ARP,
             DHCP, DNS (host resolver, `dns.rs`), gateway pings, UDP
             associations and proxied TCP (`tcp.rs`) over host sockets.
  frontend/  ps2: CLI binary — `bios`, `elf`, `bench` commands, tracing;
             `--window` shows the display live (`window.rs`, minifb):
             emulation on a worker thread, one field per frame offer.
             Port 1 is driven by the keyboard and a virtual controller
             window (`controller.rs`, CodeDesigner's joker-page layout)
             through `input.rs` (atomics; taps latched for one field).
             `--memcard`/`--nvram` load images and save them on exit (BIOS
             settings live in NVRAM, not on the memory card).
             A console window (`console.rs`, font8x8) shows EE and IOP
             console text live (scrollable; also printed to stdout).
```

New chips get their own crate (`iop`, `gs`, `vu`, `dmac`, ...) with no
cross-crate globals; `ps2-system` wires them together. Unknown MMIO is not an
error: `SystemBus` returns 0, records it, and `ps2` prints the top offenders,
which is the to-do list for boot progress. IOP modules' `Kprintf` and stdout
`write` calls are captured through IRX import stubs (`Bus::import_call`,
`system/src/iop_console.rs`) and printed by `ps2` as the IOP console.

Time is EE cycles (1 per instruction for now). The IOP runs at 1/8 of that
in slices: an `Event::IopSync` every 256 EE cycles runs `Iop::step` until it
catches up. `IopBus` is a borrowed view over `SystemBus`, so IOP RAM, the
boot ROM and SIF state are shared, never copied. The IOP lags the EE by
up to one slice, so IOP-side devices are evaluated at IOP time
(`IopBus::now`), and lazy counters clamp reads that precede their base.
Timers on both sides share `counter::LazyCounter`.

SIF DMA (`sif_dma.rs`) pumps both 32-word FIFOs at every IOP sync. Packet
layouts: SIF0 IOP tags are followed in IOP RAM by an EE tag quadword; SIF1
IOP tags are the first quadword of the EE data (`[dest|flags, words, 0, 0]`). `System::step` checks one
scheduler deadline and one `lines_dirty` flag; device outputs (INTC → INT0,
DMAC → INT1/CPCOND0) are pushed to the EE only when an MMIO write or event
may have changed them. New timed behaviour = a new `Event` variant, never
per-step work.

## Boot roadmap (next blockers, in order)

Status: the SCPH-70012 (v2.00 USA) BIOS boots the OSD to the "PS2" logo
(~3 billion EE instructions); the IOP console shows each module it loads.
With a configured NVRAM (`--nvram`; a blank one stops at the BIOS's
"Select language" screen) SOCOM II boots from disc: menus, FMVs with
streamed audio pacing them, briefing, mission load and the first mission
itself (in-engine intro, then player control with HUD; ~90 billion
instructions) render correctly. Next: speed (~30 MIPS overall, far from
full speed) and SPU2 voices (989snd logs errors, no sound output).

Debugging long boots: `ps2 bios ... --interactive` keeps the emulator
alive and takes `run`/`tap`/`shot`/`regs`/`dma`/`dis`/`mem`/`io`/`trace`
commands on stdin (`frontend/src/repl.rs`); feed it with
`tail -f commands.txt | ps2 ...` and append commands as you go.
`--press` and `--screenshot-every` script a run from power-on, but input
timing drifts between runs (the RTC starts at host time).


1. SPU2 voices (KON/ENDX and voice IRQA hits) once drivers wait on them;
   CD audio needs BIN/CUE images (ISO has no audio tracks).
   All IOP-side register files the BIOS touches at boot now exist.
2. Concurrent VU execution where games depend on it. GS leftovers:
   mipmapping, dithering, antialiasing, local→host transfers.
   VIF0/VIF1, VU micro and macro mode (COP2), PATH1/2/3, scratchpad
   DMA (`spr_dma.rs`) and the IPU (`crates/ipu`, `ipu_dma.rs`) are done.
   SIF0/SIF1 (`sif_dma.rs`) and GIF PATH3 (`gif_dma.rs`, FIFO stores) are
   done; EE DMA tag helpers are shared in `ee_dma.rs`.
3. GIF registers (GIF_CTRL/MODE/STAT: PATH3 masking and pause), then
   pads/memcards polish.

## Design rules

- Each component owns its state; communication happens through narrow traits
  (`Bus`) or explicit signals (`Ee::set_int0`, `Ee::set_cpcond0`).
- The interpreter is the reference implementation. Any future cached
  interpreter or recompiler must be validated against it.
- Never commit BIOS dumps or game images.

## References

- PS2 dev wiki: https://www.psdevwiki.com/ps2/Main_Page
- Sibling repos checked out next to this one (read-only references):
  - `../iris/src/ee/ee_uncached.c` — compact C interpreter, good for decode tables.
  - `../pcsx2/pcsx2/R5900OpcodeImpl.cpp`, `MMI.cpp`, `FPU.cpp`, `COP0.cpp` —
    most hardware-accurate behaviour, including edge cases.
  - `../PX86/PX86.PS2Emulator/` — C# emulator by the same team.
- Sony "EE Core Instruction Set Manual" and "EE Core User's Manual".
