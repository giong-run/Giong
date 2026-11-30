#!/usr/bin/env bash
# A PostgreSQL 16 cluster for the durable benchmarks, with the server's
# default durability (fsync on, synchronous_commit on, full_page_writes on).
# Every system under test (giong-durable, DBOS, the Restate service's database
# step) uses this one cluster. Usage: pg.sh start|stop  (PGDIR, PGPORT)
set -euo pipefail
PGDIR=${PGDIR:-/home/user/pgdurable}
PGPORT=${PGPORT:-5433}
BIN=${GIONG_PG_BIN:-$(ls -d /usr/lib/postgresql/*/bin | sort -V | tail -1)}
as_pg() { if [ "$(id -u)" = 0 ]; then runuser -u postgres -- "$@"; else "$@"; fi; }
case "${1:-start}" in
start)
  if [ ! -f "$PGDIR/PG_VERSION" ]; then
    mkdir -p "$PGDIR"; [ "$(id -u)" = 0 ] && chown postgres:postgres "$PGDIR"
    as_pg "$BIN/initdb" -D "$PGDIR" -U postgres --auth=trust -E UTF8 --locale=C.UTF-8 >/dev/null
    cat >> "$PGDIR/postgresql.conf" <<CONF
port = $PGPORT
listen_addresses = '127.0.0.1'
unix_socket_directories = '/tmp'
max_connections = 400
shared_buffers = 512MB
CONF
  fi
  # Already running: nothing to do.
  as_pg "$BIN/pg_ctl" -D "$PGDIR" status >/dev/null 2>&1 ||
    as_pg "$BIN/pg_ctl" -D "$PGDIR" -l "$PGDIR/log" -w start >/dev/null
  psql -h 127.0.0.1 -p "$PGPORT" -U postgres -tAc "SELECT 'postgres ' || version()" | cut -c1-40
  ;;
stop) as_pg "$BIN/pg_ctl" -D "$PGDIR" -m fast -w stop >/dev/null ;;
esac
