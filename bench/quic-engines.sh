#!/bin/bash
# Which QUIC engine is giong-quic's default: quinn-proto or Gióng's own, on two machines.
#
#   bash bench/quic-engines.sh build       checkouts and release builds, on br-1 (copies to br-2)
#   bash bench/quic-engines.sh PART        lan, connect, beside, loss, h3, idle or soak
#   bash bench/quic-engines.sh summary
#
# br-1 ($S) serves, br-2 ($L) asks; both are set up by setup.sh, boot7.sh and tune.sh of the
# scripts-1.5 directory, whose env.sh this script reads. R15_LOCAL=1: one machine plays both.
#
# Servers (SERVERS):
#   quinn     quinn on Tokio, one endpoint: a current-thread runtime for one worker, the
#             multi-thread one otherwise
#   quinn-n   the same, an endpoint and a current-thread runtime per worker (SO_REUSEPORT)
#   old       giong-quic of OLD, before the change to how it sends on a full interface (#1232)
#   api       giong-quic of NEW on quinn-proto
#   native    giong-quic of NEW on Gióng's engine
#   api-nopin, native-nopin   the same without workers pinned to a CPU
# All of them hand their answers over as `Bytes` and run on as many CPUs as they have workers
# (SERVER_CPUS). Another one goes first in each round. GIONG_DRIVER=epoll runs giong's on epoll.
#
# Parts:
#   lan       100-byte answers on 8 connections a worker, 16 MiB ones on 4 a worker, 64 MiB
#             ones on a single connection, 1 KiB ones on 256 connections, 16 MiB uploads
#   connect   a full handshake and one small answer on each connection, again and again
#   beside    small answers while 24 downloads fill the interface: at its own speed with the
#             queue the system gave it, and limited to 1 Gbit/s
#   loss      downloads over 20 and 100 ms with packets lost or reordered one by one (netem)
#   h3        HTTP/3 requests against the `h3` crate on quinn (scripts-1.5/h3.sh)
#   idle      memory of silent HTTP/3 connections (bench/h3-idle.sh)
#   soak      three hours (SOAK_SECS) of 1 MiB answers on 32 connections that stay, over the
#             network, from the native engine; its memory every minute
#
# The client gives every connection a socket with a port of its own, up to 64, the same ones for
# every server of a round: which worker and which queue of the NIC a connection gets follows
# from its port. A row is marked when br-2 was close to its limit.
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPTS=$here/results/bare-metal-epyc-4345p/linux-7.0/scripts-1.5
. "$SCRIPTS/env.sh"
OUT=${OUT:-$R15/out/engines}
mkdir -p "$OUT"
ROUNDS=${ROUNDS:-5} SECS=${SECS:-6} WARMUP=${WARMUP:-2} WORKERS=${WORKERS:-1 4 8}
SERVERS=${SERVERS:-quinn quinn-n old api native} THREADS=${THREADS:-16}
NEW=${NEW:-main} OLD=${OLD:-56d46ea7f14a60bc1750b9dde3021d77424bc4ec}
PORT=4433
HEAD=part,case,round,order,server,workers,req_s,gbit_s,p50_us,p99_us,p999_us,max_us,srv_cpu_pct,host_cpu_pct,srv_us_per_req,srv_ns_per_kib,cli_cpu_pct,errors,unfinished,beside_gbit_s,cli_lost_packets,br1_rcv_drops,br1_snd_drops,br2_rcv_drops,br2_snd_drops

server_cmd() { # server workers
  case $1 in
    quinn) echo "$BIN_DIR/qe-server-quinn --threads $2" ;;
    quinn-n) echo "$BIN_DIR/qe-server-quinn --endpoints 1 --threads $2" ;;
    old) echo "$BIN_DIR/qe-old --chunk 1 --workers $2" ;;
    api) echo "env GIONG_QUIC_ENGINE=quinn $BIN_DIR/qe-new --chunk 1 --workers $2" ;;
    native) echo "env GIONG_QUIC_ENGINE=native $BIN_DIR/qe-new --chunk 1 --workers $2" ;;
    api-nopin) echo "env GIONG_QUIC_ENGINE=quinn $BIN_DIR/qe-new --chunk 1 --pin 0 --workers $2" ;;
    native-nopin) echo "env GIONG_QUIC_ENGINE=native $BIN_DIR/qe-new --chunk 1 --pin 0 --workers $2" ;;
  esac
}

