#!/usr/bin/env bash
# HTTP/3 interoperability: giong-http against implementations that are not
# its own, each way, with and without a QPACK dynamic table.
#
#   scripts/h3-interop.sh
#
#   * Chromium loads the h3 example's `/interop` page over HTTP/3, whose
#     script fetches 24 responses at three priorities (Chromium sends RFC
#     9218 urgencies and, when the server allows one, fills a QPACK dynamic
#     table);
#   * aioquic's client (pylsqpack's encoder) sends 50 requests with repeated
#     fields to the h3 example;
#   * giong-http's client (the h3_get example) sends 100 requests to an
#     aioquic server whose responses repeat their fields.
#
# Needs the examples built (`cargo build --release -p giong-http --features
# unstable-http3,client --example h3 --example h3_get`), openssl, a Chromium
# or Chrome (`CHROME`, default google-chrome) and a Python with aioquic 1.2.0
# (`PYTHON`, default python3; scripts/interop/requirements.txt pins it and
# its dependencies by hash). Exits non-zero on the first failure.
set -euo pipefail

cd "$(dirname "$0")/.."
TARGET=${CARGO_TARGET_DIR:-target}
H3=$TARGET/release/examples/h3
H3_GET=$TARGET/release/examples/h3_get
CHROME=${CHROME:-google-chrome}
PYTHON=${PYTHON:-python3}
BENCH=bench/results/h3-qpack-dynamic
PORT=${H3_INTEROP_PORT:-8443}

work=$(mktemp -d)
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill -KILL "$pid" 2>/dev/null || true; done
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "h3-interop: FAILED: $1" >&2
    for log in "$work"/*.log; do
        [ -s "$log" ] && { echo "--- $log" >&2; tail -20 "$log" >&2; }
    done
    exit 1
}

# A CA and a certificate for localhost that it signs: Chromium trusts the
# certificate's key by hash, giong's client trusts the CA.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -keyout "$work/ca.key" -out "$work/ca.pem" -subj /CN=giong-interop-ca \
    -addext basicConstraints=critical,CA:TRUE 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout "$work/srv.key" -out "$work/srv.csr" -subj /CN=localhost 2>/dev/null
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' >"$work/ext"
openssl x509 -req -in "$work/srv.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" \
    -CAcreateserial -out "$work/srv.pem" -days 1 -extfile "$work/ext" 2>/dev/null
spki=$(openssl x509 -pubkey -noout -in "$work/srv.pem" | openssl pkey -pubin -outform der |
    openssl dgst -sha256 -binary | base64)

# Starts the h3 example on `port` with `table` bytes of QPACK table for
# clients. Each server gets a port of its own: a killed process's io_uring
# is torn down after it exits, so its socket holds the port a moment longer.
start_giong() {
    GIONG_CERT=$work/srv.pem GIONG_KEY=$work/srv.key GIONG_QPACK_TABLE=$2 \
        "$H3" "127.0.0.1:$1" >"$work/giong-$2.log" 2>&1 &
    pids+=($!)
    sleep 1
}

# Stops the server started last at once: a graceful shutdown would hold
# the port for its grace period.
stop_last() {
    kill -KILL "${pids[-1]}" 2>/dev/null || true
    wait "${pids[-1]}" 2>/dev/null || true
    unset 'pids[-1]'
}

for table in 0 4096; do
    port=$((PORT + (table > 0)))
    start_giong "$port" "$table"

    # Chromium: QUIC forced for the origin, the certificate trusted by key.
    dom=$(timeout 60 "$CHROME" --headless=new --no-sandbox --disable-gpu \
        --no-proxy-server --user-data-dir="$work/chrome-$table" \
        --origin-to-force-quic-on="localhost:$port" \
        --ignore-certificate-errors-spki-list="$spki" \
        --host-resolver-rules="MAP localhost 127.0.0.1" \
        --virtual-time-budget=10000 --dump-dom \
        "https://localhost:$port/interop" 2>"$work/chrome-$table.log") ||
        fail "Chromium, table $table: exit $?"
    grep -q "fetched 24 of 24" <<<"$dom" ||
        fail "Chromium, table $table: $(grep -o '<pre id="out">[^<]*' <<<"$dom")"
    echo "ok: Chromium, table $table: fetched 24 of 24"

    # aioquic's client.
    out=$(timeout 60 "$PYTHON" -I "$BENCH/h3req.py" localhost "$port" 50 2>&1) ||
        fail "aioquic client, table $table: $out"
    grep -q "statuses {b'200': 50}" <<<"$out" || fail "aioquic client, table $table: $out"
    echo "ok: aioquic client, table $table: ${out%% secs*}"

    stop_last
done

# giong's client against aioquic's server.
"$PYTHON" -I "$BENCH/h3srv.py" "$((PORT + 2))" "$work/srv.pem" "$work/srv.key" >"$work/aioquic.log" 2>&1 &
pids+=($!)
sleep 2
for table in 0 4096; do
    out=$(GIONG_CA=$work/ca.pem GIONG_QPACK_TABLE=$table timeout 60 \
        "$H3_GET" "https://localhost:$((PORT + 2))/" 100 2>&1) || fail "giong client, table $table: $out"
    grep -q "^200 Http3" <<<"$out" && grep -q "^set-cookie: session=b" <<<"$out" &&
        grep -q "^100 requests, 600 body bytes" <<<"$out" ||
        fail "giong client, table $table: $out"
    echo "ok: giong client against aioquic, table $table: 100 requests"
done
grep -q "encoder stream bytes [1-9]" "$work/aioquic.log" ||
    fail "aioquic's encoder never used the table giong's client allowed"
echo "h3-interop: all passed"
