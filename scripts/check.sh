#!/usr/bin/env bash
# Verification beyond a plain `cargo test`.
#
#   scripts/check.sh test       release tests, repeated (default 5 rounds;
#                               the doctests in the first round only), then
#                               those of QUIC and HTTP/3 on the other QUIC
#                               engine (so do `fallback` and `epoll`)
#   scripts/check.sh fallback   the same tests on the io_uring of older kernels:
#                               without the optional io_uring features
#                               (GIONG_IO_URING_OFF=all, as on 6.1 to 6.11), then
#                               also on the setup tiers of kernels older than 6.1
#                               (COOP_TASKRUN, with every stream receive
#                               single-shot as on a saturated worker; no flags),
#                               then on the epoll driver
#                               (GIONG_DRIVER=epoll)
#   scripts/check.sh fallback <tier>
#                               one of those four only: no-features, coop, basic
#                               or epoll (CI runs them side by side); or sandbox:
#                               every runtime in a best-effort sandbox
#                               (GIONG_SANDBOX=read-write), so that an io_uring
#                               operation without its rule in src/sandbox/linux.rs
#                               fails; or lifo: every runtime with
#                               Builder::lifo_slot on (GIONG_LIFO_SLOT=1) unless
#                               its builder turns it off
#   scripts/check.sh epoll      the tests on the epoll driver only
#   scripts/check.sh seccomp    the tests with io_uring blocked as in Docker's
#                               default seccomp profile (scripts/no-io-uring.py),
#                               so that giong falls back to epoll by itself
#   scripts/check.sh tsan       all tests under ThreadSanitizer (needs nightly
#                               with the rust-src component); `tsan flate` those
#                               of giong-flate only, `tsan "all but flate"` the
#                               others, which CI runs side by side
#   scripts/check.sh asan       all tests under AddressSanitizer and
#                               LeakSanitizer (needs nightly with the rust-src
#                               component): reads and writes out of bounds or
#                               after free, double frees, leaks
#   scripts/check.sh loom       model-check the wake-up handshakes (src/notify.rs,
#                               the oneshot channel, the waiting primitives of giong::sync,
#                               a socket's waiting futures in src/net/seats.rs)
#                               with loom, then run the same race on this CPU
#   scripts/check.sh kani       prove the unsafe core with the Kani model checker
#                               (`cargo install --locked kani-verifier --version
#                               0.68.0 && cargo kani setup`): the slab, the
#                               receive buffer pool, KernelBox and the lifetime
#                               of an io_uring operation (docs/kani.md)
#   scripts/check.sh verus      prove with Verus, for every input with no bound, what
#                               docs/verus.md lists (the ipc ring against any peer);
#                               checks that the proofs still mirror the code, and
#                               that each planted bug is rejected
#                               (`python3 scripts/verus.py install` first)
#   scripts/check.sh soak       connection churn for SOAK_SECS seconds (default 300),
#                               then checks for leaked descriptors, memory and
#                               driver state (tests/soak.rs); then the same over
#                               TLS, with kernel TLS where the tls module is
#                               loaded (giong-tls/tests/soak.rs); then HTTP/3,
#                               half of the time on each QUIC engine
#                               (giong-http/tests/h3_soak.rs). `soak runtime`,
#                               `soak tls` or `soak h3` runs one of the three
#   scripts/check.sh miri       the unit tests and the tests Miri can run, on the
#                               epoll driver, under Miri, which checks the unsafe
#                               code against Rust's memory and aliasing rules
#                               (needs nightly with the miri component); also
#                               giong-http's allocator and parsers and the
#                               database clients' read buffers. `miri lib`,
#                               `miri tests`, `miri crates`, `miri tls` or
#                               `miri flate` runs one of its five parts, as
#                               CI does
#   scripts/check.sh sim        the deterministic simulation (sim/README.md): its
#                               scenarios, months of simulated uptime, and this
#                               crate's tests on it without faults and then with
#                               loopback faults for SIM_SEEDS seeds (default 3)
#   scripts/check.sh sim-long   years of simulated uptime under hostile faults:
#                               the hostile soak (sim/tests/soak.rs) for
#                               SIM_LONG_SEEDS seeds (default 1200) from seed
#                               SIM_LONG_FROM (default 0), SIM_LONG_DAYS
#                               (default 3650) split over every seed, one
#                               process per CPU; a failure prints its seed
#   scripts/check.sh all        everything above except seccomp, asan, soak, miri, kani, verus, sim and sim-long
#
# ROUNDS=n changes how often each test binary is repeated (see round_targets);
# ROUND_LIST="2 3" runs only those of the n, so that CI spreads the rounds of
# one suite over jobs side by side.
# TEST_JOBS=n runs n test binaries at once in `test`, `fallback` and `epoll`
# (scripts/side-by-side.py); 1, as `cargo test` does it, is the default.
# GIONG_TEST_EXPECT_DRIVER=io_uring (as CI sets it) makes the tests fail where
# giong would not choose io_uring by itself, instead of testing epoll only.
set -euo pipefail
cd "$(dirname "$0")/.."
ROUNDS="${ROUNDS:-5}"
ROUND_LIST="${ROUND_LIST:-$(seq -s ' ' 1 "$ROUNDS")}"
TEST_JOBS="${TEST_JOBS:-1}"
# What runs on either QUIC engine, whichever the environment names.
QUIC_TESTS=(--test parity --test route --test 'h3*')

