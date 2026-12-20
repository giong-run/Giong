#!/usr/bin/env bash
# What the epoll driver saves when it knows a socket is empty (accepts on a
# silent listener, and a PostgreSQL client that reads each answer into its
# own buffer), and when an operation knows its place among those waiting on
# its socket (receives into the caller's buffer, given up on a silent
# socket). Writes accept.csv, crowd.csv, postgres.csv and syscalls.csv
# beside this script.
#
#   run.sh <before tree> <after tree> [rounds] [seconds]
#
# Each tree: `cargo build --release` in bench/silent-socket and in
# bench/postgres-giong; bench/silent-socket-tokio is built in the after
# tree. Requires PostgreSQL server binaries (initdb, postgres, psql) and a
# C compiler. The client runs on BENCH_CPU (3), the server on SERVER_CPUS
# (0,1,2).
set -euo pipefail
before=$(cd "$1" && pwd)
after=$(cd "$2" && pwd)
rounds=${3:-5}
secs=${4:-5}
here=$(cd "$(dirname "$0")" && pwd)
cpu=${BENCH_CPU:-3}
server_cpus=${SERVER_CPUS:-0,1,2}
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    # One target directory for both trees would mix their binaries up.
    echo "unset CARGO_TARGET_DIR: each tree builds into its own" >&2
    exit 2
fi

# bin <tree> <crate> <binary>: built, and its path.
bin() {
    (cd "$1/bench/$2" && cargo build --release -q)
    echo "$1/bench/$2/target/release/$3"
}
silent_before=$(bin "$before" silent-socket bench-silent-socket)
silent_after=$(bin "$after" silent-socket bench-silent-socket)
silent_tokio=$(bin "$after" silent-socket-tokio bench-silent-socket-tokio)
pg_before=$(bin "$before" postgres-giong bench-postgres-giong)
pg_after=$(bin "$after" postgres-giong bench-postgres-giong)

# Accepts given up on a listener nobody connects to, each under a 5 ms
# timeout: ten waves of 20,000 tasks, and one wave of 200,000.
accept=$here/accept.csv
echo "build,waves,tasks,round,wave,rss_kib,seconds" >"$accept"
for round in $(seq "$rounds"); do
    for shape in "10 20000" "1 200000"; do
        set -- $shape
        builds=(before after tokio)
        [ $((round % 2)) = 0 ] && builds=(tokio after before)
        for build in "${builds[@]}"; do
            case $build in
                before) cmd=(env GIONG_DRIVER=epoll "$silent_before") ;;
                after) cmd=(env GIONG_DRIVER=epoll "$silent_after") ;;
                tokio) cmd=("$silent_tokio") ;;
            esac
            taskset -c "$cpu" "${cmd[@]}" accept "$1" "$2" |
                awk -F, -v p="$build,$1,$2,$round" 'NR > 1 { print p "," $0 }' >>"$accept"
        done
    done
done

# Receives into the caller's buffer (`read_from`) given up on a socket
# nothing is sent to, each under a 5 ms timeout: the same two shapes.
crowd=$here/crowd.csv
echo "build,waves,tasks,round,wave,rss_kib,seconds" >"$crowd"
for round in $(seq "$rounds"); do
    for shape in "10 20000" "1 200000"; do
        set -- $shape
        builds=(before after)
        [ $((round % 2)) = 0 ] && builds=(after before)
        for build in "${builds[@]}"; do
            silent=$silent_before
            [ "$build" = after ] && silent=$silent_after
            GIONG_DRIVER=epoll taskset -c "$cpu" "$silent" read_from "$1" "$2" |
                awk -F, -v p="$build,$1,$2,$round" 'NR > 1 { print p "," $0 }' >>"$crowd"
        done
    done
done

