#!/bin/sh
# Shows why cargo builds over a persistent target need scripts/cache-guard.sh.
# Run it in the recipe's toolchain image, from the repository root:
#   docker run --rm -v "$PWD/scripts:/scripts:ro" rust:1.98.0-bookworm sh /scripts/cache-guard-test.sh
set -eu
guard=$(dirname "$0")/cache-guard.sh
work=$(mktemp -d)
export CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0
cargo new -q "$work/source" && cd "$work/source"

commit() {  # Write a commit's source the way a Dagger Git checkout does: mtime 1970.
    echo "fn main() { println!(\"$1\"); }" > src/main.rs
    find . -exec touch -h -d @1 {} +
}
built() { "$CARGO_TARGET_DIR/debug/$(basename "$PWD")"; }

commit one && cargo build -q
commit two && cargo build -q
[ "$(built)" = one ] || { echo "FAIL: expected unguarded cargo to reuse the stale binary"; exit 1; }
echo "unguarded: commit two shipped commit one's binary"

guard() { sh "$guard" --lock "$work/lock" --bound "$CARGO_TARGET_DIR" 1 "$@"; }
binary=$CARGO_TARGET_DIR/debug/$(basename "$PWD")
commit three && guard --fresh "$binary" -- cargo build -q
[ "$(built)" = three ] || { echo "FAIL: guarded build shipped $(built)"; exit 1; }
echo "guarded: commit three built from its own source"

# A command that leaves the old binary in place is refused, not shipped.
if guard --fresh "$binary" -- true 2>/dev/null; then echo "FAIL: stale binary accepted"; exit 1; fi
echo "guarded: an artifact not rebuilt by this run is refused"

# Over its bound, the target is emptied before the build.
guard --bound "$CARGO_TARGET_DIR" 0 -- sh -c "[ ! -e '$binary' ]"
echo "guarded: a target over its bound is emptied first"
echo PASS
