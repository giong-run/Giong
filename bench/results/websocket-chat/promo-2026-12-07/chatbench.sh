#!/bin/bash
# chatbench.sh SERVER USERS "RATES" SECS
cd /home/user/giong/bench/websocket
bin=target/release
s=$1; users=$2; rates=$3; secs=${4:-8}
port=$((9300 + RANDOM % 500)); addr=127.0.0.1:$port
case $s in
  giong) WORKERS=1 taskset -c 0 $bin/giong-ws $addr & ;;
  bun) taskset -c 0 bun bun-ws.js $port & ;;
  node) NODE_PATH=/tmp/nodews/node_modules taskset -c 0 /opt/node24/bin/node node-ws.js $port & ;;
esac
pid=$!
for _ in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
ulimit -n 65536
tck=$(getconf CLK_TCK)
for r in $rates; do
  c0=$(awk '{print $14+$15}' /proc/$pid/stat); t0=$(date +%s.%N)
  out=$(THREADS=3 taskset -c 1-3 $bin/loadgen chat $addr $users $r 64 $secs)
  c1=$(awk '{print $14+$15}' /proc/$pid/stat); t1=$(date +%s.%N)
  rss=$(awk '/VmRSS/ {print $2}' /proc/$pid/status)
  cpu=$(python3 -c "print(round(($c1-$c0)/$tck/($t1-$t0)*100))")
  echo "$s $out cpu% $cpu rss_kb $rss"
done
kill $pid; wait $pid 2>/dev/null
