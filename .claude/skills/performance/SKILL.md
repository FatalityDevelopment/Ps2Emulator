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
- Bus dispatch is split: an `#[inline(always)]` main-RAM fast path and an
  `#[inline(never)]` slow path for everything else. Adding devices must only
  touch the slow path, or the fast path stops inlining (this cost 20% once).
- Per-step device work is forbidden; use the scheduler (`Scheduler`) and
  lazy evaluation (see `timers.rs`). The step loop checks one deadline and
  one dirty flag.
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

Workflow for a hot-path change — always A/B, never compare against an old
number (shared machines drift by ±10% over minutes):

```sh
scripts/bench-ab.sh            # working tree vs HEAD, best of 7 interleaved runs
scripts/bench-ab.sh main 9     # vs another ref, 9 runs
```

1. Run `scripts/bench-ab.sh` before committing a hot-path change.
2. Put its output line in the commit message (`bench: HEAD 141.7 -> 149.6 MIPS`).
3. A regression > 2% needs a justification (e.g. a correctness fix).
   Best-of-7 still swings about ±4% on shared cloud machines: if the result
   is within ±5%, run again with 11 runs before acting on it, and report
   both runs (e.g. `−4.0% / +4.3%: no measurable change`).
4. If something regresses, check inlining first:
   `nm -C --size-sort target/release/ps2 | grep SystemBus` — a hot function
   that suddenly appears as a symbol is no longer being inlined.

## Baseline history

| Change | `bench` MIPS (best of 3, cloud container) |
|---|---|
| Initial interpreter | 131 |
| Const-size `Memory<SIZE>`, single-cycle COUNT tick | 148 |
| Scheduler, timers, vblank, DMAC/SIF/GS + bus fast/slow split | ≈ same (A/B: 141.7 → 149.6) |
| IOP running alongside (1 IOP instr per 8 EE) | A/B: 142.8 → 133.9 (−6.2%, expected: more work) |

`bench` MIPS count EE instructions only; the IOP runs an idle loop beside
them, so IOP-side costs show up as lower EE MIPS.

Lessons from the IOP integration:
- Device outputs are synced through dirty flags, never per step (the IOP
  interrupt line per-step sync cost ~6%).
- `IOP_SLICE` 128 → 256 EE cycles halved scheduling overhead.
- Diagnostics must be bounded: an unbounded unhandled-access map made a
  runaway IOP 3× slower and grew memory without limit (`UnhandledLog` now
  caps at 1024 addresses).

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
