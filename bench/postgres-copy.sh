#!/usr/bin/env bash
# PostgreSQL COPY benchmark: giong-postgres's copy_in/copy_out against
# Bun.SQL's COPY streams (Bun 1.4.4), batched INSERT, and psql's \copy
# (libpq) as a reference; plus client CPU per statement, giong against Bun.
#
#   bench/postgres-copy.sh [rounds]
#
# Method
#   * A throwaway cluster (initdb, fsync off, synchronous_commit off) on
#     SERVER_CPUS; every client on CLIENT_CPU, one connection.
#   * Data: a text-format file of MIB MiB (1000 by default, Bun's reported
#     size), rows `id, name, email, score, created` of about 75 bytes, made
#     once in DATA_DIR. Table `copy_bench` has those five columns and no
#     index.
#   * copy-in: TRUNCATE, then the file streamed into COPY copy_bench FROM
#     STDIN (giong: giong::fs reads of 256 KiB into CopyIn::send; Bun:
#     Bun.file().stream().pipeTo(sql`COPY ...`.writable()), as in Bun's
#     announcement; psql: \copy from the file).
#   * copy-out: COPY copy_bench TO STDOUT of the full table, bytes counted
#     and thrown away.
#   * insert: the file's first INSERT_ROWS rows, multi-row INSERT of
#     INSERT_PER rows (5 parameters each), INSERT_TASKS statements in flight
#     on the connection (giong pipelines; Bun queues on its one connection).
#   * query: QUERY_COUNT statements (point SELECT by key, a 100-row SELECT,
#     a one-row INSERT), 64 at a time; the client's CPU time per statement.
#   * Each line: wall time, MiB/s or statements/s, the client's CPU seconds
#     (user + system, its own count), its peak RSS (VmHWM), and the server
#     cores' busy seconds from /proc/stat.
#
# Requires: PostgreSQL server binaries, cargo, bun, python3.
# Results: bench/results/postgres-copy/ (raw.csv, summary.txt, machine.txt).
set -euo pipefail
cd "$(dirname "$0")"

ROUNDS=${1:-3}
MIB=${MIB:-1000}
CLIENT_CPU=${CLIENT_CPU:-3}
SERVER_CPUS=${SERVER_CPUS:-0,1,2}
INSERT_ROWS=${INSERT_ROWS:-1000000}
INSERT_PER=${INSERT_PER:-1000}
INSERT_TASKS=${INSERT_TASKS:-4}
QUERY_COUNT=${QUERY_COUNT:-200000}
TESTS=${TESTS:-copy-in copy-out insert query}
CLIENTS=${CLIENTS:-giong bun psql}
DATA_DIR=${DATA_DIR:-/var/tmp/giong-copy-bench}
OUT=${OUT:-results/postgres-copy}
mkdir -p "$OUT" "$DATA_DIR"
CSV="$OUT/raw.csv"
CLK_TCK=$(getconf CLK_TCK)

BIN=${PG_BIN:-$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)}
[ -x "$BIN/initdb" ] || { echo "no PostgreSQL binaries; set PG_BIN" >&2; exit 2; }

echo "building..." >&2
(cd postgres-copy && cargo build --release -q)
GIONG=postgres-copy/target/release/bench-postgres-copy

DATA="$DATA_DIR/rows-$MIB.tsv"
if [ ! -s "$DATA" ]; then
  echo "writing $MIB MiB of rows to $DATA..." >&2
  python3 - "$DATA" "$MIB" <<'PY'
import sys
path, mib = sys.argv[1], int(sys.argv[2])
limit = mib * 1024 * 1024
with open(path, "w") as f:
    size, i, lines = 0, 0, []
    while size < limit:
        i += 1
        line = f"{i}\tuser {i}\tuser{i}@example.com\t{(i * 7919) % 100000 / 100}\t2026-12-02 {i % 24:02}:{i % 60:02}:{(i * 7) % 60:02}+00\n"
        size += len(line)
        lines.append(line)
        if len(lines) == 100000:
            f.write("".join(lines)); lines = []
    f.write("".join(lines))
PY
fi
BYTES=$(stat -c %s "$DATA")

