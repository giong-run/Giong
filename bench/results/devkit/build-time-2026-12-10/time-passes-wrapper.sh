#!/usr/bin/env bash
# RUSTC_WRAPPER for diagnosis: runs rustc with -Ztime-passes (RUSTC_BOOTSTRAP=1
# on stable) for the crate named in $TP_CRATE and appends the report to
# $TP_LOG. Set it for the warm-up build and the measured build alike, so the
# incremental cache sees the same flags.
rustc=$1
shift
if [[ " $* " == *" --crate-name $TP_CRATE "* ]]; then
    err=$(mktemp)
    s=$(date +%s.%N)
    RUSTC_BOOTSTRAP=1 "$rustc" "$@" -Ztime-passes 2>"$err"
    status=$?
    e=$(date +%s.%N)
    {
        echo "== wall $(echo "$e - $s" | bc) crate-type: $(grep -o -- '--crate-type [a-z]*' <<<"$*")"
        grep '^time:' "$err"
    } >>"$TP_LOG"
    grep -v '^time:' "$err" >&2
    rm -f "$err"
    exit $status
fi
exec "$rustc" "$@"