# Datagrams the kernel dropped so far: receive and send buffers, br-1 then br-2.
drops() {
  local cmd="nstat -asz UdpRcvbufErrors UdpSndbufErrors | awk '/^Udp/ { printf \"%s \", \$2 }'"
  echo "$(bash -c "$cmd") $(on_l "$cmd")"
}
port_taken() { [ -n "$(ss -Hlun "sport = :$PORT")" ]; }

# one FILE PART CASE ROUND ORDER SERVER WORKERS CLIENT-ARGS...: a fresh server, one client.
# BESIDE, if set, holds the arguments of a second client that runs all the while.
one() {
  local csv=$1 part=$2 case=$3 round=$4 order=$5 s=$6 w=$7 pid client beside='' t0 t1 a b h0 h1 before after i
  shift 7
  # A server that is still there would take some of the next one's connections.
  for i in $(seq 50); do port_taken || break; sleep 0.1; done
  port_taken && { log "UDP port $PORT is taken: $(ss -Hlunp "sport = :$PORT")"; exit 2; }
  before=$(drops)
  # shellcheck disable=SC2046
  taskset -c "${SERVER_CPUS:-0-$((w - 1))}" $(server_cmd "$s" "$w") --addr "0.0.0.0:$PORT" >>"$OUT/server.log" 2>&1 &
  pid=$!
  sleep 1
  kill -0 "$pid" 2>/dev/null || { log "$s with $w workers did not start (see $OUT/server.log)"; exit 2; }
  : >"$OUT/beside.line"
  if [ -n "${BESIDE:-}" ]; then
    on_l "/root/qe-client --addr $S:$PORT --port $((20300 + 600 * round)) --threads $THREADS --warmup 1 --secs $((SECS + WARMUP + 2)) $BESIDE" >"$OUT/beside.line" 2>>"$OUT/client.err" &
    beside=$!
    sleep 1.5
  fi
  on_l "timeout $((SECS + WARMUP + 60)) /root/qe-client --addr $S:$PORT --port $((20000 + 600 * round)) --warmup $WARMUP --secs $SECS $*" >"$OUT/line" 2>>"$OUT/client.err" &
  client=$!
  # The server's CPU time in the middle of what the client measures.
  sleep "$((WARMUP + 1))"
  t0=$(ticks "$pid") h0=$(cpu_busy all) a=$(date +%s%N)
  sleep "$((SECS - 2))"
  t1=$(ticks "$pid") h1=$(cpu_busy all) b=$(date +%s%N)
  wait "$client" || echo "failed=1" >"$OUT/line"
  if [ -n "$beside" ]; then
    wait "$beside" && grep -q gbit_s "$OUT/beside.line" || echo "failed=1" >"$OUT/line"
  fi
  kill "$pid" 2>/dev/null; sleep 0.3; kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
  after=$(drops)
  echo "$part $case r$round $s x$w: $(cat "$OUT/line") ${BESIDE:+| beside: $(cat "$OUT/beside.line")}" >>"$OUT/lines.txt"
  python3 - "$part,$case,$round,$order,$s,$w" "$OUT/line" "$OUT/beside.line" $((t1 - t0)) $((${h1% *} - ${h0% *})) "$HZ" $((b - a)) "$before" "$after" >>"$csv" <<'PY'
import sys
head, line, beside, ticks, busy, hz, ns, before, after = sys.argv[1:]
read = lambda f: dict(p.split("=", 1) for p in open(f).read().split() if "=" in p)
d, load = read(line), read(beside)
cores = lambda jiffies: int(jiffies) / int(hz) / (int(ns) / 1e9)
cpu, rate, down = cores(ticks), float(d.get("req_s", 0)), float(load.get("gbit_s", 0))
gbit = float(d.get("gbit_s", 0)) + down
# Without a request that ended there is no latency.
ms = [d.get(k, "") if rate else "" for k in ("p50_us", "p99_us", "p999_us", "max_us")]
drops = [str(int(y) - int(x)) for x, y in zip(before.split(), after.split())]
print(",".join([head, d.get("req_s", ""), d.get("gbit_s", ""), *ms, f"{100 * cpu:.1f}", f"{100 * cores(busy):.1f}",
                f"{1e6 * cpu / rate:.3f}" if rate and not down else "", f"{1e9 * cpu / (gbit * 1e9 / 8 / 1024):.1f}" if gbit else "",
                d.get("cli_cpu_pct", ""), d.get("errors", ""), d.get("unfinished", ""), load.get("gbit_s", ""), d.get("cli_lost_packets", ""), *drops]))
PY
}

