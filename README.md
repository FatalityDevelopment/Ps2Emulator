# Ps2Emulator

A PlayStation 2 emulator written in Rust.

## Status

| Component | State |
|---|---|
| EE (R5900) interpreter | Integer ISA, MMI, COP0, FPU (COP1), exceptions, interrupts, scratchpad, disassembler |
| System | EE memory map, BIOS loading/ROMDIR, INTC, RDRAM init (MCH), debug console, ELF loader |
| Timing | Event scheduler, EE timers (lazy, interrupts), NTSC/PAL vblank |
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
| VIF / VU | VIF0/VIF1 commands, DMA and FIFOs; VU micro-mode interpreter (no timing model) run by MSCAL; XGKICK (PATH1) and DIRECT (PATH2) |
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
         [--screenshot frame.ppm]                # save the displayed frame on exit
ps2 elf <program.elf> [--bios <bios.bin>]        # bare-metal ELF start
ps2 bench [--steps N]                            # interpreter throughput (MIPS)
```

(`cargo run --release -p ps2 -- <args>` during development.)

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
crates/frontend  ps2 — command-line frontend
scripts/         bench-ab.sh — A/B performance (wall clock or --icount)
.claude/    AI assistant skills describing architecture and conventions
```

## Legal

You must dump your own BIOS from a console you own. No BIOS or game images
are distributed with or committed to this project.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
