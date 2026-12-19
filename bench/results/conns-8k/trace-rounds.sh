#!/usr/bin/env bash
# trace-rounds.sh <out-dir> <conns> <rounds> <variant>...: trace.sh for every variant in
# turn, <rounds> times. A variant is name=binary=port[=ENV=VALUE...].
set -u
out=$1 conns=$2 rounds=$3; shift 3
here=$(dirname "$0")
for r in $(seq "$rounds"); do
    for v in "$@"; do
        IFS='=' read -r name bin port rest <<< "$v"
        envs=(); [ -n "$rest" ] && envs=("$rest")
        "$here/trace.sh" "$name-r$r" "$bin" "$port" "$conns" "$out" "${envs[@]}" | sed -n '1,2p;/quiet  /p;/^  stall/p;/^  neighbour/p'
    done
done
python3 "$here/aggregate.py" "$out" | tee "$out/summary.md"