# each FILE PART CASE ROUND WORKERS CLIENT-ARGS...: every server once.
each() {
  local csv=$1 part=$2 case=$3 r=$4 w=$5 s all=() n k i
  shift 5
  for s in $SERVERS; do [ "$s$w" = quinn-n1 ] || all+=("$s"); done
  n=${#all[@]} k=$(((r - 1) % ${#all[@]}))
  for ((i = 0; i < n; i++)); do one "$csv" "$part" "$case" "$r" $((i + 1)) "${all[(i + k) % n]}" "$w" "$@"; done
}
csv() { [ -f "$OUT/$1.csv" ] || echo "$HEAD" >"$OUT/$1.csv"; echo "$OUT/$1.csv"; }

IF=$(iface_of "$S")
LIF=$(on_l "$(declare -f iface_of); iface_of $L")
clear_net() {
  [ -n "${R15_LOCAL:-}" ] && return
  tc qdisc del dev "$IF" root 2>/dev/null
  on_l "pkill -x qe-client; tc qdisc del dev $LIF root; tc qdisc del dev $LIF ingress; ip link del ifb9; ethtool -K $LIF gro on" >/dev/null 2>&1
}
# Interrupted or not: no server and no emulated path stays behind.
trap 'kill -9 $(jobs -p) 2>/dev/null; clear_net' EXIT
trap 'exit 130' INT TERM

case ${1:?part} in
build)
  mkdir -p "$BIN_DIR"
  co "$B/main" "$NEW" || exit 2
  # A checkout from before these options would ignore them and measure something else.
  grep -q '"port"' "$B/main/bench/quic/src/bin/client.rs" && grep -q '"endpoints"' "$B/main/bench/quic/src/bin/server-quinn.rs" ||
    { log "NEW=$NEW lacks this script's client and server"; exit 2; }
  [ -d "$B/old/.git" ] || git clone -q "$REPO" "$B/old"
  git -C "$B/old" checkout -q --detach -f "$OLD" && log "checkout $B/old = $(git -C "$B/old" rev-parse --short HEAD)"
  # The same test server on both.
  cp "$B/main/bench/quic/src/bin/server-giong-quic.rs" "$B/old/bench/quic/src/bin/"
  for d in main old; do
    (cd "$B/$d/bench/quic" && cargo build --release -q --bin server-giong-quic $([ "$d" = old ] || echo --bin server-quinn --bin client)) >>"$BLOG" 2>&1 ||
      { log "BUILD FAILED: $d bench/quic (see $BLOG)"; exit 2; }
    log "built $d bench/quic"
  done
  cp "$B/main/bench/quic/target/release/server-giong-quic" "$BIN_DIR/qe-new"
  cp "$B/old/bench/quic/target/release/server-giong-quic" "$BIN_DIR/qe-old"
  cp "$B/main/bench/quic/target/release/server-quinn" "$BIN_DIR/qe-server-quinn"
  cp "$B/main/bench/quic/target/release/client" "$BIN_DIR/qe-client"
  build "$B/main/bench/h3" "h3-server-giong h3-server-tokio h3-client h3-idle"
  for e in quinn native; do
    printf '#!/bin/sh\nGIONG_QUIC_ENGINE=%s exec %s/h3-server-giong "$@"\n' "$e" "$BIN_DIR" >"$BIN_DIR/h3-$e"
    chmod +x "$BIN_DIR/h3-$e"
  done
  to_l "$BIN_DIR/qe-client" "$BIN_DIR/h3-client"
  {
    echo "# $(date -u +%FT%TZ) $(uname -r), $(nproc) CPUs,$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-), $(rustc -V)"
    echo "# new $(git -C "$B/main" rev-parse HEAD), old $(git -C "$B/old" rev-parse HEAD)"
    echo "# br-1 $IF: $(ethtool -i "$IF" 2>/dev/null | head -2 | paste -sd' '), mtu $(cat "/sys/class/net/$IF/mtu"), $(tc qdisc show dev "$IF" | sort | uniq -c | sort -rn | head -3 | paste -sd';')"
    echo "# br-2 $LIF: $(on_l 'uname -r')"
  } | tee "$OUT/env.txt"
  ;;