# A throwaway PostgreSQL cluster, as bench/postgres.sh makes it.
pgbin=${PG_BIN:-$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)}
[ -x "$pgbin/initdb" ] || { echo "no PostgreSQL binaries; set PG_BIN" >&2; exit 2; }
tmp=$(mktemp -d)
as=()
if [ "$(id -u)" = 0 ]; then
    chown postgres "$tmp"
    as=(runuser -u postgres --)
fi
cleanup() {
    if [ -n "${pg_pid:-}" ]; then
        kill "$pg_pid" 2>/dev/null || true
        wait "$pg_pid" 2>/dev/null || true
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT
port=55432
"${as[@]}" "$pgbin/initdb" -D "$tmp/data" -U postgres -A trust -E UTF8 --locale=C --no-sync >/dev/null
cat >>"$tmp/data/postgresql.conf" <<CONF
listen_addresses = '127.0.0.1'
port = $port
unix_socket_directories = '$tmp'
fsync = off
synchronous_commit = off
shared_buffers = 256MB
max_connections = 100
CONF
taskset -c "$server_cpus" "${as[@]}" "$pgbin/postgres" -D "$tmp/data" >"$tmp/server.log" 2>&1 &
pg_pid=$!
for _ in $(seq 100); do "$pgbin/pg_isready" -q -h 127.0.0.1 -p "$port" && break; sleep 0.1; done
"$pgbin/psql" -q -h 127.0.0.1 -p "$port" -U postgres -c "
  CREATE TABLE bench_users (id bigint PRIMARY KEY, name text NOT NULL, email text NOT NULL, created_at timestamptz NOT NULL);
  INSERT INTO bench_users SELECT i, 'user ' || i, 'user' || i || '@example.com', now() - i * interval '1 minute' FROM generate_series(1, 10000) i;
  ANALYZE bench_users;" >/dev/null
url="postgres://postgres@127.0.0.1:$port/postgres"
export POOL_SIZE=${POOL_SIZE:-4} GIONG_DRIVER=epoll
get() { sed -n "s/.*$1=\([0-9.]*\).*/\1/p" <<<"$2"; }
# mode and tasks: a pool of 4 connections with 1, 4 and 64 tasks, and one
# connection shared by 64 tasks.
shapes=("pool 1" "pool 4" "pool 64" "client 64")

# The receive, send and epoll_wait calls of 2 s (and 2 s of warm-up),
# counted by count.c at the client's own speed, and the statements a second
# it reached in those 2 s.
cc -O2 -shared -fPIC -o "$tmp/count.so" "$here/count.c"
syscalls=$here/syscalls.csv
echo "build,mode,tasks,ops,recv,recv_eagain,send,epoll_wait" >"$syscalls"
for shape in "${shapes[@]}"; do
    set -- $shape
    for build in before after; do
        client=$pg_before
        [ "$build" = after ] && client=$pg_after
        out=$(LD_PRELOAD=$tmp/count.so taskset -c "$cpu" "$client" "$url" point "$1" "$2" 2 2>&1)
        echo "$build,$1,$2,$(get ops "$out"),$(get recv "$out"),$(get recv_eagain "$out"),$(get send "$out"),$(get epoll_wait "$out")" >>"$syscalls"
    done
done

# Point reads by primary key, every column decoded.
postgres=$here/postgres.csv
echo "build,mode,tasks,round,ops,p50_us,p99_us,cpu" >"$postgres"
for round in $(seq "$rounds"); do
    for shape in "${shapes[@]}"; do
        set -- $shape
        builds=(before after)
        [ $((round % 2)) = 0 ] && builds=(after before)
        for build in "${builds[@]}"; do
            client=$pg_before
            [ "$build" = after ] && client=$pg_after
            out=$(taskset -c "$cpu" "$client" "$url" point "$1" "$2" "$secs")
            echo "$build,$1,$2,$round,$(get ops "$out"),$(get p50_us "$out"),$(get p99_us "$out"),$(get cpu "$out")" >>"$postgres"
        done
    done
done
