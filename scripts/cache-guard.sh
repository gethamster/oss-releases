#!/bin/sh
# Run a cargo command over persistent Dagger cache volumes without ever reusing
# stale first-party output.
#
#   cache-guard.sh --lock FILE [--wait SECONDS] [--bound DIR GIB]... [--fresh FILE]... -- COMMAND...
#
# Holding an exclusive lock on FILE (on a cache volume, so every build that
# mounts it shares the lock), it
#   1. empties each bounded DIR that holds more than GIB GiB;
#   2. stamps every file of the working directory (the source) with the current
#      time, so it is newer than every output a previous holder left in the cache.
#      Dagger gives Git checkouts a 1970 mtime, and cargo decides whether a
#      workspace crate changed by mtime: without this, a cached crate looks fresh
#      and the previous commit's binary ships. Registry and Git dependencies are
#      still reused: cargo keys them by version and checksum, not mtime;
#   3. runs COMMAND;
#   4. fails unless each --fresh FILE was written by this run.
# With --wait, gives up (exit 75) when the lock is not free in time.
set -eu
lock= wait= bounds= fresh=
while [ $# -gt 0 ]; do
    case $1 in
        --lock) lock=$2; shift 2 ;;
        --wait) wait=$2; shift 2 ;;
        --bound) bounds="$bounds $2:$3"; shift 3 ;;
        --fresh) fresh="$fresh $2"; shift 2 ;;
        --) shift; break ;;
        *) echo "cache-guard: unknown argument $1" >&2; exit 64 ;;
    esac
done
[ -n "$lock" ] && [ $# -gt 0 ] || { echo "cache-guard: --lock and a command are required" >&2; exit 64; }
mkdir -p "$(dirname "$lock")"
exec 9>"$lock"
if [ -n "$wait" ]; then
    flock -w "$wait" 9 || { echo "cache-guard: $lock stayed busy for $wait s" >&2; exit 75; }
else
    flock 9
fi
for bound in $bounds; do
    dir=${bound%:*} gib=${bound##*:}
    mkdir -p "$dir"
    used=$(du -sk "$dir" | cut -f1)
    if [ "$used" -gt $((gib * 1024 * 1024)) ]; then
        echo "cache-guard: $dir holds $((used / 1024 / 1024)) GiB, over $gib GiB; emptying it" >&2
        find "$dir" -mindepth 1 -maxdepth 1 ! -path "$lock" -exec rm -rf {} +
    fi
done
stamp=$(mktemp)
find . -exec touch -c -h {} +
"$@"
for file in $fresh; do
    if [ -z "$(find "$file" -newer "$stamp" 2>/dev/null)" ]; then
        echo "cache-guard: $file was not rebuilt from this source; refusing a stale artifact" >&2
        exit 1
    fi
done
rm -f "$stamp"
