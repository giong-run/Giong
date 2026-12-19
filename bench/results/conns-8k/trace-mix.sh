#!/usr/bin/env bash
# trace-mix.sh <out-dir> <rounds> <variant>...: trace.sh for every variant in turn, where
# each variant names its own connection count: name=binary=port=conns[=ENV=VALUE]. For
# series that alternate 100 and 8,000 connections, or builds and switches, in one go.
set -u
out=$1 rounds=$2; shift 2
here=$(dirname "$0")
for r in $(seq "$rounds"); do
    for v in "$@"; do
        IFS='=' read -r name bin port conns rest <<< "$v"
        envs=(); [ -n "$rest" ] && envs=("$rest")
        "$here/trace.sh" "$name-r$r" "$bin" "$port" "$conns" "$out" "${envs[@]}" | sed -n '1,2p;/quiet  /p;/one request alone/p'
    done
done
python3 "$here/aggregate.py" "$out" | tee "$out/summary.md"
