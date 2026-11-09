---
name: emulator-testing
description: How to test emulator components in this repo — the TestBus RAM, the mini R5900 encoder, program setup helpers and what edge cases to cover. Use when adding tests for EE instructions or debugging a failing test.
---

# Testing the emulator

## Commands

```sh
cargo test --workspace                 # everything
cargo test -p ps2-ee --test mmi        # one integration test file
cargo test -p ps2-ee pmaddw            # tests whose name contains "pmaddw"
```

## Layout (`crates/ee/tests/`)

| File | Covers |
|---|---|
| `common/mod.rs` | `TestBus`, `setup`, `run`, `gpr`, and the `asm` encoder |
| `control_flow.rs` | ALU, branches, jumps, exceptions, interrupts, mult/div |
| `memory.rs` | loads/stores, unaligned access, LQ/SQ, scratchpad |
| `mmi.rs` | 128-bit SIMD instructions |
| `fpu.rs` | COP1 arithmetic, flags, conversions, compares |

Each integration test file starts with `mod common;` and
`use common::{asm::*, *};`.

## Helpers

- `TestBus` — 4 MiB little-endian RAM mirrored over the physical address
  space. `bus.word(vaddr)` / `bus.set_word(vaddr, v)` take KSEG0 addresses.
- `setup(&program)` — loads words at `PROGRAM_BASE` (`0x8001_0000`), puts the
  core in kernel mode with BEV/ERL cleared (vectors at `0x8000_0180` /
  `0x8000_0200`) and returns `(Ee, TestBus)`.
- `run(&program, steps)` — `setup` + execute `steps` instructions.
- `DATA_BASE` (`0x8002_0000`) — free memory for load/store tests.
- `asm::*` — register names (`T0`, `A0`, `RA`, ...) and encoders (`addiu`,
  `beq`, `lq`, `mmi(rs, rt, rd, sa, funct)`, `fpu_s(funct, fd, fs, ft)`,
  `cop(n, sub, rt, rd, sa, funct)`). Add new encoders here as needed, keeping
  the one-line-per-instruction table style.

## Writing a test

```rust
#[test]
fn psubsb_saturates() {
    let ee = exec(mmi(A0, A1, V0, 0x19, 0x08), 0x80, 0x01);
    assert_eq!(ee.gpr(V0 as usize) & 0xff, 0x80);
}
```

- Preload registers with `ee.set_gpr`, `ee.fpu_mut().set_reg`,
  `ee.cop0_mut().write` instead of long setup programs.
- Name tests after the behaviour, not the opcode number.
- Remember: one `step` per instruction, and delay slots count as a step.

## Edge cases to always cover

- Writes to `$zero` are ignored; upper 64 GPR bits preserved by non-MMI ops.
- Sign extension of 32-bit results and of loaded bytes/halfwords/words.
- Overflow (`ADD`, `ADDI`, `DADD`, `SUB`): exception raised, `rd` unchanged.
- Division by zero and `i32::MIN / -1`.
- Saturation boundaries for MMI (`0x7fff`/`0x8000`, `u32::MAX`).
- Exceptions in a delay slot (EPC = branch address, `Cause.BD` set).
- FPU: overflow clamp to ±max, denormal flush, round toward zero, flags.

## Future: test ROMs

Once the system crate exists, add ELF-based tests (e.g. ps2autotests) under
`tests/roms/` with expected output; never commit commercial software.
