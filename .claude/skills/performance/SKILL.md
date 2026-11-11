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
| GS pixel pipeline | `crates/gs/src/draw.rs` (`Target::plot`), `texture.rs`, `memory.rs` |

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
| Infallible dispatch groups return `()` (inlines `special`) | 100.49 → 94.13 | |
| COP0 deadline: derived COUNT, one compare per step; lean step | 94.13 → 83.55 | |
| EE input-line sync folded into the scheduler deadline | 83.55 → 81.54 | |
| SPU2 DMA (idle gate per IOP sync, 2 scheduler slots) | 81.60 → 81.71 | |

`bench` counts EE instructions only; the IOP runs an idle loop beside them,
so IOP costs show up per EE instruction.

**Current state:** ~81.5 host instructions per EE instruction (IOP share
included). Remaining per-instruction cost (callgrind, Nov 2026):
step bookkeeping (cycle/pc/next_pc/delay slot) ~15, two-level decode
dispatch ~17, virtual address translation for fetch+data ~10, bus ~3.5,
IOP ~6.5. These are structural: the next real win is a decoded-block
cache that skips per-instruction fetch, translation and decode (see
roadmap), not further micro-tuning.

### Real workloads: the GS dominates

`bench` is a synthetic EE loop. On a real workload the EE is not the
bottleneck: booting the SCPH-70012 BIOS to the browser (1.5 G EE
instructions, `ps2 bios <bios> --steps 1500000000`) ran at ~15 MIPS, with
~80% of the time in the GS rasterizer (`gs.write_gif` → `draw.rs`), ~13%
EE + bus, ~4% GIF DMA, ~2% IOP and ~0% VU1 (Nov 2026, timers around each
component). The boot plots ~1.4 M pixels per field, 84% textured, 53%
blended, all depth tested, at ~225 ns per pixel; full speed needs a few ns.
So GS throughput comes before the EE block cache / recompiler.

`ps2 bench-gs [--steps FRAMES]` measures the rasterizer alone on a frame
shaped like that load and prints ns/pixel. Wall clock on a laptop swings
±50% between runs, so A/B by interleaving builds and comparing the best
and the median of ~9 short runs each.

| GS change | `bench-gs` best / median (ns/pixel) |
|---|---|
| Scissor-clipped sprites, per-primitive state decoding, incremental edge functions, fixed texture filter, CT32/Z32 memory fast path (output bit-identical) | 123.3 → 81.3 / 209.9 → 159.3 |
| Span rasterizer (attributes stepped along a line), packed `u32` colours, page offset tables, pixel loops compiled per mode (`draw.rs` `mode`, `dispatch!`) over `WordRow` scanlines, `Texels` texture layouts | 92.2 → 24.0 / 106.3 → 30.5 |

The same change took the 1.5 G-instruction BIOS boot from 13.0 to 26.7
MIPS with a byte-identical final frame. Span stepping rounds differently
from per-pixel barycentrics: the pinned test scene changed in 46 of its
words, each by 1 in a colour or alpha byte of an interpolated triangle.

Next GS steps: profile `bench-gs` by kind of pixel (untextured fills are
at 1–3 ns; the textured paths are where the remaining time should be),
fixed-point attribute stepping instead of `f64`, then threads.

GS rules learned:
- A pixel loop that decides its operations per pixel from runtime state
  costs ~8 ns a pixel; the same loop compiled for one combination costs
  under 1 ns. Specialise with const generics and pick the instance once
  per primitive (`dispatch!`); keep a general instance as the reference.
- Pixel loops are `#[inline(never)]`. Inlined into the primitive setup
  they share one stack frame, run out of registers and spill their state
  every pixel (15 ns for a plain fill instead of 2).
- Local memory is a fixed-size array (`Words`), so masked indices need no
  bounds checks.
- Check a GS change against `draw::tests::rasterizer_output_is_unchanged`.
  If the checksum moves, dump the scene from both builds and diff the
  words before re-pinning it, and say in the commit what changed.

Rules learned from this round:
- Hot paths must not return `Result` when they cannot fail: it blocked
  inlining of `special` (33 host instructions per call before).
- Never evaluate rarely-changing conditions per instruction; precompute a
  deadline and invalidate it on writes (`Cop0::next_event`).
- One deadline compare per step is the budget for "is anything due";
  new signals piggyback on it (`Scheduler::wake`).

Earlier lessons:
- Device outputs are synced through dirty flags, never per step (the IOP
  interrupt line per-step sync cost ~6%).
- `IOP_SLICE` 128 → 256 EE cycles halved scheduling overhead.
- Diagnostics must be bounded: an unbounded unhandled-access map made a
  runaway IOP 3× slower and grew memory without limit (`UnhandledLog` caps
  at 1024 addresses).
- Per-sync device work needs a cheap idle gate (see `System::run_sif_dma`).

Measuring: only compare icount numbers from the same `bench-ab.sh` run.
Absolute values shift by ~0.8% between checkout directories (the same
commit measured 81.55 in a worktree and 82.19 in the main checkout), so a
number from another session or path is not a baseline.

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
