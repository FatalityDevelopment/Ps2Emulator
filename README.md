# Ps2Emulator

A PlayStation 2 emulator written in Rust.

## Status

| Component | State |
|---|---|
| EE (R5900) interpreter | Integer ISA, MMI, COP0, FPU (COP1), exceptions, interrupts, scratchpad, disassembler |
| System | EE memory map, BIOS loading/ROMDIR, INTC, RDRAM init (MCH), debug console, ELF loader |
| Timing | Event scheduler, EE timers (lazy, interrupts), NTSC/PAL vblank; idle EE time (`INTC_STAT` polling, the kernel's idle thread) skipped to the next event |
| DMAC / SIF | Register files, INT1 and CPCOND0; SIF0/SIF1 (EE↔IOP), GIF, VIF0/VIF1 and scratchpad (normal, chain, interleave) transfers; IPU in/out; no MFIFO |
| GS | GIF PATH3 (DMA + FIFO), software rasterizer (points/lines/triangles/sprites; textures with CLUTs and bilinear filtering; fog, alpha/depth tests, blending), every pixel format in transfers, 32/16-bit display capture; no mipmapping or dithering |
| Frontend | `ps2` CLI: boot a BIOS, run an ELF, trace, benchmark |
| VU0 macro mode (COP2) | QMFC2/QMTC2/CFC2/CTC2, LQC2/SQC2, BC2, every macro op, VCALLMS(R), CMSAR1 starts VU1 |
| TLB translation | Registers/instructions only; fixed mapping used |
| IOP (R3000A) | Interpreter with load delay, COP0/RFE, cache isolation; IOP INTC, SIF, scratchpad, timers |
| IOP DMA | Register file, DICR/DICR2 interrupts; CDVD, SPU2, SIF and SIO2 channels transfer |
| CDVD | ISO disc images (PS2 CD/DVD and dual-layer detection, timed sector reads via DMA, CD/DVD TOC); MechaCon S-commands; no CD audio |
| SPU2 | Register file, sound RAM data port, DMA (channels 4/7, auto-DMA input buffer), IRQA interrupt; no audio output yet |
| SIO2 | Command queue, FIFOs and DMA; DualShock 2 in port 1; 8 MiB memory cards (`.ps2` images) |
| VIF / VU | VIF0/VIF1 commands, DMA and FIFOs; VU micro-mode interpreter (flag, Q/P and VI pipeline latencies and stalls) run by MSCAL; XGKICK (PATH1) and DIRECT (PATH2) |
| IPU | Registers, FIFOs, DMA; every command: MPEG-2 decoding (IDEC intra slices to RGB, BDEC macroblocks, VDEC symbols; bit-exact with PCSX2's integer IDCT), CSC/PACK colour conversion, SETIQ/SETVQ/SETTH |

## Building

Requires a stable Rust toolchain (1.85+).

```sh
cargo build --release
cargo test --workspace
```

## Usage

```sh
ps2 bios <bios.bin> [--steps N] [--trace N]      # boot from the reset vector
         [--memcard card.ps2]                    # slot 1 card; created if missing, saved on exit
         [--disc game.iso]                       # insert an ISO disc image
         [--nvram bios.nvm]                      # MechaCon NVRAM (BIOS settings); see below
         [--screenshot frame.ppm]                # save the displayed frame on exit
         [--screenshot-every N]                  # ...and frame-<k>.ppm every N instructions
         [--press cross@21g,start@25g]           # scripted port 1 taps (headless runs)
         [--window]                              # live display at console speed, keyboard/virtual controller
         [--interactive]                         # commands on stdin (run, tap, shot, hot, ...; see repl.rs)
         [--pine] [--pine-slot N]                # serve PINE so PCSX2 tools (Code Designer) can attach
         [--network]                             # network adapter (DEV9) on a user-mode NAT
ps2 elf <program.elf> [--bios <bios.bin>]        # bare-metal ELF start
ps2 bench [--steps N]                            # interpreter throughput (MIPS)
ps2 bench-gs [--steps FRAMES]                    # GS rasterizer throughput (ns/pixel)
ps2 bench-vu [--steps RUNS]                      # VU micro-mode throughput (ns/instruction pair)
```

(`cargo run --release -p ps2 -- <args>` during development.)

A new NVRAM has no language or clock settings, so the BIOS stops at its
first-run "Select language" screen instead of booting the disc. Pass
`--nvram` with a configured image (PCSX2 keeps one beside the BIOS dump),
or go through the setup once with `--window --nvram file.nvm`; the settings
are saved on exit. Counts accept `_` separators and `k`/`m`/`g` suffixes;
`--steps` and `run` count EE cycles (one per instruction, plus the idle
time that is skipped).

### Code Designer and other PINE tools

`--pine` serves PINE, the IPC protocol PCSX2 exposes, including the
debugger extensions of the PCSX2 build Code Designer uses: memory reads and
writes, pause/resume/step, breakpoints, registers, disassembly, frame
advance and controller input. It listens where PCSX2 does (TCP
`127.0.0.1:28011` on Windows, `$XDG_RUNTIME_DIR/pcsx2.sock` elsewhere), so
Code Designer's PCSX2 mode (`--pcsx2`) connects to it unchanged:

```sh
ps2 bios scph39001.bin --disc game.iso --window --pine
```

PINE also reports the GS stream, which pushes every displayed frame as JPEG
to Code Designer's game view (it listens on a free `127.0.0.1` port that
PINE advertises), and carries the network messages: adapter status, packet
capture with filters and counters, injecting frames in either direction,
and a text dissector.

Save states, OS thread/module lists, symbols and watchpoints are not
available and fail as PCSX2 does for unknown messages.

### Network

`--network` connects the expansion-bay network adapter (DEV9) to a
user-mode NAT, like PCSX2's "Sockets" mode, so no privileges or TAP device
are needed. The PS2 gets `192.0.2.100` by DHCP; the gateway `192.0.2.1`
answers DNS (with the host's resolver), ARP and pings, and forwards UDP and
TCP through host sockets. The gateway address itself reaches the host's
loopback interface, for servers running on the host. Pings beyond the
gateway are not forwarded (they would need raw sockets).

## Layout

```
crates/ee        ps2-ee — Emotion Engine core (reference interpreter)
crates/system    ps2-system — memory map, BIOS, scheduler, EE devices, wiring
crates/gs        ps2-gs — Graphics Synthesizer
crates/iop       ps2-iop — I/O processor (R3000A) core
crates/cdvd      ps2-cdvd — CDVD drive and MechaCon
crates/spu2      ps2-spu2 — SPU2 sound processor
crates/sio2      ps2-sio2 — SIO2 controller/memory card interface
crates/vu        ps2-vu — vector units (micro mode) and the VIF
crates/ipu       ps2-ipu — image processing unit (MPEG decoder)
crates/jit       ps2-jit — native code backend (x86-64); the only crate with unsafe code
crates/pine      ps2-pine — PINE server (PCSX2's IPC protocol) and GS stream for tools like Code Designer
crates/dev9      ps2-dev9 — DEV9 network adapter (SPEED, SMAP, EEPROM, packet capture)
crates/net       ps2-net — network backends (user-mode NAT over host sockets)
crates/frontend  ps2 — command-line frontend
scripts/         bench-ab.sh — A/B performance (wall clock or --icount)
                 sample-profile.py — sampling profiler for Windows
.claude/    AI assistant skills describing architecture and conventions
```

## Legal

You must dump your own BIOS from a console you own. No BIOS or game images
are distributed with or committed to this project.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
