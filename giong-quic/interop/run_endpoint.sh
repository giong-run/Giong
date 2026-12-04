#!/bin/bash
# The runner's entry point: sets up the simulated network, then runs the
# endpoint (`giong-http/examples/qns.rs`) for ROLE and TESTCASE.
set -e
/setup.sh

case "$TESTCASE" in
    retry) export GIONG_QUIC_RETRY=always ;;
    # A key update early in the first megabyte.
    keyupdate) export GIONG_QUIC_KEY_UPDATE_AFTER=100 ;;
esac

if [ "$ROLE" == "client" ]; then
    # Wait for the simulator.
    /wait-for-it.sh sim:57832 -s -t 30
fi
exec /usr/local/bin/qns
