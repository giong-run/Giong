#!/usr/bin/env bash
# Checks that giong's own cryptography (ML-KEM-768, SHA-3, ML-DSA's key
# generation, key loading and signing, X25519, and P-384's key generation,
# ECDH and signing, in src/pq of giong-tls and giong-quic), as the compiler
# built it, never decides on a secret: no branch or memory address computed
# from one (a conditional move is allowed: it takes the same time either
# way, and memcheck does not report one), and no division instruction,
# whose time depends on its operands.
#
#   scripts/ct.sh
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
# Needs valgrind and objdump. x86_64 and arm64 Linux only.
set -euo pipefail
cd "$(dirname "$0")/.."

command -v valgrind >/dev/null || { echo "valgrind is not installed" >&2; exit 2; }
command -v objdump >/dev/null || { echo "objdump is not installed (binutils)" >&2; exit 2; }
case "$(uname -m)" in
  x86_64) DIVS='(div|idiv)[bwlq]?' ;;
  aarch64) DIVS='(udiv|sdiv)' ;;
  *) echo "constant-time check: only x86_64 and arm64 are supported" >&2; exit 2 ;;
esac

status=0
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

  echo "== $crate: src/pq/ct.rs under memcheck ($bin)"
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
  found=$(objdump -d --no-show-raw-insn -C "$bin" | awk -v lib="$lib" -v divs="$DIVS" '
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
    watched && $0 ~ ("\t" divs "[ \t]") { print fn ": " $0 }')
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
