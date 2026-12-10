#!/usr/bin/env bash
# Rounds of measure.sh over every template, interleaved (round 1 of each
# template, then round 2, ...), so drifting load hits them alike.
#   run_templates.sh <projects-dir> <targets-dir> <tag> <rounds> <kinds> [cargo args...]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
projects=$1 targets=$2 tag=$3 rounds=$4 kinds=$5
shift 5
for r in $(seq "$rounds"); do
    for p in web-sqlite web-none web-pg web-pgredis-tls grpc worker-pg; do
        "$here/measure.sh" "$projects/$p" "$targets/$p" "$tag" "$kinds" "$@"
    done
done
