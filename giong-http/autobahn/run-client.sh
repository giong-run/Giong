#!/usr/bin/env bash
# The Autobahn TestSuite's fuzzing server, in Docker, against giong-http's
# WebSocket client (examples/websocket_autobahn_client.rs). Writes the
# reports to autobahn/reports-client/ and prints a summary; fails as
# run.sh does.
#
#   giong-http/autobahn/run-client.sh [off|shared|dedicated] [section ...]
#
# As in run.sh, sections 12 and 13 run one subsection per wstest process
# (its memory grows with every frame of a run).
set -euo pipefail
cd "$(dirname "$0")"
mode="${1:-dedicated}"
port=9002
cargo build --release -p giong-http --features websocket,client --example websocket_autobahn_client
rm -rf reports-client
mkdir -p reports-client
shift || true
if [ $# -gt 0 ]; then
  batches=()
  for s in "$@"; do batches+=("\"$s.*\""); done
else
  batches=('"1.*","2.*","3.*","4.*","5.*","6.*","7.*","9.*","10.*"')
  if [ "$mode" != off ]; then
    for s in 12.1 12.2 12.3 12.4 12.5 13.1 13.2 13.3 13.4 13.5 13.6 13.7; do
      batches+=("\"$s.*\"")
    done
  fi
fi
trap 'docker rm -f giong-autobahn-server > /dev/null 2>&1 || true' EXIT
i=0
for cases in "${batches[@]}"; do
  i=$((i + 1))
  cat > "reports-client/spec-$i.json" <<JSON
{"url": "ws://127.0.0.1:$port", "outdir": "/autobahn/reports-client/run-$i",
 "cases": [$cases], "exclude-cases": [], "exclude-agent-cases": {}}
JSON
  docker rm -f giong-autobahn-server > /dev/null 2>&1 || true
  docker run -d --name giong-autobahn-server --network host -v "$PWD:/autobahn" \
    crossbario/autobahn-testsuite:latest \
    wstest -m fuzzingserver -s "/autobahn/reports-client/spec-$i.json" > /dev/null
  for _ in $(seq 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
    sleep 0.2
  done
  ../../target/release/examples/websocket_autobahn_client "ws://127.0.0.1:$port" "$mode" \
    > "reports-client/client-$i.log" 2>&1 || {
      tail -20 "reports-client/client-$i.log"; docker logs --tail 30 giong-autobahn-server; exit 1; }
done
python3 summary.py "$mode" reports-client/run-*/index.json
