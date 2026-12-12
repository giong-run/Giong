#!/usr/bin/env bash
# Runs the frame probes of README.md against giong-http's HTTP/3 example, once
# on each QUIC engine, with TLS-Attacker 7.8.0 as the hostile client.
#
#   bench/results/quic-attacker/run.sh [work directory]
#
# Requires: git, a JDK 21, Maven, cargo. Takes about 15 minutes after the builds.
# Writes quinn.tsv and native.tsv beside this script.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
work=${1:-/tmp/quic-attacker}
mkdir -p "$work"

if [ ! -d "$work/TLS-Attacker" ]; then
    git clone --depth 1 --branch v7.8.0 https://github.com/tls-attacker/TLS-Attacker "$work/TLS-Attacker"
    git -C "$work/TLS-Attacker" apply "$here/tls-attacker-7.8.0.patch"
    (cd "$work/TLS-Attacker" && mvn -q -DskipTests -Dspotless.check.skip=true package -pl TLS-Core,TLS-Client -am)
fi
lib="$work/TLS-Attacker/apps/lib/*"
mkdir -p "$work/classes"
javac -proc:none -cp "$lib" -d "$work/classes" "$here/Probes.java"

(cd "$root" && cargo build --release -p giong-http --features http3,giong-quic/unstable-native-quic --example h3)
server="$root/target/release/examples/h3"

probe() { # engine, port
    GIONG_QUIC_ENGINE=$1 "$server" "127.0.0.1:$2" > "$work/$1.log" 2>&1 &
    local pid=$!
    sleep 1
    java -cp "$lib:$work/classes" Probes localhost "$2" 2> /dev/null |
        sed 's/\x1b\[[0-9;]*m//g' | grep -P '^[A-Z][\w-]*\t' > "$here/$1.tsv"
    if ! kill -0 "$pid" 2> /dev/null; then
        echo "the $1 server died: see $work/$1.log" >&2
        exit 1
    fi
    kill "$pid"
    if grep -q panicked "$work/$1.log"; then
        echo "the $1 server panicked: see $work/$1.log" >&2
        exit 1
    fi
}
probe quinn 8443 &
first=$!
probe native 8444 &
wait "$first"
wait $!
wc -l "$here"/quinn.tsv "$here"/native.tsv
