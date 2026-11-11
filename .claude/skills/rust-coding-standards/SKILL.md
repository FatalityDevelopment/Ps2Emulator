---
name: rust-coding-standards
description: Coding standards for this Rust PS2 emulator — formatting, lints, naming, documentation, error handling, unsafe policy, module structure and commit hygiene. Use whenever writing or reviewing Rust code in this repository.
---

# Rust coding standards

## Tooling (must pass before every commit)

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI (`.github/workflows/ci.yml`) runs the same commands. Lints are configured
once in the root `Cargo.toml` under `[workspace.lints]`; every crate opts in
with `[lints] workspace = true`. Do not silence lints locally unless the
reason is documented on the same line.

## Language rules

- Edition 2024, `unsafe_code = "forbid"` for the whole workspace, with one
  exception the owner approved (Nov 2026): `crates/jit`, the native code
  backend, which must map executable memory and call into it. There
  `unsafe` is denied crate-wide and allowed only in `memory.rs`; every
  block and impl carries a `// SAFETY:` comment (clippy's
  `undocumented_unsafe_blocks` is denied). The crate's public API is safe
  and must stay sound: generated code may only touch the state slice it is
  handed, at slots checked when the block is compiled (see the crate
  docs). Do not add `unsafe` anywhere else, and do not add a `ps2-jit`
  operation without the argument for why it keeps that property.
- No global mutable state. Components own their state and communicate through
  traits (`Bus`) or explicit method calls.
- Prefer static dispatch (`fn step<B: Bus>(&mut self, bus: &mut B)`) on hot
  paths; avoid `Box<dyn Trait>` per instruction.
- No `unwrap()`/`expect()` in library code except for invariants that are
  impossible to violate (state the invariant in the `expect` message).
- Host-side failures are typed errors (`EeError`); guest-visible faults are
  emulated exceptions. Never `panic!` on guest behaviour.
- Integer casts (`as`) are expected in emulation code; when widening without
  sign change prefer `u64::from(x)` (`clippy::cast_lossless`).

## Naming and structure

- Modules map to hardware units (`cop0`, `fpu`, `mmi`). Instruction handlers
  are named `op_<mnemonic>` (`op_lwl`, `op_div_s`); decode groups are named
  after the opcode group (`special`, `regimm`, `mmi1`).
- Register/bit constants live in small `mod reg { ... }` / `mod status { ... }`
  blocks with doc comments, never as magic numbers in logic.
- Keep functions short; a decode table arm should fit on one line.
- Visibility: as narrow as possible (`pub(super)`, `pub(crate)`). Public API
  is re-exported from `lib.rs`.

## Documentation

- Every public item has a `///` doc comment (`missing_docs` is on).
- Every module starts with a `//!` comment describing the hardware it models.
- Document *why* for hardware quirks and any divergence from references
  (PCSX2, iris), e.g. "LWR only sign-extends when shift == 0".
- No commented-out code, no debug `println!`.

## Tests

- Unit tests for pure helpers in a `#[cfg(test)] mod tests` at the bottom of
  the file; behaviour tests that execute instructions in `crates/<crate>/tests/`.
- See the `emulator-testing` skill for helpers.

## Performance is a requirement

- Hot paths (`Ee::step`, decode, `Bus` dispatch, RAM access) must not
  allocate, lock, use dynamic dispatch, or format strings.
- Mark small hot helpers `#[inline]`; keep cold paths (`unimplemented`,
  logging, exception entry) out of line with `#[cold]` where it helps.
- Measure, don't guess: follow the `performance` skill for any hot-path change.

## Commits and PRs

- **Author *and* commit as `TylerDev888 <212452325+TylerDev888@users.noreply.github.com>`** — never as an AI.
  No `Co-Authored-By`/`Claude-Session` trailers or AI footers in commits or
  PRs; nothing on the repository may show Claude. See CLAUDE.md for the git
  config to set. Verify with `git log -1 --format='%an <%ae> / %cn <%ce>'`.

- Small, focused commits with an imperative subject (`ee: implement PDIVBW`).
- Each commit builds and passes `cargo test --workspace` by itself. A change
  to a shared API and its callers belong in the same commit.
- Prefix with the crate/area: `ee:`, `iop:`, `gs:`, `ci:`, `docs:`.
- Never commit BIOS images, game ISOs or other copyrighted binaries.
