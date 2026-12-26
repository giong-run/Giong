#!/usr/bin/env bash
# Checks that the public API of every published crate keeps the semver promise
# against the last release, with cargo-semver-checks.
#
# It looks at what docs/STABILITY.md promises, in three parts:
#
#   1. Every feature but the `unstable-*` ones, together. This is what the tool
#      picks when it is told nothing. It also leaves out features named
#      `unstable`, `nightly`, `bench` or `no_std` and those that begin with `_`
#      or `unstable_`: give no stable feature such a name.
#   2. The default features alone. An item that moves behind a feature is still
#      there in part 1, and gone for everyone who has not turned that feature on.
#   3. The `unstable-*` features that STABILITY.md promises all the same
#      (`promised` below), each on top of part 1.
#
# Not --all-features: that holds the items of every `unstable-*` feature to the
# promise too, from the first release that has them.
#
# The baseline is the newest tag vX.Y.Z reachable from HEAD. The release type
# comes from the versions in Cargo.toml: between releases they equal the
# baseline's, so any breaking change fails; a release pull request that bumps
# the version (a new 0.x minor, or a major) may break.
#
#   scripts/semver.sh            check against the last release
#   BASELINE=v0.7.0 scripts/semver.sh
set -euo pipefail
cd "$(dirname "$0")/.."

# <crate>/<feature>. The tool never reports that an `unstable-*` feature is gone;
# asking for it by name does, since cargo then finds no such feature.
promised=(giong/unstable-udp-offload giong-http/unstable-http3)

baseline="${BASELINE:-$(git describe --tags --abbrev=0 --match 'v[0-9]*' HEAD)}"
echo "== cargo-semver-checks against $baseline"
# rest-api is the example service, not published. A crate the baseline does
# not have (first published in this release) has nothing to be checked against.
exclude=(--exclude rest-api)
baseline_lock="$(git show "$baseline:Cargo.lock")"
for name in $(cargo metadata --no-deps --format-version 1 \
    | jq -r '.packages[] | select(.publish != []) | .name'); do
  if ! grep -qx "name = \"$name\"" <<<"$baseline_lock"; then
    echo "   $name is new since $baseline: not checked"
    exclude+=(--exclude "$name")
  fi
done

# Every part runs, also after one that failed, so that one run shows all breaks.
failed=0
check() {
  echo "== $1"
  shift
  cargo semver-checks --baseline-rev "$baseline" "$@" || failed=1
}
check "every stable feature" --workspace "${exclude[@]}"
check "the default features" --workspace "${exclude[@]}" --default-features
for feature in "${promised[@]}"; do
  check "every stable feature and $feature" -p "${feature%%/*}" --features "${feature#*/}"
done
exit "$failed"
