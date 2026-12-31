#!/usr/bin/env bash
# Checks that the companion crates of an older release build with the giong of
# this checkout: cargo gives a program a new giong with an older giong-http
# when it is asked to, and what a companion crate uses of giong that is hidden
# (`giong::companion`, say) is nothing cargo-semver-checks looks at.
#
#   scripts/companions.sh              the oldest release that has to build
#   SINCE=v1.6.37 scripts/companions.sh    another release, or any commit
#
# It starts to hold when capability grants are stable: `since` below is then
# the first release that has them so. Until then no release has to build, and
# this checks nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

since=""
since="${SINCE:-$since}"
if [ -z "$since" ]; then
  echo "== companion crates of older releases: none has to build before capability grants are stable"
  exit 0
fi

echo "== the companion crates of $since with this giong"
old="$(mktemp -d)"
trap 'rm -rf "$old"' EXIT
git archive "$since" | tar -x -C "$old"
# The tree of that release, with the giong of this one: its sources, and what
# its manifest says of the package (the workspace stays the release's).
rm -r "$old/src"
cp -r src "$old/src"
python3 - "$old/Cargo.toml" Cargo.toml <<'PY'
import re, sys

def tables(path):
    """The tables of a manifest, those of the workspace and the others."""
    text = re.split(r"(?m)^(?=\[)", open(path).read())
    ours = [bool(re.match(r"\[+(workspace|profile|patch)\b", t)) for t in text]
    return ["".join(t for t, w in zip(text, ours) if w is want) for want in (True, False)]

old, new = sys.argv[1:]
workspace, package = tables(old)[0], tables(new)[1]
open(old, "w").write(package + "\n" + workspace)
PY

# Those that use giong, by the manifests of that release.
cd "$old"
mapfile -t crates < <(cargo metadata --no-deps --format-version 1 | jq -r '
    .packages[] | select(.publish != [] and .name != "giong")
    | select(any(.dependencies[]; .name == "giong" and .kind == null)) | .name')
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$OLDPWD/target}/companions"
for feature in "" grants unstable-grants; do
  [ -z "$feature" ] || grep -q "^$feature = " Cargo.toml || continue
  echo "== ${crates[*]}${feature:+ with giong/$feature}"
  cargo check --quiet "${crates[@]/#/-p}" ${feature:+--features "giong/$feature"}
done