# What round `$1` runs beside `cargo test`'s other arguments: every target in
# the first round, the test targets only (`--tests`: the libraries' and
# binaries' unit tests and the integration tests) in the rounds after it. The
# doctests run once: rustdoc compiles each of them again on every run, which
# took 4 of the 9 minutes of every round on a CI runner (merge queue run
# 49327463459: 240 s of each round for the 276 doctests of 17 crates), and a
# repeat of a documentation example finds nothing that its first run did not.
round_targets() {
    if [ "$1" -gt 1 ]; then
        echo --tests
    fi
}

# The same round with TEST_JOBS test binaries running at once. In the first round also
# what `cargo test` does beside running them: it builds the examples and runs the doc
# tests, which rustdoc runs side by side already.
side_by_side() {
    local all=(--release --quiet --workspace --all-features)
    if [ "$1" -eq 1 ]; then
        cargo test "${all[@]}" --no-run
    fi
    python3 scripts/side-by-side.py --jobs "$TEST_JOBS" -- "${all[@]}" --tests
    if [ "$1" -eq 1 ]; then
        cargo test "${all[@]}" --doc
    fi
}

repeat_tests() {
    local label="$1"
    for round in $ROUND_LIST; do
        # With the time: in a log cut short, it tells a round that hangs from
        # rounds that are slow.
        echo "== $label: round $round/$ROUNDS ($(date -u +%H:%M:%S) UTC)"
        if [ "$TEST_JOBS" -gt 1 ]; then
            side_by_side "$round"
            continue
        fi
        # shellcheck disable=SC2046 # an empty word list or one flag
        cargo test --release --quiet --workspace --all-features $(round_targets "$round")
    done
    quinn_proto "$label"
}

# QUIC and HTTP/3 once more on quinn-proto: the tests of the public API,
# which run on giong's own QUIC engine otherwise. A name of no engine is
# refused (giong-quic/src/engine.rs), so none of this can run on the other one
# unseen. `--workspace` for the features, so that nothing is built again.
quinn_proto() {
    echo "== $1, quinn-proto ($(date -u +%H:%M:%S) UTC)"
    GIONG_QUIC_ENGINE=quinn cargo test --release --quiet --workspace --all-features \
        "${QUIC_TESTS[@]}"
    # The HTTP/3 server's and client's own tests are in the library.
    GIONG_QUIC_ENGINE=quinn cargo test --release --quiet --workspace --all-features --lib h3
    GIONG_QUIC_ENGINE=quinn cargo test --release --quiet --workspace --all-features \
        --test echo --test attacks -- --skip h1:: --skip h2:: --skip files::
}

run_test() {
    repeat_tests "default ring"
}

