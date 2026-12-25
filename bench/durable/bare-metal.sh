#!/usr/bin/env bash
# The durable comparison on a fresh Ubuntu 24.04 machine, as root, with the same
# paths as the cloud run (everything under /home/user).
#
#   bench/durable/bare-metal.sh setup   packages, Node 22, Rust, PostgreSQL 16 on :5433,
#                                       the Restate and DBOS installs, the build
#   bench/durable/bare-metal.sh run     the matrix (run.sh), then the summary
#   bench/durable/bare-metal.sh crash   crash injection, 1,000 kills per journal
#   bench/durable/bare-metal.sh all     the three, in order (run it in tmux)
#
# Everything a run produces goes to /home/user/out: machine.txt (CPU, kernel,
# disk, fsync latency), raw.jsonl, summary.md, crash.log, and out.tar.xz with
# all of them.
set -euo pipefail
ROOT=/home/user/giong
OUT=/home/user/out
BRANCH=${BRANCH:-main}
export PATH="$HOME/.cargo/bin:/usr/local/bin:$PATH"
# A download that stalls is tried again rather than failing the setup.
export CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60

setup() {
  export DEBIAN_FRONTEND=noninteractive
  # Prefer IPv4: a machine with an IPv6 address but no IPv6 route stalls on
  # every IPv6 connection first.
  grep -q '^precedence ::ffff:0:0/96' /etc/gai.conf 2>/dev/null ||
    echo 'precedence ::ffff:0:0/96  100' >> /etc/gai.conf
  apt-get update -q
  apt-get install -yq build-essential pkg-config git curl tmux xz-utils \
    python3-venv postgresql-16 postgresql-client-16 nvme-cli
  # pg.sh runs its own cluster on port 5433; the packaged one stays off.
  systemctl disable --now postgresql || true
  if ! node --version 2>/dev/null | grep -q '^v22'; then
    local tarball
    tarball=$(curl -fsSL https://nodejs.org/dist/latest-v22.x/SHASUMS256.txt \
      | awk '/linux-x64.tar.xz$/ {print $2}')
    curl -fsSL "https://nodejs.org/dist/latest-v22.x/$tarball" \
      | tar -xJ -C /usr/local --strip-components=1
  fi
  command -v cargo >/dev/null ||
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.97.0
  mkdir -p /home/user "$OUT"
  if [ ! -d "$ROOT" ]; then
    git clone --branch "$BRANCH" --single-branch https://github.com/giong-run/Giong.git "$ROOT"
  fi
  git -C "$ROOT" pull -q --ff-only || true
  (cd "$ROOT" && cargo fetch -q)
  cd "$ROOT/bench/durable"
  ./pg.sh start
  psql -h 127.0.0.1 -p 5433 -U postgres -qc "CREATE DATABASE dbos_app" 2>/dev/null || true
  (cd restate && npm ci --no-audit --no-fund)
  (cd dbos-ts && npm ci --no-audit --no-fund)
  [ -x /home/user/dbos-venv/bin/python ] || python3 -m venv /home/user/dbos-venv
  /home/user/dbos-venv/bin/pip install -q -r dbos/requirements.txt
  (cd giong && CARGO_TARGET_DIR=$PWD/../target/giong cargo build --release -q)
  (cd dbos-rs && CARGO_TARGET_DIR=$PWD/../target/dbos-rs cargo build --release -q)
  (cd "$ROOT/giong-durable" && cargo test --release --all-features --test crash --no-run -q)
  machine > "$OUT/machine.txt"
}

machine() {
  echo "== date"; date -u
  echo "== commit"; git -C "$ROOT" rev-parse HEAD
  echo "== uname"; uname -a
  echo "== lscpu"; lscpu
  echo "== memory"; free -g
  echo "== governor"; cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo none
  echo "== disks"; lsblk -o NAME,MODEL,SIZE,ROTA,MOUNTPOINT
  echo "== filesystem of /home/user"; df -hT /home/user
  echo "== fsync latency (pg_test_fsync, 2 s per test)"
  (cd /home/user && /usr/lib/postgresql/16/bin/pg_test_fsync -s 2 -f /home/user/fsync.test) || true
  rm -f /home/user/fsync.test
  echo "== versions"; node --version; /home/user/dbos-venv/bin/python --version; rustc --version
  psql -h 127.0.0.1 -p 5433 -U postgres -tAc "SELECT version()"
}

run() {
  cd "$ROOT/bench/durable"
  ./pg.sh start >/dev/null 2>&1 || true
  rm -f "$OUT/raw.jsonl"
  OUT="$OUT/raw.jsonl" ./run.sh > "$OUT/run.log" 2>&1
  python3 summarize.py "$OUT/raw.jsonl" "$OUT/summary.md" > /dev/null
}

crash() {
  cd "$ROOT/giong-durable"
  GIONG_DURABLE_CRASH_KILLS=1000 GIONG_DURABLE_CRASH_WORKFLOWS=20000 \
  GIONG_DURABLE_PG=postgres://postgres@127.0.0.1:5433/postgres \
    cargo test --release --all-features --test crash -- --nocapture --test-threads 1 \
    > "$OUT/crash.log" 2>&1
}

pack() {
  # Written outside OUT first: tar fails ("file changed as we read it") when
  # the archive grows inside the folder it is reading.
  rm -f "$OUT/out.tar.xz"
  tar -C "$OUT" -cJf /home/user/out.tar.xz .
  mv /home/user/out.tar.xz "$OUT/out.tar.xz"
  sha256sum "$OUT/out.tar.xz"
}

case "${1:-all}" in
  setup) setup ;;
  run) run; pack ;;
  crash) crash; pack ;;
  all) setup; run; crash; pack; echo "== done $(date -u)" ;;
  *) echo "usage: $0 setup|run|crash|all" >&2; exit 2 ;;
esac
