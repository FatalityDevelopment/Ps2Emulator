#!/usr/bin/env bash
# Compares interpreter performance of the working tree against a git ref.
#
# Usage: scripts/bench-ab.sh [--icount] [base-ref] [runs] [steps]
#   --icount  deterministic mode: host instructions per emulated EE
#             instruction, counted with valgrind (cachegrind). Immune to
#             machine noise and code-layout luck. Use this as the gate.
#   base-ref  commit to compare against (default: HEAD)
#   runs      timing mode: interleaved runs per build (default: 7)
#   steps     timing mode: instructions per run (default: 100000000)
#
# Timing mode interleaves runs (base, new, base, new, ...) and reports the
# best of each. Expect +-15% swings from code placement alone; confirm any
# apparent change with --icount.
set -euo pipefail

icount=false
if [[ ${1:-} == --icount ]]; then
    icount=true
    shift
fi
base_ref=${1:-HEAD}
runs=${2:-7}
steps=${3:-100000000}

root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'git -C "$root" worktree remove --force "$work/base" >/dev/null 2>&1; rm -rf "$work"' EXIT

git -C "$root" worktree add --quiet --detach "$work/base" "$base_ref"
cargo build --quiet --release -p ps2 --manifest-path "$work/base/Cargo.toml"
cargo build --quiet --release -p ps2 --manifest-path "$root/Cargo.toml"

base_bin="$work/base/target/release/ps2"
new_bin="$root/target/release/ps2"

if $icount; then
    # Host instructions for a run of $1 with $2 EE steps.
    refs() {
        valgrind --tool=cachegrind --cache-sim=no --cachegrind-out-file=/dev/null \
            "$1" bench --steps "$2" 2>&1 | awk '/I *refs/ {gsub(",", "", $4); print $4}'
    }
    # The difference between two run lengths cancels startup cost.
    per_instruction() {
        local short long
        short=$(refs "$1" 2000000)
        long=$(refs "$1" 4000000)
        echo "$short $long" | awk '{printf "%.2f", ($2 - $1) / 2000000}'
    }
    b=$(per_instruction "$base_bin")
    n=$(per_instruction "$new_bin")
    change=$(echo "$b $n" | awk '{printf "%+.2f", ($2 - $1) / $1 * 100}')
    echo "icount: $base_ref $b -> working tree $n host instr per EE instr (${change}%)"
    exit
fi

mips() { "$1" bench --steps "$steps" | grep -oE '[0-9.]+ MIPS' | cut -d' ' -f1; }

best_base=0 best_new=0
for _ in $(seq "$runs"); do
    b=$(mips "$base_bin"); n=$(mips "$new_bin")
    best_base=$(echo "$b $best_base" | awk '{print ($1 > $2) ? $1 : $2}')
    best_new=$(echo "$n $best_new" | awk '{print ($1 > $2) ? $1 : $2}')
done

change=$(echo "$best_base $best_new" | awk '{printf "%+.1f", ($2 - $1) / $1 * 100}')
echo "bench: $base_ref ${best_base} MIPS -> working tree ${best_new} MIPS (${change}%)"