run_fallback() {
    case "$1" in
        no-features) GIONG_IO_URING_OFF=all repeat_tests "io_uring without optional features" ;;
        # The coop tier also arms every stream receive single-shot, the way a
        # saturated worker does (GIONG_RECV_MODE, src/driver/uring.rs).
        coop) GIONG_IO_URING_OFF=all GIONG_RING_TIER=coop GIONG_RECV_MODE=single repeat_tests "ring tier 'coop', single-shot receives" ;;
        basic) GIONG_IO_URING_OFF=all GIONG_RING_TIER=basic repeat_tests "ring tier 'basic'" ;;
        epoll) run_epoll ;;
        sandbox) GIONG_SANDBOX=read-write repeat_tests "sandbox (read-write)" ;;
        lifo) GIONG_LIFO_SLOT=1 repeat_tests "Builder::lifo_slot on" ;;
        all)
            for tier in no-features coop basic epoll sandbox lifo; do
                run_fallback "$tier"
            done
            ;;
        *) echo "usage: $0 fallback [no-features|coop|basic|epoll|sandbox|lifo]" >&2; exit 2 ;;
    esac
}

run_epoll() {
    GIONG_DRIVER=epoll repeat_tests "epoll driver"
}

run_seccomp() {
    # Built once first, so that each round only runs the tests.
    cargo test --release --quiet --workspace --all-features --no-run
    for round in $(seq 1 "$ROUNDS"); do
        echo "== io_uring blocked by seccomp: round $round/$ROUNDS"
        # shellcheck disable=SC2046 # an empty word list or one flag
        env -u GIONG_DRIVER GIONG_TEST_EXPECT_DRIVER=epoll python3 scripts/no-io-uring.py \
            cargo test --release --quiet --workspace --all-features $(round_targets "$round")
    done
}

run_tsan() {
    local packages target
    case "$1" in
        all) packages=(--workspace) ;;
        flate) packages=(-p giong-flate) ;;
        "all but flate") packages=(--workspace --exclude giong-flate) ;;
        *) echo "unknown part for tsan: $1 (all, flate, \"all but flate\")" >&2; exit 2 ;;
    esac
    target="$(rustc -vV | sed -n 's/^host: //p')"
    # TSan queues an asynchronous signal until the receiving thread next calls
    # an intercepted libc function. giong's threads sit in raw io_uring_enter
    # and futex syscalls, so the SIGTERM handler would never run and the test
    # would hang. It runs in every non-sanitizer job instead. The handler
    # itself still runs under TSan in
    # sigterm_delivered_to_a_thread_outside_the_runtime_shuts_it_down, whose
    # signal goes to a thread sleeping in nanosleep, which TSan intercepts.
    local skip=(--skip sigterm_triggers_a_graceful_shutdown --skip sigterm_still_works_after_worker_0_returned
        --skip a_second_signal_ends_a_process_whose_shutdown_hangs)
    # `--cfg giong_tsan` makes giong close sockets with close(2) instead of
    # IORING_OP_CLOSE, which TSan cannot see (see Driver::close_fd).
    # allocator_may_return_null: TSan's malloc aborts the process on a request
    # over 1 TiB instead of failing it as the system allocator does, and the
    # fs test of #296 asks for 2^60 bytes through try_reserve.
    # scripts/tsan.supp: races inside SQLite's WAL index that are there by
    # design (#742), suppressed by SQLite's function names only.
    # compiler_builtins is left uninstrumented, as libgcc is in a C program.
    # -Zbuild-std builds it with the rest of the standard library, and since
    # its exported aarch64 outline atomics (`__aarch64_swp1_acq` and the like)
    # are Rust wrappers, they get TSan's function entry hook too. The
    # TSan runtime calls them itself while it starts, before its shadow memory
    # exists, so every test binary on Linux arm64 died at once with SIGSEGV in
    # __tsan::TraceSwitchPart (seen on nightly 2026-12-02; rust-lang/rust#166163).
    # The flags apply to that one crate only (-Zprofile-rustflags); on x86_64
    # nothing calls into it early.
    local builtins='["-Cllvm-args=-tsan-instrument-func-entry-exit=false",
        "-Cllvm-args=-tsan-instrument-memory-accesses=false", "-Cllvm-args=-tsan-instrument-atomics=false"]'
    sanitized() {
        RUSTFLAGS="-Zsanitizer=thread --cfg giong_tsan" \
        TSAN_OPTIONS="halt_on_error=1 allocator_may_return_null=1 suppressions=$PWD/scripts/tsan.supp" \
        CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/tsan" \
            cargo +nightly test -Zbuild-std -Zprofile-rustflags \
            --config "profile.dev.package.compiler_builtins.rustflags=$builtins" \
            --config "profile.test.package.compiler_builtins.rustflags=$builtins" \
            --target "$target" "$@" --quiet "${packages[@]}" --all-features \
            --no-fail-fast -- "${skip[@]}"
    }
    for round in $(seq 1 "$ROUNDS"); do
        echo "== ThreadSanitizer ($1): round $round/$ROUNDS"
        sanitized --tests
    done
    if [ "$1" != flate ]; then
        echo "== ThreadSanitizer: QUIC on quinn-proto"
        GIONG_QUIC_ENGINE=quinn sanitized "${QUIC_TESTS[@]}" --test echo
    fi
}

