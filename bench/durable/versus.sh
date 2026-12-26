#!/usr/bin/env bash
# giong-durable against an older build of itself and against DBOS for Rust, on
# PostgreSQL, one JSON line per run appended to $OUT. Every round runs the
# systems in another order, so that what drifts on the machine does not fall
# on the same one each time. Needs: pg.sh started; the two built (run.sh).
# Env: BEFORE (the older durable-bench; left out if empty), BEFORE_JOURNALS (as
# "plain:tx"), ROUNDS (5), FROM (1; the round to begin with, for a comparison made
# in pieces), SECS (8), WARMUP (2), CONCS ("1 8 64"), NSTEPS ("0 5"), STEPS ("plain
# tx"), OURS ("pg file none"), BUILD, PORT (5433), PGDIR (pg.sh's).
# The journals on files go into directories of their own under $BUILD/data: older
# builds of durable-bench empty the one they are given.
set -uo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-5}; SECS=${SECS:-8}; WARMUP=${WARMUP:-2}; CONCS=${CONCS:-"1 8 64"}
NSTEPS=${NSTEPS:-"0 5"}; STEPS=${STEPS:-"plain tx"}; OURS=${OURS:-"pg file none"}
BEFORE=${BEFORE:-}; BEFORE_JOURNALS=${BEFORE_JOURNALS:-pg:pg-fold}; PORT=${PORT:-5433}
BUILD=${BUILD:-$PWD/target}; OUT=${OUT:-results/versus.jsonl}
DATA=$BUILD/data; mkdir -p "$DATA/now" "$DATA/before"
SERVER=$(head -1 "${PGDIR:-/home/user/pgdurable}/postmaster.pid")
B=$BUILD/giong/release/durable-bench; R=$BUILD/dbos-rs/release/durable-bench-dbos-rs
PG=postgres://postgres@127.0.0.1:$PORT
m() {
  local system=$1; shift
  ./measure.py --warmup "$WARMUP" --secs "$SECS" --server "$SERVER" $system -- "$@" \
    --steps $steps --nsteps $n --conc $c --secs "$SECS" --warmup "$WARMUP" --pg "$PG/postgres" >> "$OUT"
}
systems=()
[ "${DBOS:-1}" = 1 ] && systems+=(dbos)
for j in $OURS; do systems+=("$j"); done
[ -n "$BEFORE" ] && systems+=(before)
for r in $(seq "${FROM:-1}" "$ROUNDS"); do
  for steps in $STEPS; do
    for n in $NSTEPS; do
      for c in $CONCS; do
        for i in $(seq 0 $((${#systems[@]} - 1))); do
          s=${systems[$(((i + r) % ${#systems[@]}))]}
          case $s in
          before)
            j=${BEFORE_JOURNALS%:*}; [ $steps = tx ] && j=${BEFORE_JOURNALS#*:}
            m "--system before" "$BEFORE" --journal "$j" --dir "$DATA/before" ;;
          dbos)
            # It keeps what finished until it is told not to.
            psql -h 127.0.0.1 -p "$PORT" -U postgres -q -c "DROP DATABASE IF EXISTS dbos_sys WITH (FORCE)" \
              -c "CREATE DATABASE dbos_sys"
            m "" "$R" --sys "$PG/dbos_sys" ;;
          *) m "" "$B" --journal "$s" --dir "$DATA/now" ;;
          esac
        done
      done
    done
  done
done