lan)
  f=$(csv lan)
  clear_net
  for r in $(seq "$ROUNDS"); do
    for w in $WORKERS; do
      SERVERS="$SERVERS$([ "$w" = 1 ] && echo " api-nopin native-nopin")" \
        each "$f" lan small "$r" "$w" --threads "$THREADS" --conns $((8 * w)) --streams 16 --size 100
      each "$f" lan bulk "$r" "$w" --threads "$THREADS" --conns $((4 * w)) --streams 1 --size 16777216
      [ "$w" = 1 ] && each "$f" lan bulk-1conn "$r" "$w" --threads 4 --conns 1 --streams 1 --size 67108864
      each "$f" lan many "$r" "$w" --threads "$THREADS" --conns 256 --streams 4 --size 1024
      each "$f" lan upload "$r" "$w" --threads "$THREADS" --conns $((4 * w)) --streams 1 --size 8 --up 16777216
    done
    log "lan round $r/$ROUNDS"
  done
  ;;
connect)
  f=$(csv connect)
  clear_net
  for r in $(seq "$ROUNDS"); do
    for w in ${CONNECT_WORKERS:-1 2 4}; do each "$f" connect full "$r" "$w" --threads "$THREADS" --conns $((32 * w)) --streams 1 --connect 1 --size 100; done
    log "connect round $r/$ROUNDS"
  done
  ;;
beside)
  f=$(csv beside)
  for rate in ${RATES:-line 1gbit}; do
    clear_net
    [ "$rate" = line ] || [ -n "${R15_LOCAL:-}" ] || tc qdisc add dev "$IF" root tbf rate "$rate" burst 128kb latency 100ms
    for r in $(seq "$ROUNDS"); do
      for w in ${BESIDE_WORKERS:-4 8}; do
        BESIDE="--conns 24 --streams 1 --size 16777216" each "$f" beside "$rate" "$r" "$w" --threads 4 --conns $((4 * w)) --streams 1 --size 100
      done
      log "beside $rate round $r/$ROUNDS"
    done
  done
  ;;
loss)
  [ -z "${R15_LOCAL:-}" ] || { echo "loss needs two machines" >&2; exit 2; }
  f=$(csv loss)
  # Delay where the packets leave; loss and reordering where they come in, before they are put
  # together, so that each packet has its own fate and not each 64 KB of a send.
  for rtt in ${RTTS:-20 100}; do
    for p in ${LOSSES:-0 0.1 1 3 10 reorder}; do
      clear_net
      how="loss $p%"; [ "$p" = reorder ] && how="delay 1ms reorder 99%"
      tc qdisc add dev "$IF" root netem delay "$((rtt / 2))ms" limit 1000000
      on_l "set -e; modprobe ifb; ethtool -K $LIF gro off; tc qdisc add dev $LIF root netem delay $((rtt / 2))ms limit 1000000
        ip link add ifb9 type ifb; ip link set ifb9 up; tc qdisc add dev ifb9 root netem $how limit 1000000
        tc qdisc add dev $LIF handle ffff: ingress
        tc filter add dev $LIF parent ffff: protocol ip u32 match ip sport $PORT 0xffff action mirred egress redirect dev ifb9" || { log "loss $p: no netem on br-2"; continue; }
      for r in $(seq "${LOSS_ROUNDS:-3}"); do
        SERVERS=${LOSS_SERVERS:-quinn api native} WARMUP=5 SECS=${LOSS_SECS:-20} \
          each "$f" loss "$rtt ms $p" "$r" 1 --threads 16 --conns 16 --streams 1 --size 4194304
      done
      log "loss: $rtt ms, $p"
    done
  done
  ;;
