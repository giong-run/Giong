#!/bin/sh
# Rolling deploys under load, with and without the connection hand-over.
# Writes bench/results/handoff/*.jsonl (client view) and stats-*.txt (each
# generation's hand-over counters). About 4 minutes on 4 vCPUs.
set -eu
cd "$(dirname "$0")"
cargo build --release
out=../results/handoff
mkdir -p "$out"
run() { # name, args...
    name=$1; shift
    for drv in io_uring epoll; do
        GIONG_DRIVER=$drv ./target/release/deploy "$@" 2>"$out/stats-$name-$drv.txt" |
            sed "s/^{/{\"driver\":\"$drv\",/" | tee -a "$out/$name.jsonl"
    done
}
rm -f "$out"/*.jsonl "$out"/stats-*.txt
# 1,000 keep-alive clients, 4,000 requests/s, a deploy every 4 s.
run tls-handoff --handoff --clients 1000 --rate 4000 --deploys 5 --interval 4 --warmup 4
run tls-listener-only --clients 1000 --rate 4000 --deploys 5 --interval 4 --warmup 4
run plain-handoff --plain --handoff --clients 1000 --rate 4000 --deploys 5 --interval 4 --warmup 4
run plain-listener-only --plain --clients 1000 --rate 4000 --deploys 5 --interval 4 --warmup 4
# 5,000 mostly idle TLS connections handed over at once: the cost per connection.
run tls-idle-5000 --handoff --clients 5000 --rate 500 --park-ms 200 --deploys 3 --interval 4 --warmup 10
