<p align="center">
  <a href="https://github.com/FatalityDevelopment/CodeDesignerStudio"><img src="https://raw.githubusercontent.com/FatalityDevelopment/CodeDesignerStudio/main/docs/images/memory.webp" alt="SOCOM II running in Ps2Emulator, beside its memory in Code Designer Studio" width="900"></a>
</p>

<h1 align="center">Ps2Emulator</h1>

<p align="center">
  A PlayStation 2 emulator written in Rust, made to be debugged.
</p>

<p align="center">
  <a href="#status">Status</a> ·
  <a href="#building">Building</a> ·
  <a href="#usage">Usage</a> ·
  <a href="#code-designer-studio">Code Designer Studio</a> ·
  <a href="#layout">Layout</a>
</p>

*SOCOM II running in Ps2Emulator, shown in [Code Designer Studio](https://github.com/FatalityDevelopment/CodeDesignerStudio) with its memory beside it.*

> **Work in progress.** SOCOM II plays, as in the picture; other games may not, and speed varies with the game and the PC.

## Status

| Part | State |
|---|---|
| EE (R5900) | Recompiler to x86-64, with the interpreter as the reference (`--interpreter`): integer, MMI, COP0, FPU, VU0 macro mode, exceptions and interrupts. The TLB is a fixed mapping |
| VU0 and VU1 | Micro mode with pipeline timing; VU1 compiled to native code and run on a thread of its own; VIF, XGKICK and DIRECT |
| GS | Two renderers checked against each other: Vulkan compute (the default), and a software rasterizer. Every pixel format, texturing, fog, depth, alpha and blending. No mipmapping |
| IOP (R3000A) | Interpreter, DMA, timers, SIF |
| IPU | Every command, for MPEG-2 video |
| SPU2 | 48 ADPCM voices, reverb, 48 kHz stereo, heard through the debug server. No SPDIF |
| Discs | ISO images of CDs and DVDs, dual layer included. No CD audio |
| Controllers and cards | DualShock 2; memory cards as `.ps2` images or folders, in both slots |
| Network and hard disk | The expansion bay's network adapter on a user-mode NAT, and its hard disk as a raw image |
| Tools | Save states, a debug server, an MCP server for AI assistants, an assembler and disassembler, and the Code Designer Script compiler |

## Building

You need [Rust](https://rustup.rs), a current stable version. The GPU renderer needs a Vulkan driver to run; without one the
software renderer is used.

```sh
cargo build --release
cargo test --workspace
```

## Usage

You need a BIOS dumped from your own console.

```sh
ps2 bios bios.bin --disc game.iso --window                 # play a disc in a window
ps2 bios bios.bin --disc game.iso --window --fast-boot     # straight to the game
ps2 bios bios.bin --disc game.iso --window --memcard card.ps2 --nvram bios.nvm
ps2 bios bios.bin --disc game.iso --window --online-server 127.0.0.1
ps2 elf program.elf --window                               # homebrew, without a BIOS
ps2 gpus                                                   # the Vulkan devices it can use
ps2 bench                                                  # speed, in MIPS
```

- In the window, F1 saves the whole machine to a file (`--state`) and F3 loads it.
- `--memcard`, `--memcard2` and `--nvram` files are created when missing and saved on exit. A new NVRAM may stop at the
  BIOS's first-run language screen: go through it once and it is remembered.
- `--renderer cpu|gpu|auto` and `--gpu <name>` choose how and on what the picture is drawn.
- `ps2` alone prints every command and option.

(`cargo run --release -p ps2 -- <args>` during development.)

### Network

`--network` connects the expansion-bay network adapter (DEV9) to a
user-mode NAT, like PCSX2's "Sockets" mode, so no privileges or TAP device
are needed. The PS2 gets `192.0.2.100` by DHCP; the gateway `192.0.2.1`
answers DNS (with the host's resolver), ARP and pings, and forwards UDP and
TCP through host sockets. The gateway address itself reaches the host's
loopback interface, for servers running on the host. Pings beyond the
gateway are not forwarded (they would need raw sockets).

`--online-server <ip>` leads the console to the private servers of [PS2Online](https://github.com/FatalityDevelopment/PS2Online)
instead of the official ones that are gone.

## Code Designer Studio

[Code Designer Studio](https://github.com/FatalityDevelopment/CodeDesignerStudio) is the window for this emulator: the game,
its code, memory, registers, breakpoints and cheats in one workbench. It starts the emulator by itself and drives it over
the Console Debug Protocol (gRPC), which it serves only when asked:

```sh
ps2 bios bios.bin --disc game.iso --debug-server 28100
```

`ps2 mcp` gives an AI assistant the same debugger as MCP tools (`--readonly` leaves out those that write).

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
crates/jit       ps2-jit — native code backend (x86-64)
crates/dev9      ps2-dev9 — DEV9 network adapter (SPEED, SMAP, EEPROM, packet capture) and its ATA hard disk
crates/net       ps2-net — network backends (user-mode NAT over host sockets)
crates/gpu       ps2-gpu — the GS on the GPU (Vulkan compute)
crates/cds       ps2-cds — Code Designer Script compiler
crates/state     ps2-state — save states
crates/debug     ps2-debug — debugger engine; crates/debug-server serves it, crates/mcp gives it to AI assistants
crates/frontend  ps2 — command-line frontend
scripts/         bench-ab.sh — A/B performance (wall clock or --icount)
                 sample-profile.py — sampling profiler for Windows
.claude/    AI assistant skills describing architecture and conventions
```

[docs/gpu-renderer.md](docs/gpu-renderer.md) describes the GPU renderer, and
[docs/remaining-work.md](docs/remaining-work.md) what is left to do.

## Legal

You must dump your own BIOS from a console you own. No BIOS or game images
are distributed with or committed to this project.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