h3)
  clear_net
  SERVERS="tokio=$BIN_DIR/h3-server-tokio api=$BIN_DIR/h3-quinn native=$BIN_DIR/h3-native" WORKERS=$WORKERS OUT=$OUT/h3 \
    bash "$SCRIPTS/h3.sh" "$ROUNDS" "$SECS"
  ;;
idle)
  N=${N:-10000} ROUNDS=${IDLE_ROUNDS:-3} ENGINES="quinn native tokio" bash "$here/h3-idle.sh" "main=$BIN_DIR" | tee "$OUT/idle.csv"
  [ "${PIPESTATUS[0]}" = 0 ] || { log "idle FAILED"; exit 1; } ;;
soak)
  clear_net
  secs=${SOAK_SECS:-10800} w=8
  # shellcheck disable=SC2046
  taskset -c 0-7 $(server_cmd "${SOAK_SERVER:-native}" "$w") --addr "0.0.0.0:$PORT" >>"$OUT/server.log" 2>&1 &
  pid=$!
  sleep 1
  on_l "/root/qe-client --addr $S:$PORT --port 20000 --threads $THREADS --conns 32 --streams 4 --size 1048576 --warmup 5 --secs $secs" >"$OUT/soak-line.txt" 2>>"$OUT/client.err" &
  client=$!
  echo "seconds,rss_anon_kb,descriptors,threads" >"$OUT/soak.csv"
  start=$SECONDS
  while kill -0 "$client" 2>/dev/null; do
    echo "$((SECONDS - start)),$(awk '/^RssAnon/ { print $2 }' "/proc/$pid/status"),$(ls "/proc/$pid/fd" | wc -l),$(ls "/proc/$pid/task" | wc -l)" >>"$OUT/soak.csv"
    sleep "${SOAK_STEP:-60}"
  done
  wait "$client"; log "soak: client exit $?, $(cat "$OUT/soak-line.txt")"
  ;;
summary) ;;
*) echo "no part $1" >&2; exit 2 ;;
esac
python3 - "$OUT" "$(on_l nproc)" "$THREADS" <<'PY' | tee "$OUT/summary.txt"
import csv, glob, statistics as st, sys
KEYS = ["req_s", "gbit_s", "beside_gbit_s", "p50_us", "p99_us", "p999_us", "max_us", "srv_cpu_pct", "host_cpu_pct",
        "srv_us_per_req", "srv_ns_per_kib", "cli_cpu_pct", "br1_rcv_drops", "br2_rcv_drops"]
CLIENT_LIMIT = 85.0 * min(int(sys.argv[2]), int(sys.argv[3]))  # of its threads and br-2's CPUs
print("median (lowest-highest) of the rounds")
for f in sorted(glob.glob(sys.argv[1] + "/*.csv")):
    rows = list(csv.DictReader(open(f)))
    if not rows or "part" not in rows[0]:
        continue
    keys = [k for k in KEYS if any(r[k] for r in rows)]
    num = lambda x: f"{x:.0f}" if x >= 1000 else f"{x:.4g}"
    table = [["case", "workers", "server", *keys, "runs", "errors", "failed", ""]]
    for c, w, s in dict.fromkeys((r["case"], r["workers"], r["server"]) for r in sorted(rows, key=lambda r: (r["case"], int(r["workers"])))):
        rs = [r for r in rows if (r["case"], r["workers"], r["server"]) == (c, w, s)]
        line = [c, w, s]
        for k in keys:
            v = [float(r[k]) for r in rs if r[k]]
            line.append(f"{num(st.median(v))} ({num(min(v))}-{num(max(v))})" if v else "-")
        client = [float(r["cli_cpu_pct"]) for r in rs if r["cli_cpu_pct"]]
        line += [str(len(rs)), str(sum(int(r["errors"] or 0) for r in rs)), str(sum(not r["req_s"] for r in rs)),
                 "client at its limit" if client and st.median(client) > CLIENT_LIMIT else ""]
        table.append(line)
    print()
    wide = [max(len(l[i]) for l in table) for i in range(len(table[0]))]
    for l in table:
        print("  ".join(x.ljust(n) if i < 3 else x.rjust(n) for i, (x, n) in enumerate(zip(l, wide))).rstrip())
PY