TMP=$(mktemp -d)
AS=()
if [ "$(id -u)" = 0 ]; then
  chown postgres "$TMP"
  AS=(runuser -u postgres --)
fi
cleanup() {
  if [ -n "${PG_PID:-}" ]; then
    kill "$PG_PID" 2>/dev/null || true
    wait "$PG_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT
PORT=55433
"${AS[@]}" "$BIN/initdb" -D "$TMP/data" -U postgres -A trust -E UTF8 --locale=C --no-sync >/dev/null
cat >> "$TMP/data/postgresql.conf" <<CONF
listen_addresses = '127.0.0.1'
port = $PORT
unix_socket_directories = '$TMP'
fsync = off
synchronous_commit = off
shared_buffers = 256MB
max_wal_size = 8GB
max_connections = 100
CONF
taskset -c "$SERVER_CPUS" "${AS[@]}" "$BIN/postgres" -D "$TMP/data" >"$TMP/server.log" 2>&1 &
PG_PID=$!
for _ in $(seq 100); do "$BIN/pg_isready" -q -h 127.0.0.1 -p "$PORT" && break; sleep 0.1; done
PSQL=("$BIN/psql" -q -h 127.0.0.1 -p "$PORT" -U postgres -v ON_ERROR_STOP=1)
"${PSQL[@]}" -c "
  CREATE TABLE copy_bench (id bigint, name text, email text, score double precision, created timestamptz);
  CREATE TABLE bench_users (id bigint PRIMARY KEY, name text NOT NULL, email text NOT NULL, created_at timestamptz NOT NULL);
  INSERT INTO bench_users SELECT i, 'user ' || i, 'user' || i || '@example.com', now() - i * interval '1 minute' FROM generate_series(1, 10000) i;
  CREATE TABLE bench_inserts (id bigserial PRIMARY KEY, name text, email text);
  ANALYZE bench_users;" >/dev/null
URL="postgres://postgres@127.0.0.1:$PORT/postgres"

server_ticks() {
  awk -v cpus=",$SERVER_CPUS," '$1 ~ /^cpu[0-9]+$/ && index(cpus, "," substr($1, 4) ",") {
    busy += $2 + $3 + $4 + $7 + $8 } END { print busy }' /proc/stat
}

# run <client> <test> <round> <args...>: one measurement, one CSV line.
run() {
  local client=$1 test=$2 round=$3; shift 3
  local before after out
  before=$(server_ticks)
  case $client in
    giong) out=$(taskset -c "$CLIENT_CPU" "$GIONG" "$URL" "$@") ;;
    bun) out=$(taskset -c "$CLIENT_CPU" bun postgres-copy/bun.js "$URL" "$@") ;;
    psql)
      # \copy through libpq; time(1)-free: CPU and peak RSS from the shell's
      # view of the child (python wraps it for VmHWM-equivalent ru_maxrss).
      out=$(python3 - "$CLIENT_CPU" "$URL" "$DATA" "$test" <<'PY'
import os, resource, subprocess, sys, time
cpu, url, data, test = sys.argv[1:5]
cmd = {"copy-in": f"\\copy copy_bench from '{data}'", "copy-out": "\\copy copy_bench to '/dev/null'"}[test]
t0 = time.time()
subprocess.run(["taskset", "-c", cpu, "psql", "-q", url, "-v", "ON_ERROR_STOP=1", "-c", cmd], check=True)
secs = time.time() - t0
ru = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"secs={secs:.3f} bytes={os.path.getsize(data) if test == 'copy-in' else 0} rows=0 "
      f"cpu_s={ru.ru_utime + ru.ru_stime:.4f} rss_mib={ru.ru_maxrss / 1024:.1f}")
PY
) ;;
  esac
  after=$(server_ticks)
  get() { sed -n "s/.*$1=\([0-9.]*\).*/\1/p" <<<"$out"; }
  local srv
  srv=$(python3 -c "print(f'{($after - $before) / $CLK_TCK:.2f}')")
  echo "$client,$test,$round,$(get secs),$(get bytes),$(get rows),$(get cpu_s),$(get rss_mib),$srv" >> "$CSV"
  echo "  $client $test: $out srv_s=$srv" >&2
}

