#!/usr/bin/env bash
# Compares interpreter throughput of the working tree against a git ref.
#
# Usage: scripts/bench-ab.sh [base-ref] [runs] [steps]
#   base-ref  commit to compare against (default: HEAD)
#   runs      interleaved runs per build (default: 7)
#   steps     instructions per run (default: 100000000)
#
# Runs are interleaved (base, new, base, new, ...) so machine noise affects
# both builds equally, and the best run of each is reported.
set -euo pipefail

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

mips() { "$1" bench --steps "$steps" | grep -oE '[0-9.]+ MIPS' | cut -d' ' -f1; }

best_base=0 best_new=0
for _ in $(seq "$runs"); do
    b=$(mips "$base_bin"); n=$(mips "$new_bin")
    best_base=$(echo "$b $best_base" | awk '{print ($1 > $2) ? $1 : $2}')
    best_new=$(echo "$n $best_new" | awk '{print ($1 > $2) ? $1 : $2}')
done

change=$(echo "$best_base $best_new" | awk '{printf "%+.1f", ($2 - $1) / $1 * 100}')
echo "bench: $base_ref ${best_base} MIPS -> working tree ${best_new} MIPS (${change}%)"
