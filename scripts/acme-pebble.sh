#!/usr/bin/env bash
# Runs giong-http's `acme` client (tests/acme_pebble.rs) against Pebble, the small test
# authority of Let's Encrypt: a first certificate, its renewal on the authority's advice,
# and an authority that wants an external account.
#
#   scripts/acme-pebble.sh          run
#   scripts/acme-pebble.sh fetch    only fetch and build Pebble
#
# Needs Go 1.24 or newer and ports 5001, 8053, 8055, 14000 and 15000. Pebble comes from the
# Go module proxy, whose sum database checks it, into PEBBLE_GOPATH (default
# ~/.cache/giong/pebble).
set -euo pipefail
cd "$(dirname "$0")/.."

version=v2.10.3
gopath="${PEBBLE_GOPATH:-$HOME/.cache/giong/pebble}"
source="$gopath/pkg/mod/github.com/letsencrypt/pebble/v2@$version"
for tool in pebble pebble-challtestsrv; do
    if [ ! -x "$gopath/bin/$tool" ] || [ ! -d "$source" ]; then
        GOPATH="$gopath" GOBIN="$gopath/bin" \
            go install "github.com/letsencrypt/pebble/v2/cmd/$tool@$version"
    fi
done

if [ "${1:-}" = fetch ]; then
    exit 0
fi

work="$(mktemp -d)"
pids=()
stop() {
    if [ ${#pids[@]} -gt 0 ]; then
        kill "${pids[@]}" 2> /dev/null || true
        wait "${pids[@]}" 2> /dev/null || true
    fi
    pids=()
}
trap 'stop; rm -rf "$work"' EXIT

cargo test -p giong-http --features acme --test acme_pebble --no-run

# run <Pebble's configuration> [<external account id>:<key>]
run() {
    echo "== $1"
    # Every name is this machine.
    "$gopath/bin/pebble-challtestsrv" -defaultIPv4 127.0.0.1 -defaultIPv6 "" \
        -http01 "" -https01 "" -tlsalpn01 "" -doh "" > "$work/dns.log" 2>&1 &
    pids+=($!)
    # Pebble refuses one nonce in twenty and does not sleep before a check.
    (
        cd "$source"
        exec env PEBBLE_VA_NOSLEEP=1 "$gopath/bin/pebble" \
            -config "test/config/$1" -dnsserver 127.0.0.1:8053
    ) > "$work/pebble.log" 2>&1 &
    pids+=($!)
    local up=
    for _ in $(seq 100); do
        if curl --silent --noproxy '*' --cacert "$source/test/certs/pebble.minica.pem" \
            --output /dev/null https://localhost:14000/dir; then
            up=1
            break
        fi
        sleep 0.1
    done
    if [ -z "$up" ]; then
        echo "error: Pebble did not start:" >&2
        cat "$work/pebble.log" >&2
        return 1
    fi
    rm -rf "$work/state"
    if [ -n "${2:-}" ]; then
        export GIONG_TEST_PEBBLE_ACCOUNT="$2"
    else
        unset GIONG_TEST_PEBBLE_ACCOUNT
    fi
    if ! GIONG_TEST_PEBBLE_TRUST="$source/test/certs/pebble.minica.pem" \
        GIONG_TEST_PEBBLE_STATE="$work/state" \
        cargo test --quiet -p giong-http --features acme --test acme_pebble; then
        tail -n 60 "$work/pebble.log" >&2
        return 1
    fi
    stop
}

run pebble-config.json
run pebble-config-external-account-bindings.json \
    "kid-1:zWNDZM6eQGHWpSRTPal5eIUYFTu7EajVIoguysqZ9wG44nMEtx3MUAsUDkMTQ12W"