truncate_table() { "${PSQL[@]}" -c "TRUNCATE copy_bench; CHECKPOINT" >/dev/null; }

echo "client,test,round,secs,bytes,rows,cpu_s,rss_mib,srv_s" > "$CSV"
for round in $(seq 1 "$ROUNDS"); do
  for test in $TESTS; do
    for client in $CLIENTS; do
      case $test in
        copy-in)
          truncate_table
          run "$client" copy-in "$round" copy-in "$DATA" ;;
        copy-out)
          if [ "$("${PSQL[@]}" -tAc 'SELECT count(*) > 0 FROM copy_bench')" != t ]; then
            "${PSQL[@]}" -c "\\copy copy_bench from '$DATA'" >/dev/null
          fi
          run "$client" copy-out "$round" copy-out ;;
        insert)
          [ "$client" = psql ] && continue
          truncate_table
          run "$client" insert "$round" insert "$DATA" "$INSERT_ROWS" "$INSERT_PER" "$INSERT_TASKS" ;;
        query)
          [ "$client" = psql ] && continue
          for kind in point list insert; do
            run "$client" "query-$kind" "$round" query "$kind" "$QUERY_COUNT" 64
          done ;;
      esac
    done
  done
  echo "round $round/$ROUNDS done" >&2
done

python3 - "$CSV" "$ROUNDS" "$BYTES" <<'PY' | tee "$OUT/summary.txt"
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1])))
med = statistics.median
print(f"{sys.argv[2]} rounds; median (min-max) of the rounds; data file {int(sys.argv[3]) / 2**20:.0f} MiB")
print(f"{'test':<14}{'client':<7}{'wall s':>8}{'MiB/s':>18}{'rows/s or ops/s':>22}{'client cpu s':>14}{'peak RSS MiB':>14}{'server cpu s':>14}")
for test in sorted({r["test"] for r in rows}, key=lambda t: ["copy-in", "copy-out", "insert"].index(t) if t in ["copy-in", "copy-out", "insert"] else 9):
    for client in ("giong", "bun", "psql"):
        sel = [r for r in rows if r["test"] == test and r["client"] == client]
        if not sel: continue
        secs = [float(r["secs"]) for r in sel]
        mibs = [float(r["bytes"]) / 2**20 / float(r["secs"]) for r in sel if r["bytes"] not in ("", "0")]
        rps = [float(r["rows"]) / float(r["secs"]) for r in sel if r["rows"] not in ("", "0")]
        f = lambda xs, p=0: (f"{med(xs):.{p}f} ({min(xs):.{p}f}-{max(xs):.{p}f})" if xs else "-")
        print(f"{test:<14}{client:<7}{med(secs):8.2f}{f(mibs):>18}{f(rps):>22}"
              f"{med(float(r['cpu_s']) for r in sel):14.2f}{med(float(r['rss_mib']) for r in sel):14.1f}"
              f"{med(float(r['srv_s']) for r in sel):14.2f}")
    print()
q = [r for r in rows if r["test"].startswith("query-")]
if q:
    print("client CPU per statement (us), median of the rounds")
    for test in ("query-point", "query-list", "query-insert"):
        line = f"  {test[6:]:<8}"
        vals = {}
        for client in ("giong", "bun"):
            sel = [r for r in q if r["test"] == test and r["client"] == client]
            if sel:
                vals[client] = med(float(r["cpu_s"]) * 1e6 / float(r["rows"]) for r in sel)
                line += f"{client} {vals[client]:7.2f}   "
        if len(vals) == 2:
            line += f"giong/bun {vals['giong'] / vals['bun']:.2f}"
        print(line)
PY
{
  echo "date: $(date -u +%FT%TZ)"
  echo "kernel: $(uname -r)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-) x $(nproc)"
  echo "memory: $(free -g | awk '/Mem:/ {print $2}') GiB"
  echo "postgres: $("$BIN/postgres" --version)"
  echo "bun: $(bun --version)"
  echo "rustc: $(rustc --version)"
  echo "giong: $(git rev-parse --short HEAD) + working tree"
  echo "client cpu: $CLIENT_CPU, server cpus: $SERVER_CPUS"
} > "$OUT/machine.txt"
