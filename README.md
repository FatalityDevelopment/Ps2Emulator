# Ps2Emulator

A PlayStation 2 emulator written in Rust.

## Status

| Component | State |
|---|---|
| EE (R5900) interpreter | Integer ISA, MMI, COP0, FPU (COP1), exceptions, interrupts, scratchpad |
| VU0 macro mode (COP2) | Not started |
| TLB translation | Registers/instructions only; fixed mapping used |
| IOP, GS, VU, DMAC, SPU2, CDVD | Not started |

## Building

Requires a stable Rust toolchain (1.85+).

```sh
cargo build --release
cargo test --workspace
```

## Layout

```
crates/ee   ps2-ee — Emotion Engine core (reference interpreter)
.claude/    AI assistant skills describing architecture and conventions
```

## Legal

You must dump your own BIOS from a console you own. No BIOS or game images
are distributed with or committed to this project.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
