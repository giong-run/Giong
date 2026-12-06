#!/usr/bin/env bash
# One shared giong-postgres connection, from 1 to 64 tasks: two set-ups of
# the client side by side, on io_uring and on epoll.
#
#   BEFORE=<bench-postgres-copy binary> [AFTER=<binary>] \
#     [BEFORE_ENV="VAR=value ..."] [AFTER_ENV="VAR=value ..."] \
#     bench/postgres-tasks.sh [rounds]
#
# Each binary is bench/postgres-copy built against one giong checkout
# (`cargo build --release` in bench/postgres-copy of that checkout); AFTER
# defaults to BEFORE, to compare settings, such as
# AFTER_ENV=SPIN_BEFORE_PARK_US=20 (Builder::spin_before_park).
#
# Method
#   * A throwaway cluster (initdb, fsync off) on SERVER_CPUS, the table of
#     10 000 users of bench/postgres.sh; the client on CLIENT_CPU, one
#     connection over TCP on 127.0.0.1.
#   * For each round, driver (GIONG_DRIVER), statement (`point` one row by
#     key, `list` 100 rows, `insert` one row) and number of tasks, the two
#     set-ups run one after the other: COUNT statements (COUNT_FEW below 4
#     tasks), every column decoded.
#   * Each line of raw.csv: statements/s and the client's CPU time
#     (user + system) per statement.
#
# Requires: PostgreSQL server binaries, python3.
# Results: bench/results/postgres-tasks/ (raw.csv, summary.txt), or OUT.
set -euo pipefail
cd "$(dirname "$0")"

ROUNDS=${1:-3}
BEFORE=${BEFORE:?the bench-postgres-copy binary built from the old checkout}
AFTER=${AFTER:-$BEFORE}
BEFORE_ENV=${BEFORE_ENV:-}
AFTER_ENV=${AFTER_ENV:-}
CLIENT_CPU=${CLIENT_CPU:-3}
SERVER_CPUS=${SERVER_CPUS:-0,1,2}
TASKS=${TASKS:-1 2 4 8 16 64}
KINDS=${KINDS:-point list insert}
DRIVERS=${DRIVERS:-uring epoll}
COUNT=${COUNT:-60000}
COUNT_FEW=${COUNT_FEW:-20000}
OUT=${OUT:-results/postgres-tasks}
mkdir -p "$OUT"
CSV="$OUT/raw.csv"

BIN=${PG_BIN:-$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)}
[ -x "$BIN/initdb" ] || { echo "no PostgreSQL binaries; set PG_BIN" >&2; exit 2; }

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
PORT=55434
"${AS[@]}" "$BIN/initdb" -D "$TMP/data" -U postgres -A trust -E UTF8 --locale=C --no-sync >/dev/null
cat >> "$TMP/data/postgresql.conf" <<CONF
listen_addresses = '127.0.0.1'
port = $PORT
unix_socket_directories = '$TMP'
fsync = off
synchronous_commit = off
shared_buffers = 256MB
CONF
taskset -c "$SERVER_CPUS" "${AS[@]}" "$BIN/postgres" -D "$TMP/data" >"$TMP/server.log" 2>&1 &
PG_PID=$!
for _ in $(seq 100); do "$BIN/pg_isready" -q -h 127.0.0.1 -p "$PORT" && break; sleep 0.1; done
"$BIN/psql" -q -h 127.0.0.1 -p "$PORT" -U postgres -v ON_ERROR_STOP=1 -c "
  CREATE TABLE bench_users (id bigint PRIMARY KEY, name text NOT NULL, email text NOT NULL, created_at timestamptz NOT NULL);
  INSERT INTO bench_users SELECT i, 'user ' || i, 'user' || i || '@example.com', now() - i * interval '1 minute' FROM generate_series(1, 10000) i;
  CREATE TABLE bench_inserts (id bigserial PRIMARY KEY, name text, email text);
  ANALYZE bench_users;" >/dev/null
URL="postgres://postgres@127.0.0.1:$PORT/postgres"

echo "build,driver,kind,tasks,round,count,secs,cpu_s" > "$CSV"
for round in $(seq 1 "$ROUNDS"); do
  for driver in $DRIVERS; do
    for kind in $KINDS; do
      for tasks in $TASKS; do
        n=$COUNT
        [ "$tasks" -lt 4 ] && n=$COUNT_FEW
        for build in before after; do
          bin=$BEFORE
          envs=$BEFORE_ENV
          if [ "$build" = after ]; then bin=$AFTER; envs=$AFTER_ENV; fi
          # shellcheck disable=SC2086 # the settings split into words
          out=$(env $envs GIONG_DRIVER=$driver taskset -c "$CLIENT_CPU" "$bin" "$URL" query "$kind" "$n" "$tasks")
          secs=$(sed -n 's/.*secs=\([0-9.]*\).*/\1/p' <<<"$out")
          cpu=$(sed -n 's/.*cpu_s=\([0-9.]*\).*/\1/p' <<<"$out")
          echo "$build,$driver,$kind,$tasks,$round,$n,$secs,$cpu" >> "$CSV"
        done
      done
    done
  done
  echo "round $round/$ROUNDS done" >&2
done

python3 - "$CSV" "$ROUNDS" <<'PY' | tee "$OUT/summary.txt"
import csv, collections, statistics, sys
runs = collections.defaultdict(list)
for r in csv.DictReader(open(sys.argv[1])):
    key = (r["driver"], r["kind"], int(r["tasks"]), r["build"])
    n = int(r["count"])
    runs[key].append((n / float(r["secs"]), float(r["cpu_s"]) * 1e6 / n))
med = statistics.median
print(f"{sys.argv[2]} rounds; median (min-max) statements/s; client CPU us per statement (median)")
print(f"{'driver':<7}{'stmt':<7}{'tasks':>5}{'before':>24}{'after':>24}{'change':>9}{'cpu before':>12}{'cpu after':>11}")
for driver, kind, tasks in sorted({k[:3] for k in runs}, key=lambda k: (k[0] != "uring", ["point", "list", "insert"].index(k[1]), k[2])):
    b, a = runs[(driver, kind, tasks, "before")], runs[(driver, kind, tasks, "after")]
    ob, oa = [x[0] for x in b], [x[0] for x in a]
    f = lambda xs: f"{med(xs):.0f} ({min(xs):.0f}-{max(xs):.0f})"
    print(f"{driver:<7}{kind:<7}{tasks:>5}{f(ob):>24}{f(oa):>24}{(med(oa) / med(ob) - 1) * 100:>+8.1f}%"
          f"{med(x[1] for x in b):>12.2f}{med(x[1] for x in a):>11.2f}")
PY
