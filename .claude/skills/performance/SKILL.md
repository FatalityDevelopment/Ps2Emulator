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

Workflow for a hot-path change — always A/B, and gate on the
**deterministic** metric:

```sh
scripts/bench-ab.sh --icount       # host instructions per EE instruction (valgrind)
scripts/bench-ab.sh                # wall clock, best of 7 interleaved runs
scripts/bench-ab.sh main 9         # wall clock vs another ref
```

1. Run `scripts/bench-ab.sh --icount` before committing a hot-path change.
   It counts host instructions with cachegrind, so it is immune to machine
   noise and to code-layout luck. An increase > 1% needs a justification.
2. Also run the wall-clock mode. It catches cache/memory effects that
   instruction counts miss, but **code placement alone moves it ±15%**:
   identical machine code at a different address measured 10–19% apart.
   Never act on a wall-clock change that `--icount` does not confirm.
3. Put both lines in the commit message.
4. If `--icount` regresses, check inlining first:
   `nm -C --size-sort target/release/ps2 | grep SystemBus` — a hot function
   that suddenly appears as a symbol is no longer being inlined.

## Baseline history

| Change | icount (host instr / EE instr) | wall clock |
|---|---|---|
| Initial interpreter | — | 131 MIPS |
| Const-size `Memory<SIZE>`, single-cycle COUNT tick | — | 148 MIPS |
| Scheduler, timers, vblank, DMAC/SIF/GS + bus fast/slow split | — | A/B 141.7 → 149.6 |
| IOP alongside (1 IOP instr per 8 EE) | — | A/B 142.8 → 133.9 (more work) |
| IOP DMA + SIF DMA | 100.81 → 100.56 | layout noise only |

`bench` counts EE instructions only; the IOP runs an idle loop beside them,
so IOP costs show up per EE instruction.

**Current target:** ~100 host instructions per EE instruction (IOP share
included) is high for an interpreter; well-tuned ones manage 20–40. The
per-instruction floor is fetch + decode + step bookkeeping; the next real
win is a decoded-instruction cache (see roadmap).

Lessons:
- Device outputs are synced through dirty flags, never per step (the IOP
  interrupt line per-step sync cost ~6%).
- `IOP_SLICE` 128 → 256 EE cycles halved scheduling overhead.
- Diagnostics must be bounded: an unbounded unhandled-access map made a
  runaway IOP 3× slower and grew memory without limit (`UnhandledLog` caps
  at 1024 addresses).
- Per-sync device work needs a cheap idle gate (see `System::run_sif_dma`).

Experiments that did **not** help (don't retry without new evidence):
`panic = "abort"` (±0), `lto = "fat"` (−7%), removing the per-step INT0 sync
(±0), `-C llvm-args=-align-all-functions=6` (does not stabilise timings:
loop placement inside functions still varies).

## Profiling

```sh
cargo build --release -p ps2          # release profile keeps debug info
valgrind --tool=callgrind target/release/ps2 bench --steps 2000000
callgrind_annotate callgrind.out.*    # where the host instructions go
# or, where available: perf record -g target/release/ps2 bench
```

## Roadmap

The interpreter is the reference. Planned speedups, each validated against
it: decoded-instruction cache per page, block-based cached interpreter, then
an x86-64/AArch64 recompiler.