run_asan() {
    local target
    target="$(rustc -vV | sed -n 's/^host: //p')"
    # many_clients_at_once_do_not_grow_the_process measures the process's
    # resident memory, which ASan inflates on purpose (freed memory is held
    # in quarantine so that a use after free is caught).
    local skip=(--skip many_clients_at_once_do_not_grow_the_process)
    # allocator_may_return_null: ASan's malloc aborts the process on a request
    # over 1 TiB instead of failing it as the system allocator does, and the
    # fs test of #296 asks for 2^60 bytes through try_reserve.
    # scripts/lsan.supp: the tests that leak on purpose (Box::leak for the
    # 'static data an API takes); any other leak fails the run.
    # One round: the sanitizer finds what a test reaches, repeating adds
    # little (TSan repeats because races depend on timing).
    # The suppressions name functions, so LeakSanitizer must be able to turn
    # addresses into names: without llvm-symbolizer every frame is a bare
    # address, no suppression matches, and each test that leaks on purpose
    # fails the run.
    local symbolizer
    symbolizer="${ASAN_SYMBOLIZER_PATH:-$(command -v llvm-symbolizer || true)}"
    if [ -z "$symbolizer" ]; then
        symbolizer="$(ls -d /usr/lib/llvm-*/bin/llvm-symbolizer 2>/dev/null | sort -V | tail -n 1)"
    fi
    if [ -z "$symbolizer" ] || [ ! -x "$symbolizer" ]; then
        echo "llvm-symbolizer is not installed (apt install llvm), and LeakSanitizer needs it" \
            "to match scripts/lsan.supp; or set ASAN_SYMBOLIZER_PATH" >&2
        exit 2
    fi
    echo "== AddressSanitizer + LeakSanitizer (symbolizer: $symbolizer)"
    # `--cfg giong_asan`: the attack suites skip their CPU bounds (ASan makes
    # every access several times slower).
    sanitized() {
        RUSTFLAGS="-Zsanitizer=address --cfg giong_asan" \
        ASAN_SYMBOLIZER_PATH="$symbolizer" \
        ASAN_OPTIONS="allocator_may_return_null=1 detect_leaks=1" \
        LSAN_OPTIONS="suppressions=$PWD/scripts/lsan.supp print_suppressions=0" \
        CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/asan" \
            cargo +nightly test -Zbuild-std --target "$target" "$@" --quiet --workspace --all-features \
            --no-fail-fast -- "${skip[@]}"
    }
    sanitized --tests
    echo "== AddressSanitizer + LeakSanitizer: QUIC on quinn-proto"
    GIONG_QUIC_ENGINE=quinn sanitized "${QUIC_TESTS[@]}" --test echo
}

