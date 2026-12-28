#!/usr/bin/env bash
# Checks that the companion crates of older releases build with the giong of
# this checkout: cargo gives a program a new giong with an older giong-http
# when it is asked to, and what a companion crate uses of giong that is hidden
# (`giong::companion`, say) is nothing cargo-semver-checks looks at.
#
#   scripts/companions.sh              the releases that have to build
#   SINCE=v1.6.37 scripts/companions.sh    one release, or any commit
#   scripts/companions.sh list         only say which releases it would build
#
# docs/STABILITY.md promises it from the first release on that has giong's
# feature `grants`, which is found among the tags. A checkout without tags is
# an error: nothing would be checked, and nobody would hear of it. Of the
# releases after the first, those are built whose companion crates name a hidden
# item that no release before has named: what the others use is looked at with
# those already.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -n "${SINCE:-}" ]; then
  releases=("$SINCE")
else
  [ -n "$(git tag --list 'v1.*')" ] || { echo "no release tags here: git fetch --tags" >&2; exit 1; }
  chosen="$(python3 - <<'PY'
import io, re, subprocess, sys, tarfile

def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True).stdout

def named(release):
    """The hidden items of giong that the companion crates of `release` name."""
    tree = tarfile.open(fileobj=io.BytesIO(git("archive", release)))
    ours, theirs = [], []
    for file in tree:
        crate = re.match(r"(giong-[^/]+/)?src/.*\.rs$", file.name)
        if crate and file.isfile():
            text = tree.extractfile(file).read().decode()
            (theirs if crate[1] else ours).append((file.name, text))
    items = set()
    for name, text in ours:
        # What comes after the attribute, up to its body, its arguments or its
        # end; in the module of the companion crates, all that is public.
        found = re.findall(r"#\[doc\(hidden\)\]\s*(?:(?:#\[[^\n]*|//[^\n]*)\s*)*(pub [^;({=]*(?:\{[^};]*\};)?)", text)
        if name.startswith("src/companion"):
            found += re.findall(r"\b(pub [^;({=]*(?:\{[^};]*\};)?)", text)
        for item in found:
            items.update(re.findall(r"\w+", item))
    used = set(re.findall(r"\w+", "\n".join(text for _, text in theirs)))
    return items & used

seen, first = set(), True
for release in git("tag", "--list", "v1.*", "--sort=version:refname").decode().split():
    if first and not re.search(rb"^grants = ", git("show", release + ":Cargo.toml"), re.M):
        continue
    new = named(release) - seen
    if first or new:
        print(release)
        more = "" if first else ": " + ", ".join(sorted(new))
        print(f"   {release}{more}", file=sys.stderr)
    first, seen = False, seen | new
PY
)"
  mapfile -t releases < <(printf '%s' "$chosen")
fi
if [ "${#releases[@]}" = 0 ]; then
  echo "== companion crates of older releases: none has giong's feature \`grants\` yet"
  exit 0
fi
[ "${1:-}" != list ] || exit 0

here="$PWD"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$here/target}/companions"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
for release in "${releases[@]}"; do
  echo "== the companion crates of $release with this giong"
  old="$work/${release//\//-}"
  mkdir "$old"
  git -C "$here" archive "$release" | tar -x -C "$old"
  # The tree of that release, with the giong of this one: its sources, and what
  # its manifest says of the package (the workspace stays the release's).
  rm -r "$old/src"
  cp -r "$here/src" "$old/src"
  python3 - "$old/Cargo.toml" "$here/Cargo.toml" <<'PY'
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

  # Those that use giong, by the manifests of that release, with every stable
  # feature that they have: what only HTTP/3 uses is hidden as well.
  cd "$old"
  using='.packages[] | select(.publish != [] and .name != "giong")
      | select(any(.dependencies[]; .name == "giong" and .kind == null))'
  about="$(cargo metadata --no-deps --format-version 1)"
  mapfile -t crates < <(jq -r "$using | .name" <<<"$about")
  stable="$(jq -r "$using"' | .name as $crate | .features | keys[]
      | select(startswith("unstable-") | not) | "\($crate)/\(.)"' <<<"$about" | paste -sd,)"
  secrets="$(jq -r "$using"' | select(.features["unstable-grants"]) | "\(.name)/unstable-grants"' \
      <<<"$about" | paste -sd,)"
  echo "   ${crates[*]}"
  for more in "" giong/grants "giong/unstable-grants,$secrets"; do
    echo "   with every stable feature${more:+ and $more}"
    [ -z "$more" ] || grep -q "^$(cut -d, -f1 <<<"${more#giong/}") = " Cargo.toml || continue
    cargo check --quiet "${crates[@]/#/-p}" --features "$stable${more:+,$more}"
  done
  cd "$here"
done
