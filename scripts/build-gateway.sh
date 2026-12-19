#!/usr/bin/env bash
# Builds the giong-gateway command as a release ships it:
#
#   scripts/build-gateway.sh <target>
#
# writes target/<target>/release/giong-gateway[.exe] and prints its SHA-256.
# The build is made to give the same bytes wherever it runs: the lock file's
# crates (--locked), no symbol table, and the two paths a build bakes into a
# binary (this checkout and cargo's home, in panic messages) replaced with
# /giong and /cargo. The same commit, compiler, target and C compiler (ring
# compiles C and assembly) then give the same file from any directory, which
# scripts/reproducible.sh checks by building twice. Windows also needs the
# linker told to leave out its time stamp (/Brepro), and macOS the linker told
# to write no debug map (-S): the map names the object files it read by their
# paths, and the binary's UUID is a hash that takes it in, so the UUID would
# stay another one after the map is stripped.
#
# cargo-auditable embeds the list of crates compiled in, as for the giong
# command (release.yml). It is run here as the compiler's wrapper by its bare
# name, not through `cargo auditable build`: that command names the wrapper by
# the full path of its own executable, and cargo mixes the wrapper's path into
# the name of every item it compiles in the workspace, so where the tool is
# installed (/home/runner/.cargo/bin, /root/.cargo/bin) decided the order of
# the code in the binary. Used by release.yml, install.yml and
# scripts/reproducible.sh. Needs cargo-auditable in PATH.
set -euo pipefail

target=$1
native() { if command -v cygpath > /dev/null; then cygpath -w "$1"; else printf '%s\n' "$1"; fi; }
# Through any symbolic link (macOS's /tmp and /var are links): cargo hands
# the compiler the directory's real path.
root=$(native "$(pwd -P)")
home=${CARGO_HOME:-$HOME/.cargo}
mkdir -p "$home"
home=$(native "$(cd "$home" && pwd -P)")
export CARGO_HOME=$home
# Flags from the environment would replace the ones below, and change the
# binary: a release has one set.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS
flags="'--remap-path-prefix=$root=/giong', '--remap-path-prefix=$home=/cargo'"
case "$target" in
    *windows-msvc) flags="$flags, '-Clink-arg=/Brepro'" ;;
    *apple-darwin) flags="$flags, '-Clink-arg=-Wl,-S'" ;;
esac
# The C compiler's copy of the same two paths (ring's C and assembly), where
# the compiler takes the flag, and no line naming the compiler's package in
# the binary (-fno-ident): what it compiles to decides the bytes, not what a
# distribution calls it.
case "$target" in
    *windows*) ;;
    *) export CFLAGS="${CFLAGS:-} -fno-ident -ffile-prefix-map=$root=/giong -ffile-prefix-map=$home=/cargo" ;;
esac
# The tools the bytes depend on, for whoever compares a build with this one.
cc_var=CC_${target//-/_}
cc=${!cc_var:-${TARGET_CC:-${CC:-}}}
if [ -z "$cc" ]; then
    case "$target" in *musl) cc=musl-gcc ;; *windows-msvc) cc= ;; *) cc=cc ;; esac
fi
{
    echo "build-gateway.sh: $(rustc --version), $(cargo --version)"
    [ -z "$cc" ] || echo "build-gateway.sh: C compiler $cc: $("$cc" --version 2> /dev/null | head -1)"
} >&2
# What `cargo auditable build` does, but for the wrapper's name: it makes
# cargo-auditable the wrapper of the workspace's compiler, and hands it the
# arguments its own `cargo metadata` has to repeat (as JSON).
command -v cargo-auditable > /dev/null || {
    echo "build-gateway.sh: cargo-auditable is not in PATH (cargo install cargo-auditable@0.7.7 --locked)" >&2
    exit 1
}
config="target.$target.rustflags=[$flags]"
quoted=${config//\\/\\\\}
quoted=${quoted//\"/\\\"}
RUSTC_WORKSPACE_WRAPPER=cargo-auditable \
    CARGO_AUDITABLE_ORIG_ARGS="{\"config\":[\"$quoted\"],\"offline\":false,\"locked\":true,\"frozen\":false}" \
    CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked -p giong-gateway \
    --bin giong-gateway --target "$target" --config "$config" >&2
case "$target" in *windows*) bin="target/$target/release/giong-gateway.exe" ;; *) bin="target/$target/release/giong-gateway" ;; esac
if command -v sha256sum > /dev/null; then
    sha256sum "$bin" | cut -d' ' -f1
else
    shasum -a 256 "$bin" | cut -d' ' -f1
fi