run_loom() {
    echo "== loom models"
    RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom" \
        cargo test --release --quiet --lib notify
    RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom" \
        cargo test --release --quiet --lib sync::oneshot
    RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom" \
        cargo test --release --quiet --lib sync::loom_models
    RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom" \
        cargo test --release --quiet --lib taskbox::models
    RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom" \
        cargo test --release --quiet --lib net::seats::models
    echo "== lost wake-up race on real hardware"
    cargo test --release --quiet --test wake -- --ignored
}

run_soak() {
    # One after the other, each for SOAK_SECS: the first two use every core.
    local which="$1"
    if [ "$which" = all ] || [ "$which" = runtime ]; then
        echo "== soak for ${SOAK_SECS:-300} s"
        GIONG_SOAK_SECS="${SOAK_SECS:-300}" cargo test --release --quiet -p giong --test soak -- --ignored --nocapture
    fi
    if [ "$which" = all ] || [ "$which" = tls ]; then
        echo "== TLS soak for ${SOAK_SECS:-300} s"
        GIONG_SOAK_SECS="${SOAK_SECS:-300}" cargo test --release --quiet -p giong-tls --all-features --test soak -- --ignored --nocapture
    fi
    if [ "$which" = all ] || [ "$which" = h3 ]; then
        for engine in "" quinn; do
            echo "== HTTP/3 soak on ${engine:-the default} QUIC engine for $((${SOAK_SECS:-300} / 2)) s"
            GIONG_QUIC_ENGINE="$engine" GIONG_SOAK_SECS="$((${SOAK_SECS:-300} / 2))" \
                cargo test --release --quiet -p giong-http --all-features \
                --test h3_soak -- --ignored --nocapture
        done
    fi
}

run_miri() {
    # Miri cannot run io_uring, so the epoll driver; it reads and writes real
    # files (isolation off); the blocking threads may outlive a test (leaks
    # ignored); and it would otherwise make reads short at random, which the
    # tests check exactly.
    export GIONG_DRIVER=epoll
    export MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks -Zmiri-no-short-fd-operations"
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/miri"
    # Five parts of 6 to 9 minutes each on a usual runner, which CI runs side
    # by side: one job held them all and took 43 to 69 minutes (2026-12-10),
    # past its 75 on a slow runner.
    case "$1" in
        lib) miri_lib ;;
        tests) miri_tests ;;
        crates) miri_crates ;;
        tls) miri_tls ;;
        flate) miri_flate ;;
        all) miri_lib; miri_tests; miri_crates; miri_tls; miri_flate ;;
        *) echo "usage: $0 miri [lib|tests|crates|tls|flate]" >&2; exit 2 ;;
    esac
}

# giong's unit tests, with the allocator-api feature's arena among them.
miri_lib() {
    echo "== Miri: unit tests"
    cargo +nightly miri test --quiet --lib
    echo "== Miri: the arena (allocator-api)"
    cargo +nightly miri test --quiet --lib --features allocator-api -- arena::
}

# giong's test files whose tests Miri can mostly run; the rest of their
# tests are marked `#[cfg_attr(miri, ignore = "why")]`. Miri has no sendmsg,
# SO_REUSEPORT or Unix sockets, so the network tests stay out, except for the
# file test in cancel.rs.
miri_tests() {
    local files=(fs executor channels sync_wait waker_drop waits observe time multi task) file
    for file in "${files[@]}"; do
        echo "== Miri: tests/$file.rs"
        cargo +nightly miri test --quiet --test "$file"
    done
    echo "== Miri: tests/local_channels.rs"
    cargo +nightly miri test --quiet --test local_channels --features unstable-local-sync
    echo "== Miri: tests/cancel.rs (files)"
    cargo +nightly miri test --quiet --test cancel -- --exact a_dropped_open_closes_the_descriptor_it_produced
}

