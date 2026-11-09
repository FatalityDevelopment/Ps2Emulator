---
name: performance
description: Performance rules and measurement workflow for this PS2 emulator — hot-path coding rules, the built-in benchmark, profiling and how to report results. Use whenever changing the CPU step loop, instruction handlers, bus dispatch, memory access, or anything that runs per instruction or per memory access.
---

# Performance

The PS2 EE runs at ~294.9 MHz. Full speed means roughly 300 million EE
instructions per second *plus* IOP, VUs and GS, so every nanosecond in a hot
path matters. Correctness comes first, but performance is a first-class
requirement, not a later phase.

## Hot paths

| Path | File |
|---|---|
| Fetch/decode/execute | `crates/ee/src/cpu.rs` (`step`), `crates/ee/src/interpreter/` |
| Virtual memory access | `crates/ee/src/memory.rs` |
| Physical bus dispatch | `crates/system/src/bus.rs` |
| RAM/ROM storage | `crates/system/src/memory.rs` |

## Rules for hot paths

- No heap allocation, `String` formatting, `Rc`/`RefCell`, locks or
  `dyn Trait` per instruction or per access. Use generics (`B: Bus`).
- Check the most common case first: main RAM before MMIO in bus dispatch,
  fixed-mapping translation before anything else.
- Keep data contiguous and power-of-two sized so masks replace bounds logic.
- Logging of unknown MMIO goes through a `#[cold]` function.
- Prefer `match` on integers over chains of `if` for decode — the compiler
  emits jump tables.
- Don't trade away readability for unmeasured gains. Every "optimization"
  needs numbers.

## Measuring

The frontend has a built-in benchmark that runs a fixed integer/MMI/memory
loop on the full system bus:

```sh
cargo run --release -p ps2 -- bench            # prints MIPS (million instr/s)
cargo run --release -p ps2 -- bench --steps 500000000
```

Workflow for a hot-path change:

1. `git stash`, run `bench` 3 times on the baseline, note the best MIPS.
2. Apply the change, run 3 times again.
3. Report both numbers in the commit message / PR (`bench: 412 -> 455 MIPS`).
4. A regression > 2% needs a justification (e.g. correctness fix).

## Baseline history

| Change | `bench` MIPS (best of 3, cloud container) |
|---|---|
| Initial interpreter | 131 |
| Const-size `Memory<SIZE>`, single-cycle COUNT tick | 148 |

Experiments that did **not** help (don't retry without new evidence):
`panic = "abort"` (±0), `lto = "fat"` (−7%), removing the per-step INT0 sync
(±0). The per-instruction floor is fetch + dispatch; the next real win is a
decoded-instruction cache (see roadmap).

## Profiling

```sh
cargo build --release -p ps2          # release profile keeps debug info
perf record -g target/release/ps2 bench
perf report
```

## Roadmap

The interpreter is the reference. Planned speedups, each validated against
it: decoded-instruction cache per page, block-based cached interpreter, then
an x86-64/AArch64 recompiler.
