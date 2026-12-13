#!/bin/bash
# The whole series on a machine with four processors: every server takes its turn inside
# each scenario of each round, and the order of the servers moves by one from round to
# round (a fixed order shifts results by a few percent on a cloud VM).
#
#   run.sh [raw.csv] [rounds of the latency scenarios] [rounds of the closed loops]
#
# PROGRESS=<file> gets a line as each round ends.
#
# Needs MAIN_BIN (see one.sh), and bench/giong-http (`--features rescue`), bench/axum and
# bench/lab/loadgen built in release mode.
cd "$(dirname "$0")"
out=${1:-raw.csv}; lat_rounds=${2:-5}; closed_rounds=${3:-9}; progress=${PROGRESS:-/dev/null}
echo "scenario,server,rps,json_p50_us,json_p99_us,json_p999_us,json_max_us,errors,unfinished,cpu_us_per_req,round" > "$out"
# 1 request in 20 computes for about 1 ms; 1 in 1,000 for about 40 ms.
MIX='/json@19,/compute?n=27@1'; RARE='/json@999,/compute?n=35@1'
rotate() { local n=$1; shift; local a=("$@"); local k=$((n % ${#a[@]})); echo "${a[@]:k}" "${a[@]:0:k}"; }
row() { ./one.sh "$@" | sed "s/\$/,$r/" >> "$out"; }
LAT=(off on-1000 on-250 on-1000-now axum off-epoll on-1000-epoll on-250-epoll)
for r in $(seq "$lat_rounds"); do
  for s in $(rotate "$r" "${LAT[@]}"); do row mix-2w "$s" 2,3 0,1 2 128 8000 "$MIX" 8; done
  for s in $(rotate "$r" "${LAT[@]}"); do row mix-3w "$s" 1,2,3 0 1 192 12000 "$MIX" 8; done
  for s in $(rotate "$r" "${LAT[@]}"); do row rare-2w "$s" 2,3 0,1 2 128 8000 "$RARE" 8; done
  for s in $(rotate "$r" "${LAT[@]}"); do row rare-3w "$s" 1,2,3 0 1 192 12000 "$RARE" 8; done
  for s in $(rotate "$r" off on-1000 on-250 axum); do row plain-2w "$s" 2,3 0,1 2 128 8000 "/json" 5; done
  echo "latency round $r done $(date -u +%H:%M:%S)" >> "$progress"
done
CLOSED=(main off on-1000 main-epoll off-epoll on-1000-epoll)
for r in $(seq "$closed_rounds"); do
  for s in $(rotate "$r" "${CLOSED[@]}"); do row closed-1w "$s" 3 0,1,2 3 64 0 "/json" 5; done
  for s in $(rotate "$r" "${CLOSED[@]}" on-250); do row closed-2w "$s" 2,3 0,1 2 128 0 "/json" 5; done
  echo "closed round $r done $(date -u +%H:%M:%S)" >> "$progress"
done
echo done >> "$progress"