# The unsafe code of the other crates that Miri can reach without vector
# code: giong-http's pooled allocator for connection futures (heap.rs), the
# parsers on the request path and an HTTP/2 connection in memory, and the
# database clients' read buffers, which lend their spare capacity to the
# kernel (IoBufMut), and their rows in giong's arena (allocator-api). Only the
# unit tests of those modules: the others open sockets or call ring's
# assembly, which Miri cannot run (an unsupported call aborts the whole test
# binary).
miri_crates() {
    echo "== Miri: giong-http (allocator, parsers)"
    cargo +nightly miri test --quiet -p giong-http --lib -- \
        heap:: chunked:: parse:: trailers:: h2::hpack h2::frame h3::qpack h3::frame client::decode \
        a_write_under_way_is_not_borrowed
    echo "== Miri: giong-postgres, giong-mysql (read buffers)"
    cargo +nightly miri test --quiet -p giong-postgres --lib -- connect::
    cargo +nightly miri test --quiet -p giong-mysql --lib -- connect::
    echo "== Miri: giong-postgres, giong-mysql (rows in the arena, allocator-api)"
    cargo +nightly miri test --quiet -p giong-postgres --lib --features allocator-api -- row::
    cargo +nightly miri test --quiet -p giong-mysql --lib --features allocator-api -- row::
}

# giong-tls' post-quantum code, built for each vector extension it uses.
miri_tls() {
    # giong-tls' own ML-KEM-768, ML-DSA verification and SHA-3: the
    # volatile writes that wipe secrets, and on x86-64 the code for AVX2 and
    # AVX-512VL. Miri answers
    # `is_x86_feature_detected!` from the features the build switches on, so
    # that code only runs in the second and third passes.
    local pq=(pq::sha3 pq::tests::wiping pq::mlkem::tests::both_codes pq::mlkem::tests::samples
        pq::mlkem::tests::wide pq::mldsa::tests::the_inverse pq::mldsa::tests::wide
        mldsa_referee::one_signature)
    echo "== Miri: giong-tls (ML-KEM-768, ML-DSA and SHA-3)"
    cargo +nightly miri test --quiet -p giong-tls --lib -- "${pq[@]}"
    if [ "$(uname -m)" = x86_64 ]; then
        echo "== Miri: giong-tls (ML-KEM-768, ML-DSA and SHA-3, the code for AVX2)"
        RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+avx2,+bmi1,+bmi2" \
            CARGO_TARGET_DIR="$CARGO_TARGET_DIR/avx2" \
            cargo +nightly miri test --quiet -p giong-tls --lib -- "${pq[@]}"
        # Keccak on four states has a third copy, compiled for AVX-512VL
        # where the compiler can (giong-tls/build.rs).
        echo "== Miri: giong-tls (SHA-3, the code for AVX-512VL)"
        RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+avx2,+bmi1,+bmi2,+avx512f,+avx512vl" \
            CARGO_TARGET_DIR="$CARGO_TARGET_DIR/avx512" \
            cargo +nightly miri test --quiet -p giong-tls --lib -- pq::sha3
    fi
}

# giong-flate's checksums: the vector code, the crate's only unsafe, for
# PCLMULQDQ (CRC-32) and AVX2 (Adler-32), then for AVX-512 (VPCLMULQDQ,
# AVX512-VNNI).
miri_flate() {
    if [ "$(uname -m)" = x86_64 ]; then
        echo "== Miri: giong-flate (checksums, the code for PCLMULQDQ and AVX2)"
        RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+pclmulqdq,+ssse3,+sse4.1,+avx2" \
            CARGO_TARGET_DIR="$CARGO_TARGET_DIR/flate-avx2" \
            cargo +nightly miri test --quiet -p giong-flate --lib -- checksum
        echo "== Miri: giong-flate (checksums, the code for AVX-512)"
        RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+pclmulqdq,+ssse3,+sse4.1,+avx2,+avx512f,+avx512bw,+avx512vl,+avx512vnni,+vpclmulqdq" \
            CARGO_TARGET_DIR="$CARGO_TARGET_DIR/flate-avx512" \
            cargo +nightly miri test --quiet -p giong-flate --lib -- checksum
    fi
}

