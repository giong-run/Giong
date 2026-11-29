#!/usr/bin/env bash
# The whole durable-workflow comparison on one machine. Appends one JSON line
# per run to results/raw.jsonl (see measure.py for the CPU fields).
# Needs: pg.sh started; restate/ and dbos-ts/ npm-installed; a DBOS venv at $DBOS_PY.
# Env: ROUNDS (3), SECS (10), WARMUP (2), CONCS ("1 8 64"), SYSTEMS ("giong dbos dbos-ts restate").
set -uo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-3}; SECS=${SECS:-10}; WARMUP=${WARMUP:-2}
CONCS=${CONCS:-"1 8 64"}; SYSTEMS=${SYSTEMS:-"giong dbos dbos-ts restate"}
DBOS_PY=${DBOS_PY:-/home/user/dbos-venv/bin/python}
OUT=${OUT:-results/raw.jsonl}
B=giong/target/release/durable-bench
(cd giong && cargo build --release -q)
restate_up() {
  rm -rf /home/user/restate-data
  (cd restate && env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy \
     nohup ./node_modules/.bin/restate-server --no-logo -c restate.toml >/tmp/restate.log 2>&1 &)
  (cd restate && nohup node service.mjs >/tmp/restate-svc.log 2>&1 &)
  for _ in $(seq 50); do curl -sf localhost:9070/health >/dev/null && break; sleep 0.2; done
  sleep 1
  curl -sf -X POST localhost:9070/deployments -H 'content-type: application/json' \
    -d '{"uri":"http://127.0.0.1:9080","force":true}' >/dev/null
  sleep 2
}
has() { [[ " $SYSTEMS " == *" $1 "* ]]; }
restate_down() { pkill -f restate-svc; pkill -x restate-server; sleep 2; }
m() { ./measure.py --warmup "$WARMUP" --secs "$SECS" "$@" | tee -a "$OUT"; }
restate_down 2>/dev/null
for r in $(seq "$ROUNDS"); do
  for steps in plain tx; do
    for n in 0 5; do
      for c in $CONCS; do
        if has giong; then
          # pg-fold differs from pg only where steps are transactional.
          js="none sqlite pg"; [ "$steps" = tx ] && js="$js pg-fold"
          for j in $js; do
            m --servers postgres -- $B --journal $j --steps $steps --nsteps $n --conc $c --secs "$SECS" --warmup "$WARMUP"
          done
        fi
        if has dbos; then
          psql -h 127.0.0.1 -p 5433 -U postgres -qc "DROP DATABASE IF EXISTS dbos_sys WITH (FORCE)" -c "CREATE DATABASE dbos_sys"
          m --servers postgres -- "$DBOS_PY" dbos/bench.py $steps $n $c "$SECS" "$WARMUP"
        fi
        if has dbos-ts; then
          psql -h 127.0.0.1 -p 5433 -U postgres -qc "DROP DATABASE IF EXISTS dbos_sys WITH (FORCE)" -c "CREATE DATABASE dbos_sys"
          m --servers postgres -- node dbos-ts/bench.mjs $steps $n $c "$SECS" "$WARMUP"
        fi
      done
    done
  done
  if has restate; then
    restate_up
    for steps in plain tx; do
      for n in 0 5; do
        for c in $CONCS; do
          m --servers restate-server,postgres --app-from restate-svc -- node restate/loadgen.mjs $steps $n $c "$SECS" "$WARMUP"
        done
      done
    done
    restate_down
  fi
done
