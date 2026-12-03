#!/usr/bin/env bash
# The Autobahn TestSuite's fuzzing client against giong-http's WebSocket
# server (examples/websocket_echo.rs), in Docker. Writes the reports to
# autobahn/reports/ and prints a summary; fails if any case did not pass
# (OK, NON-STRICT or INFORMATIONAL; UNIMPLEMENTED too with compression
# off, where sections 12 and 13 cannot run).
#
#   giong-http/autobahn/run.sh [off|shared|dedicated] [section ...]
#
# Sections (such as 13.3) limit the run to those; the default is all.
#
# Sections 12 and 13 (permessage-deflate) run one subsection per wstest
# process: wstest keeps every frame of a run for its report, and one run of
# all of them grows past 15 GB, which starves the machine (and giong's
# server then refuses connections with 503, GIONG-E1121).
set -euo pipefail
cd "$(dirname "$0")"
mode="${1:-dedicated}"
port=9001
cargo build --release -p giong-http --features websocket --example websocket_echo
../../target/release/examples/websocket_echo "127.0.0.1:$port" "$mode" &
server=$!
trap 'kill $server 2>/dev/null || true' EXIT
sleep 1
rm -rf reports
mkdir -p reports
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
i=0
for cases in "${batches[@]}"; do
  i=$((i + 1))
  cat > "reports/spec-$i.json" <<JSON
{"outdir": "/autobahn/reports/run-$i", "servers": [{"agent": "giong", "url": "ws://127.0.0.1:$port"}],
 "cases": [$cases], "exclude-cases": [], "exclude-agent-cases": {}}
JSON
  docker run --rm --network host -v "$PWD:/autobahn" crossbario/autobahn-testsuite:latest \
    wstest -m fuzzingclient -s "/autobahn/reports/spec-$i.json" > "reports/wstest-$i.log" 2>&1 || {
      tail -50 "reports/wstest-$i.log"; exit 1; }
done
python3 summary.py "$mode" reports/run-*/index.json
