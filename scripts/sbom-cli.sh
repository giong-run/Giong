#!/usr/bin/env bash
# Writes the software bill of materials of the giong command for one target,
# the file release.yml attaches to a GitHub Release next to the archive and
# attests (actions/attest):
#
#   scripts/sbom-cli.sh <target> <version> <out-dir> [giong-gateway]
#
# writes <out-dir>/giong-<version>-<target>.cdx.json, a CycloneDX 1.5 JSON
# document listing every crate compiled into giong for that target (with
# versions, licenses and package URLs), and prints its path. Needs
# cargo-cyclonedx and jq. Used by release.yml and by install.yml.
#
# With giong-gateway as the fourth argument it writes that command's, as
# <out-dir>/giong-gateway-<version>-<target>.cdx.json.
set -euo pipefail

target=$1 version=$2 out=$3 bin=${4:-giong}
case "$bin" in
    giong) crate=giong-cli ;;
    giong-gateway) crate=giong-gateway ;;
    *) echo "sbom-cli.sh: no command named $bin" >&2; exit 2 ;;
esac
mkdir -p "$out"
# Under SOURCE_DATE_EPOCH cargo-cyclonedx leaves the document's serialNumber
# out, and actions/attest refuses a CycloneDX document without one.
unset SOURCE_DATE_EPOCH
# cargo-cyclonedx writes <bin>_bin.cdx.json next to the manifest of every
# workspace member that has a binary (the examples too): keep giong's, drop
# the others.
cargo cyclonedx --manifest-path "$crate/Cargo.toml" --format json --spec-version 1.5 \
    --describe binaries --target "$target" --quiet
sbom="$out/$bin-$version-$target.cdx.json"
mv "$crate/${bin}_bin.cdx.json" "$sbom"
find . -name '*_bin.cdx.json' -not -path './target/*' -delete
# cargo-cyclonedx takes its crates from `cargo metadata`, which turns on
# every feature any member of the workspace asks of a crate: it lists serde
# for a command that is built without it, because giong-web asks giong-json
# for it. `cargo tree` resolves features as the build does, for this package
# and target alone: keep the crates it names (those compiled in, and those
# that run at build time), and drop the others from the list and from the
# dependency graph.
used=$(cargo tree -p "$crate" -e normal,build --target "$target" --prefix none --locked \
    | awk '{ print $1 "@" substr($2, 2) }' | sort -u | jq -R . | jq -sc .)
jq --argjson used "$used" '
    ([.components[] | select((.name + "@" + .version) as $c | $used | index($c) | not) | ."bom-ref"]) as $gone
    | .components |= map(select(."bom-ref" as $r | $gone | index($r) | not))
    | .dependencies |= (map(select(.ref as $r | $gone | index($r) | not))
        | map(if has("dependsOn") then .dependsOn |= map(select(. as $d | $gone | index($d) | not)) else . end))
' "$sbom" > "$sbom.tmp"
mv "$sbom.tmp" "$sbom"
# What was built: the SBOM names this target and the version being released,
# and has what actions/attest needs to take it as CycloneDX.
fail() { echo "$sbom $1" >&2; rm -f "$sbom"; exit 1; }
jq -e '.bomFormat == "CycloneDX" and (.serialNumber | type == "string") and (.specVersion | type == "string")' \
    "$sbom" > /dev/null || fail "is not a CycloneDX document actions/attest takes"
[ "$(jq -r '.metadata.component.version' "$sbom")" = "$version" ] || fail "does not describe $bin $version"
[ "$(jq '.components | length' "$sbom")" -gt 0 ] || fail "lists no crate"
jq -e --arg t "$target" \
    '.metadata.properties | any(.name == "cdx:rustc:sbom:target:triple" and .value == $t)' \
    "$sbom" > /dev/null || fail "does not describe $target"
echo "$sbom"
