#!/usr/bin/env bash
# Memory and idle CPU of the `giong dev` runner, per giong binary, in a
# project made by `giong new api --no-git` (with LISTEN set in .env).
#
#   runner.sh <project-dir> <rounds> NAME=PATH [NAME=PATH...]
#
# Per binary and round: start `giong dev --background`, wait 5 s, read the
# runner's /proc/<pid>/smaps_rollup (Rss, Pss, Private_Dirty = its own heap
# and stacks), its CPU time over 30 s idle (the watcher's scan every 250 ms),
# then save src/lib.rs, wait for the new build to serve, read the memory
# again (after a rebuild: cargo's JSON parsed, a new service started), stop.
set -euo pipefail
dir=$1 rounds=$2; shift 2
cd "$dir"
tck=$(getconf CLK_TCK)
for r in $(seq 1 "$rounds"); do
    for b in "$@"; do
        name=${b%%=*} path=${b#*=}
        "$path" dev --background > /dev/null
        pid=$(python3 -c 'import json; print(json.load(open(".giong/dev.json"))["pid"])')
        sleep 5
        mem() { awk '/^(Rss|Pss|Private_Dirty):/{printf "%s=%s ", $1, $2}' "/proc/$pid/smaps_rollup"; }
        m1=$(mem)
        cpu0=$(awk '{print $14+$15}' "/proc/$pid/stat")
        sleep 30
        cpu1=$(awk '{print $14+$15}' "/proc/$pid/stat")
        restarts0=$(python3 -c 'import json; print(json.load(open(".giong/dev.json")).get("restarts", 0))')
        touch src/lib.rs
        for _ in $(seq 120); do
            sleep 0.5
            n=$(python3 -c 'import json; d=json.load(open(".giong/dev.json")); print(d.get("restarts", 0), d.get("starting"))')
            [ "$n" = "$((restarts0 + 1)) False" ] && break
        done
        sleep 2
        m2=$(mem)
        "$path" dev stop > /dev/null
        echo "$r $name idle[$m1] cpu_30s_ms=$(( (cpu1 - cpu0) * 1000 / tck )) after_rebuild[$m2]"
        sleep 1
    done
done