run_sim() {
    (
        cd sim
        echo "== sim: fmt and clippy"
        cargo fmt --check
        cargo clippy --quiet --release --all-targets -- -D warnings
        echo "== sim: scenarios, long runs, this crate's tests without faults"
        local log
        log="$(mktemp)"
        if ! cargo test --release -- --nocapture >"$log" 2>&1; then
            tail -n 200 "$log"
            exit 1
        fi
        # How much simulated time this run covered.
        grep -E '^soak:' "$log"
        rm -f "$log"
        for seed in $(seq 1 "${SIM_SEEDS:-3}"); do
            echo "== sim: this crate's tests with loopback faults, seed $seed"
            GIONG_SIM_FAULTS=loopback GIONG_SIM_SEED="$seed" cargo test --release --quiet --test suite
        done
    )
}

run_sim_long() {
    (
        cd sim
        local seeds="${SIM_LONG_SEEDS:-1200}" from="${SIM_LONG_FROM:-0}"
        local days="${SIM_LONG_DAYS:-3650}" jobs bin dir
        jobs="$(nproc)"
        bin="$(cargo test --release --test soak --no-run --message-format=json |
            jq -r 'select(.reason == "compiler-artifact" and .target.name == "soak") | .executable')"
        dir="$(mktemp -d)"
        echo "== sim-long: seeds $from to $((from + seeds - 1)), $((days / 7)) simulated days each, $jobs processes"
        local per=$(((seeds + jobs - 1) / jobs)) i pids=() failed=0
        for ((i = 0; i < jobs; i++)); do
            local start=$((from + i * per)) n=$per
            if ((start + n > from + seeds)); then n=$((from + seeds - start)); fi
            ((n > 0)) || continue
            GIONG_SIM_SOAK_DAYS="$days" GIONG_SIM_SEEDS="$n" GIONG_SIM_SEED_FROM="$start" \
                "$bin" --exact days_of_uptime_under_hostile_faults --nocapture >"$dir/$i.log" 2>&1 &
            pids+=("$!:$i")
        done
        for p in "${pids[@]}"; do
            if ! wait "${p%%:*}"; then
                failed=1
                echo "== sim-long: process ${p##*:} failed:"
                tail -n 200 "$dir/${p##*:}.log"
            fi
        done
        grep -h -E '^soak:' "$dir"/*.log || true
        rm -rf "$dir"
        exit "$failed"
    )
}

run_kani() {
    # Every `#[kani::proof]` in the core crate; each one's module docs say
    # what it proves and within which bounds. Kani compiles with its own
    # nightly and sets `cfg(kani)`, which the proofs live under.
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/kani"
    # The operation lifecycle proof alone: next to another proof it can
    # exhaust a 16 GB machine. The others in parallel with KANI_JOBS.
    cargo kani --lib -p giong --output-format terse --harness driver::uring::proofs
    cargo kani --lib -p giong --output-format terse ${KANI_JOBS:+-j "$KANI_JOBS"} \
        --harness slab::proofs --harness kbox::proofs --harness buf::proofs
}

run_verus() {
    python3 scripts/verus.py all
}

case "${1:-all}" in
    test) run_test ;;
    fallback) run_fallback "${2:-all}" ;;
    epoll) run_epoll ;;
    seccomp) run_seccomp ;;
    tsan) run_tsan "${2:-all}" ;;
    asan) run_asan ;;
    loom) run_loom ;;
    soak)
        case "${2:-all}" in
            all | runtime | tls | h3) run_soak "${2:-all}" ;;
            *) echo "usage: $0 soak [runtime|tls|h3]" >&2; exit 2 ;;
        esac
        ;;
    miri) run_miri "${2:-all}" ;;
    kani) run_kani ;;
    verus) run_verus ;;
    sim) run_sim ;;
    sim-long) run_sim_long ;;
    all) run_test; run_fallback all; run_tsan all; run_loom ;;
    *) echo "usage: $0 [test|fallback|epoll|seccomp|tsan|asan|loom|soak [runtime|tls|h3]|miri [lib|tests|crates|tls|flate]|kani|sim|sim-long|all]" >&2; exit 2 ;;
esac
echo "ok"
