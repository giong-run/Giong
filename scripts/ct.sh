#!/usr/bin/env bash
# Checks that giong's own cryptography (ML-KEM-768, SHA-3, ML-DSA's key
# generation, key loading and signing, X25519, and P-384's key generation,
# ECDH and signing, in src/pq of giong-tls and giong-quic), as the compiler
# built it, never decides on a secret: no branch or memory address computed
# from one (a conditional move is allowed: it takes the same time either
# way, and memcheck does not report one), and no division instruction,
# whose time depends on its operands.
#
#   scripts/ct.sh           the tests under memcheck and the scan, with the
#                           active compiler
#   scripts/ct.sh old       the same with Rust 1.88
#   scripts/ct.sh libs      the scan alone, on the libraries as the minimum
#                           supported compilers and cargo's own release
#                           profile build them
#   scripts/ct.sh versions  the toolchains `old` and `libs` need, one per line
#
# One line of source can become a division with one compiler and not with
# another (RustCrypto's ML-DSA, CVE-2026-22705, divided only at some
# optimisation levels), so the compiler is a variable here, as in CT-KAT
# (ePrint 2026/1418). CI and scripts/preflight.sh run all three forms: the
# stable compiler; Rust 1.88, the oldest that builds the tests (rcgen's
# dependencies need it) and the last that leaves out the AVX-512 copy of
# Keccak (build.rs); and `libs` for the compilers below that.
#
# 1. Builds each crate's unit tests with the release profile (`--release`:
#    the optimisations users get, fat LTO included), then runs the tests in
#    src/pq/ct.rs under Valgrind's memcheck. They mark the secret inputs
#    undefined; memcheck reports any decision taken on them, and the test
#    around it fails (ctgrind's method; see the comment at the top of ct.rs).
#    Two planted bugs, a branch and a table lookup on a secret, must be seen,
#    so a run that could not see one fails too.
# 2. Looks for div/idiv (x86_64) and udiv/sdiv (arm64) in every compiled
#    function of src/pq's ML-KEM, SHA-3, ML-DSA, X25519, P-384's secret half
#    and the ct tests (into which the rest is inlined), as in KyberSlash
#    (2024). Left out: ML-DSA
#    verification (`mldsa::verify*`), which handles nothing secret and
#    divides public lengths, and the other modules' unit tests.
#
#
# `libs` runs step 2 on each crate's library alone, built by the minimum
# compiler the crate supports (scripts/msrv.sh: 1.80 for giong-tls, 1.85 for
# giong-quic, neither of which can build the tests) and by the active one,
# with cargo's default release profile: no LTO and 16 codegen units, what a
# program that depends on giong gets unless its own profile says otherwise.
# Rust 1.80 compiled `N / len` in ML-DSA's inverse NTT for AVX2 to a `div`
# (of the public layer length, by a public constant), which the stable
# compiler folds: the loop now halves a counter instead.
#
# Needs valgrind and objdump. x86_64 and arm64 Linux only.
set -euo pipefail
cd "$(dirname "$0")/.."

# The oldest compiler that builds the tests (see above).
OLD=1.88.0
minimum=$(scripts/msrv.sh versions | sed -n 1p)
minimum_quic=$(scripts/msrv.sh versions | sed -n 2p)

case "${1:-}" in
  versions)
    printf '%s\n' "$OLD" "$minimum" "$minimum_quic"
    exit 0 ;;
  old)
    # A target directory of its own, so that the two compilers do not
    # rebuild each other's work.
    RUSTUP_TOOLCHAIN="$OLD" CARGO_TARGET_DIR=target/ct-old exec "$0" ;;
  ""|libs) ;;
  *) echo "usage: scripts/ct.sh [old|libs|versions]" >&2; exit 2 ;;
esac

command -v objdump >/dev/null || { echo "objdump is not installed (binutils)" >&2; exit 2; }
case "$(uname -m)" in
  x86_64) DIVS='(div|idiv)[bwlq]?' ;;
  aarch64) DIVS='(udiv|sdiv)' ;;
  *) echo "constant-time check: only x86_64 and arm64 are supported" >&2; exit 2 ;;
esac

