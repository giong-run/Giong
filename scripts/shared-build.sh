#!/usr/bin/env bash
# One release build of the test binaries for a whole CI run.
#
#   scripts/shared-build.sh pack <archive> [i/n]
#                                build them, or part i of n, then pack target/release
#   scripts/shared-build.sh unpack <directory>
#                                put the build of every archive in it, named *-<i>.tar.zst,
#                                into a fresh checkout
#
# The release profile links every test binary with fat LTO, which takes about 28
# minutes on a CI runner (185 binaries, 2026-12-22), and nine jobs of
# .github/workflows/ci.yml used to do it each for themselves. The `build` jobs
# there each link one part (scripts/build-shards.py) and pack their
# target/release; the jobs that run the tests unpack all of them and then run
# the same cargo commands as before, which find the build up to date.
#
# Cargo decides that from the modification times of the source files, and a
# fresh checkout gives every file the current time, so both sides first set
# the files git tracks to one fixed time, and the directories that hold them (a
# build script that asks to run again when a directory changes, as giong-cli's
# and rest-api's do, looks at the directory's own time too). Each part built the
# libraries it links for itself, at a time of its own, and cargo rebuilds a
# binary that is older than a library it links: the unpacked files all get one
# time, later than the sources'. That alone would let a build of other
# sources pass for this one, so the archive carries the git tree it was built
# from, and `unpack` refuses it unless the checkout is that tree, unchanged.
# The compiler version, flags, features and the lockfile cargo checks itself:
# where one differs, cargo rebuilds what is stale, which is slower, never wrong.
#
# Without the archive, or with one that is refused, `unpack` leaves target/
# as it was and says so; cargo then builds everything, as it did before.
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-}"
archive="${2:-}"
part="${3:-}"
if [ -z "$archive" ] || { [ "$mode" != pack ] && [ "$mode" != unpack ]; }; then
    echo "usage: $0 pack <archive> [i/n] | unpack <directory>" >&2
    exit 2
fi
case "$archive" in
    /*) ;;
    *) archive="$PWD/$archive" ;;
esac

target="${CARGO_TARGET_DIR:-target}"
# Inside target/release, so that it travels with the build.
stamp="$target/release/.shared-build-tree"

# The tree of the checked-out commit, or nothing when a tracked file differs
# from it: then the sources are not the ones any commit names.
source_tree() {
    if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
        return
    fi
    git rev-parse 'HEAD^{tree}'
}

pin_mtimes() {
    git ls-files -z | xargs -0 touch -c -h -d '2020-01-01T00:00:00Z'
    # Every directory of the tree: giong-cli/templates/ holds no file itself, only others.
    git ls-tree -r -d -z --name-only HEAD | xargs -0 touch -c -d '2020-01-01T00:00:00Z'
}

warn() {
    # An annotation on the run's page in GitHub Actions, a plain line elsewhere.
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
        echo "::warning title=shared build::$1"
    else
        echo "warning: $1" >&2
    fi
}

case "$mode" in
    pack)
        tree="$(source_tree)"
        if [ -z "$tree" ]; then
            echo "tracked files differ from HEAD: a build of them cannot be shared" >&2
            exit 1
        fi
        pin_mtimes
        if [ -n "$part" ]; then
            build="$(python3 scripts/build-shards.py "$part")"
        else
            build="cargo test --release --workspace --all-features --no-run"
        fi
        while read -r command; do
            echo "== $command"
            # Words without a space or a glob in them: flags and names of targets.
            # shellcheck disable=SC2086
            $command < /dev/null
        done <<< "$build"
        if [ "$(source_tree)" != "$tree" ]; then
            echo "the build changed tracked files (is Cargo.lock out of date?): it cannot be shared" >&2
            exit 1
        fi
        echo "$tree" > "$stamp"
        # --posix keeps modification times to the nanosecond, which cargo compares.
        # The stamp first, so that unpack reads it without going through the archive.
        tar --posix -C "$target" -cf - release/.shared-build-tree \
            --exclude=release/.shared-build-tree release | zstd -q -T0 -3 -o "$archive" -f
        echo "packed $(du -h "$archive" | cut -f1) for tree $tree"
        ;;
    unpack)
        shopt -s nullglob
        archives=("$archive"/*.tar.zst)
        if [ ${#archives[@]} -eq 0 ]; then
            warn "no shared build in $archive: this job builds the test binaries itself"
            exit 0
        fi
        tree="$(source_tree)"
        if [ -z "$tree" ]; then
            warn "tracked files differ from HEAD: the shared build is not used"
            exit 0
        fi
        # Next to where it goes, so that moving it there is a rename.
        mkdir -p "$target"
        scratch="$(mktemp -d "$target/shared-build.XXXXXX")"
        trap 'rm -rf "$scratch"' EXIT
        # Part 1 first, which has every library in it, and from the others only what is
        # not there yet: what is linked against the libraries later (the doc tests)
        # finds them all from one build.
        for one in "${archives[@]}"; do
            built="$({ zstd -q -d -c "$one" | tar -xOf - --occurrence=1 release/.shared-build-tree; } 2>/dev/null || true)"
            if [ "$built" != "$tree" ]; then
                warn "the shared build $(basename "$one") is of tree '${built:-unknown}', the checkout is $tree: it is not used"
                exit 0
            fi
            zstd -q -d -c "$one" | tar -C "$scratch" --skip-old-files -xf -
        done
        if [ -e "$target/release" ]; then
            warn "$target/release exists already: the shared build is not used"
            exit 0
        fi
        find "$scratch/release" -print0 | xargs -0 touch -c -h -d '2020-01-02T00:00:00Z'
        mv "$scratch/release" "$target/release"
        pin_mtimes
        echo "unpacked the shared build of tree $tree (${#archives[@]} archives)"
        # Cargo has the last word. If it compiles a workspace crate here, the
        # build was not shared after all: the job is still right, only slow. -v makes it
        # say why (its "Dirty" lines); what it says of each fresh crate and of each command
        # it runs is left out.
        log="$scratch/cargo.log"
        CARGO_TERM_COLOR=never cargo test --release --workspace --all-features --no-run -v 2>&1 \
            | tee "$log" | { grep -vE '^ +(Fresh|Running) ' || true; }
        if grep -qE '^ +Compiling (giong|rest-api)' "$log"; then
            warn "cargo found the shared build out of date and compiled part of the workspace again: $(grep -m1 -oE 'Dirty .*' "$log" || echo 'it gave no reason')"
        fi
        ;;
esac
