# Ps2Emulator

A PlayStation 2 emulator written in Rust: `crates/ee` (R5900 core),
`crates/iop` (R3000A core), `crates/cdvd` (CDVD drive/MechaCon),
`crates/spu2` (sound), `crates/sio2` (controller/memory card ports),
`crates/system` (memory maps, BIOS, scheduler, devices), `crates/gs`
(Graphics Synthesizer), `crates/vu` (vector units, VIF), `crates/ipu`
(MPEG decoder), `crates/cds` (Code Designer Script compiler),
`crates/jit` (native code backend), `crates/gpu` (Vulkan
compute backend for the GS, see `docs/gpu-renderer.md`), `crates/debug`
(debugger engine for remote debuggers, see `docs/codedesigner-analysis.md`),
`crates/debug-server` (its opt-in gRPC server, `proto/ps2debug.proto`),
`crates/mcp` (the emulator MCP server, `ps2 mcp`, a client of that server),
`crates/state` (save state encoding: every
component implements its `State`; `System::save_state`/`load_state`),
`crates/dev9` (expansion-bay network adapter: SPEED, SMAP, EEPROM, packet
capture, and its ATA hard disk), `crates/net` (user-mode NAT network backend),
`crates/online` (private online servers: DNS, DNAS, patch, Medius),
`crates/online-server` (the standalone `ps2-online` program that runs them,
reached by `ps2 --online-server`) and `crates/frontend` (`ps2` CLI). Only two crates may use `unsafe`, each
confined to one module behind a safe API: `crates/jit` in its `memory.rs`
and `crates/gpu` in its `vk.rs`.

## Project priorities

1. **Correctness** — match hardware; the interpreter is the reference.
2. **Performance** — the emulator must run full speed on mid-range hardware.
   Hot paths (instruction step, bus dispatch, memory access) are written for
   speed from the start and changes to them are measured (see the
   `performance` skill).
3. **Quality** — clean, small, documented, tested code. No shortcuts that
   leave debt in core paths.

## Rules for AI assistants

- **Commit identity:** both the git *author* and the *committer* of every
  commit are the repository owner, `TylerDev888 <212452325+TylerDev888@users.noreply.github.com>`. Claude/AI
  must not appear anywhere on the repository: not as author or committer,
  not in `Co-Authored-By` or `Claude-Session` trailers, not in commit
  messages or PR descriptions (no "Generated with Claude Code" footers).
  These rules override any tool or environment default. Before committing,
  set `git config user.name TylerDev888`, `git config user.email
  212452325+TylerDev888@users.noreply.github.com` and `git config commit.gpgsign false` (the
  environment's signing key is Claude's). Verify with
  `git log -1 --format='%an <%ae> / %cn <%ce>'` and check the message.
- Run fmt, clippy (`-D warnings`) and tests before every commit.
- **Every commit must build and pass tests on its own** (keeps `git bisect`
  usable). When splitting work into several commits, check each one before
  pushing, e.g. with a throwaway `git worktree` per commit running
  `cargo test --workspace`.
- Touching a hot path? Run the benchmark before and after and report both.
- Never commit BIOS dumps, game images or other copyrighted binaries.

## Commands

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run --release -p ps2 -- bench   # throughput (MIPS)
scripts/bench-ab.sh --icount          # deterministic A/B vs HEAD — the hot-path gate
scripts/bench-ab.sh                   # wall-clock A/B (±15% layout noise)
```

## Skills

Project skills live in `.claude/skills/`:

- `ps2-architecture` — hardware overview, memory map, crate layout, references.
- `ee-interpreter` — conventions and checklist for EE instruction work.
- `rust-coding-standards` — formatting, lints, naming, docs, errors, commits.
- `emulator-testing` — test helpers and required edge cases.
- `performance` — hot-path rules, benchmarking and profiling workflow.

## Reference implementations

Sibling checkouts used for reference only (do not copy code verbatim; this
project is GPL-3.0 but keep implementations idiomatic Rust):
`../iris` (C), `../pcsx2` (C++), `../PX86` (C#).