# Prints the division instructions in the functions of `$2`'s src/pq that
# handle secrets, as compiled in the file `$1`.
divisions() {
  objdump -d --no-show-raw-insn -C "$1" | awk -v lib="$2" -v divs="$DIVS" '
    /^[0-9a-f]+ <.*>:$/ {
      fn = $0
      watched = (index(fn, lib "::pq::mlkem::") || index(fn, lib "::pq::sha3::") \
        || index(fn, lib "::pq::mldsa::") || index(fn, lib "::pq::mldsa_sign::") \
        || index(fn, lib "::pq::x25519::") \
        || index(fn, lib "::pq::p384::secret::") \
        || (index(fn, lib "::pq::ct::tests::") && !index(fn, "count_a_taken_branch")))
      if (index(fn, lib "::pq::mldsa::verify") \
          || (index(fn, "::tests::") && !index(fn, lib "::pq::ct::tests::")))
        watched = 0
      next
    }
    watched && $0 ~ ("\t" divs "[ \t]") { print fn ": " $0 }'
}

status=0

if [ "${1:-}" = libs ]; then
  active=$(rustc --version | awk '{print $2}')
  for pair in "giong-tls $minimum" "giong-quic $minimum_quic" "giong-tls $active" "giong-quic $active"; do
    read -r crate toolchain <<<"$pair"
    lib="${crate//-/_}"
    echo "== $crate: division instructions in src/pq, the library as Rust $toolchain builds it"
    # A target directory of its own: another profile and other compilers
    # than the rest of the tree is built with.
    rlib=$(RUSTUP_TOOLCHAIN="$toolchain" CARGO_TARGET_DIR=target/ct-libs \
      CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
      cargo build --release -p "$crate" --lib --message-format=json 2>/dev/null \
      | python3 -c '
import json, sys
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == sys.argv[1]:
        print(next(f for f in m["filenames"] if f.endswith(".rlib")))' "$lib") || rlib=
    if [ -z "$rlib" ]; then
      echo "$crate: the library was not built with Rust $toolchain (is the toolchain installed?)" >&2
      exit 1
    fi
    # A library with no code of src/pq in it would pass whatever it holds.
    # (`grep -c` reads to the end: `-q` would close the pipe on objdump.)
    if [ "$(objdump -d --no-show-raw-insn -C "$rlib" | grep -c "<${lib}::pq::mlkem::")" -eq 0 ]; then
      echo "$crate: no compiled function of src/pq in $rlib" >&2
      exit 1
    fi
    found=$(divisions "$rlib" "$lib")
    if [ -n "$found" ]; then
      echo "$found"
      echo "$crate: a division in ML-KEM, SHA-3, ML-DSA, X25519 or P-384 (its time depends on its operands)" >&2
      status=1
    else
      echo "none"
    fi
  done
  [ "$status" -eq 0 ] && echo "constant-time check of the libraries: clean"
  exit "$status"
fi

command -v valgrind >/dev/null || { echo "valgrind is not installed" >&2; exit 2; }

for crate in giong-tls giong-quic; do
  lib="${crate//-/_}"
  bin=$(cargo test --release -p "$crate" --lib --no-run --message-format=json 2>/dev/null \
    | python3 -c '
import json, sys
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") \
            and m["target"]["kind"] == ["lib"]:
        print(m["executable"])')
  if [ -z "$bin" ]; then
    echo "$crate: the test binary was not built" >&2
    cargo test --release -p "$crate" --lib --no-run >&2 || true
    exit 1
  fi

  echo "== $crate: src/pq/ct.rs under memcheck, built by $(rustc --version | cut -d' ' -f1-2) ($bin)"
  # One test at a time: each counts the reports made while it runs.
  log=$(mktemp)
  if valgrind -q --error-limit=no "$bin" pq::ct:: --test-threads=1 >"$log" 2>&1; then
    grep -E '^test |^test result' "$log"
  else
    cat "$log"
    echo "$crate: a constant-time test failed (the reports above say where)" >&2
    status=1
  fi
  if ! grep -q 'test result: ok. 12 passed' "$log"; then
    echo "$crate: expected the 12 tests of src/pq/ct.rs to run and pass" >&2
    status=1
  fi
  rm -f "$log"

  echo "== $crate: division instructions in src/pq"
  found=$(divisions "$bin" "$lib")
  if [ -n "$found" ]; then
    echo "$found"
    echo "$crate: a division in ML-KEM, SHA-3, ML-DSA or X25519 (its time depends on its operands)" >&2
    status=1
  else
    echo "none"
  fi
done

[ "$status" -eq 0 ] && echo "constant-time check: clean"
exit "$status"
