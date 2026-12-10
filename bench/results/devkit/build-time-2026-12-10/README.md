# Build time of the projects `giong new` writes, 2026-12-10

How long a project scaffolded by `giong new` takes to build (clean debug, incremental
after an edit, clean release), why, and what shortens it. Base: `main` at ef4b8f70
(giong 1.6.17).

## Machine and method

- Shared cloud container, 4 vCPU (Intel Xeon @ 2.30GHz), 15 GB, Linux 6.18.44, Rust
  1.100.1 (rust-lld is the default linker), gcc 13.3. Other agents built on the same
  machine: the load average is in every CSV line (column 5) and in the tables. The
  numbers in the tables below come from the quietest runs (load 2-3); the earlier runs at
  load 5-13 are kept in `data/` and agree on every conclusion.
- Projects: `giong new <name> --no-git` with the CLI built from this checkout, for
  `web` + SQLite (the default), `--db none`, `--db postgres`, `--db postgres,redis --tls`,
  `--template grpc` and `--template worker --db postgres`, each with a
  `[patch.crates-io]` entry for every giong crate pointing at the checkout.
- Cargo builds path dependencies incrementally and crates from crates.io not, so a patched
  project would build slower and fill twice the disk of a real one.
  `registry-like.toml` (passed with `--config`) turns incremental off for the patched
  crates: the patched build then matches the crates.io one (web + SQLite: 168 MB
  target dir here, 163 MB in the crates.io baseline). The template's dev profile against
  Cargo's default was measured in [../template-profile/](../template-profile/), on path
  dependencies (incremental on), hence its larger target directory.
- `measure.sh` times one round: `clean` (empty target dir, `cargo build`), `noop`
  (nothing changed), `lib` (a string literal in a handler of `src/lib.rs` changed),
  `main` (a string literal in `src/main.rs` changed), `release` (empty target dir,
  `cargo build --release`). `run_templates.sh` interleaves the templates round by round,
  `ab.sh` interleaves settings (each with its own target dir), `ab_projects.sh` two
  copies of a project patched to two checkouts. `summarize.py` prints median, min and max.
- Critical path: `critical_path.py` reads a `cargo build --timings` report (the
  `UNIT_DATA` saved in `timings/*.json`). Cargo records which unit released which
  (`unblocked_units` at the end of a unit, `unblocked_rmeta_units` when its metadata is
  out, for pipelined crates); walking back from the unit that ends last, always to the
  releasing unit that released latest, gives the chain the build actually waited on.
- Diagnosis, not measurement: `-Ztime-passes` and `-Zself-profile` through
  `RUSTC_BOOTSTRAP=1` on the stable compiler (`time-passes-wrapper.sh` applies it to one
  crate inside a normal incremental build), and `cargo llvm-lines`.

## Per template (dev profile as the template writes it)

`data/baseline-dev-2.csv`, 5 rounds (10 for the edits), load 2.5-2.8; release
`data/baseline-release.csv`, 2 rounds, load 2.0-3.7. Crates: packages built, the
project included.

| Template | Crates (units) | Clean debug | Target | No-op | Edit lib.rs | Edit main.rs | Clean release |
|---|---|---|---|---|---|---|---|
| web + SQLite | 33 (52) | 10.16 s (9.58-10.33) | 168 MB | 61 ms | 487 ms (440-518) | 296 ms (254-375) | 59.5 s (59.2-59.8) |
| web, `--db none` | 19 (36) | 8.05 s (7.91-8.39) | 124 MB | 44 ms | 344 ms (319-402) | 243 ms (215-360) | 21.0 s (19.8-22.1) |
| web, postgres | 34 (57) | 12.35 s (11.09-13.56) | 213 MB | 49 ms | 552 ms (499-619) | 364 ms (316-384) | 43.4 s (43.0-43.7) |
| web, postgres + redis + TLS | 35 (58) | 13.40 s (12.92-15.26) | 226 MB | 54 ms | 582 ms (523-798) | 381 ms (322-490) | 50.4 s (50.3-50.4) |
| grpc | 35 (54) | 13.01 s (11.96-14.60) | 204 MB | 44 ms | 461 ms (401-577) | 335 ms (261-523) | 38.6 s (38.3-38.8) |
| worker, postgres | 26 (41) | 10.81 s (10.70-11.44) | 174 MB | 39 ms | 416 ms (385-489) | 306 ms (288-394) | 38.2 s (37.0-39.3) |

## Critical paths (clean debug)

From `timings/baseline-*.json` (`timings/baseline-*.txt` has each chain in full). Times
are when each unit's output was needed by the next: its metadata for a library, its end
for a build script or for the binary's link.

- **web, `--db none`** (8.9 s): proc-macro2 → syn (1.7 s) → serde_derive (2.2 s) → serde →
  giong-json → giong-web → giong-mcp (1.7 s, to its end) → binary (0.5 s). The second
  chain, libc → giong (frontend 3.8 s of 4.3) → giong-http → giong-web, is as long within
  0.1 s: in other runs it is the one reported. Two things put serde_derive on it:
  `giong-json`'s `serde` feature depends on `serde`, and Cargo's feature unification gives
  that `serde` the application's `derive`, so giong-json waits for syn and
  serde_derive; and the template turns on giong-mcp's `web` feature, which makes
  giong-mcp wait for giong-web's metadata instead of starting beside it.
- **web + SQLite** (10.0 s): libc → giong (4.6 s) → giong-http → giong-web → giong-mcp →
  lib → binary. libsqlite3-sys's build script (gcc on the 9.6 MB amalgamation at -O0,
  5.5 s, from 2.5 s to 8.1 s) → rusqlite → lib runs beside it and is shorter by under a
  second; at load 3-6 it is the longer one (`timings/` of the first runs).
- **postgres, postgres + redis + TLS, worker, grpc** (10.5-14.2 s): cc (1.2-1.7 s, the
  crate) → ring's build script (C and assembly, 1.3-1.5 s) → ring → rustls-webpki →
  rustls (2.8-3.5 s) → giong-tls (2.6-3.9 s) → giong-postgres or giong-http → lib →
  binary. giong-postgres, giong-redis and giong-grpc (through giong-http's `client`
  feature) depend on giong-tls unconditionally, so TLS is on the path even without
  `--tls`; giong (4.3-5.5 s) finishes in parallel well before.
- **release, web + SQLite** (54.9 s, `timings/release-web-sqlite-base.json`): the
  libsqlite3-sys build script compiling SQLite at -O3 takes 41.4 s (from 2.1 s); every
  Rust crate is done by 13 s; then rusqlite, the lib and the binary (thin LTO, 9.8 s).
- **release, postgres** (44.3 s, `timings/release-web-pg.json`): the TLS chain as in
  debug, at -O3 (ring's build script 5.1 s, rustls 6.9 s, giong-tls 6.8 s), then the
  binary: 22.7 s, half the build (thin LTO and code generation of the whole program).

Answers to the questions asked:

- giong-http, giong-web and giong-mcp depend on no proc macro, no syn and no serde.
  giong-web's `serde` feature (which the web template turns on) pulls `serde` and
  giong-json's `serde` feature; nothing else of theirs does. serde_json and serde with
  `derive` come from the template's own code (`#[derive(Serialize, Deserialize)]`), the
  worker template's `serde_json` from its job parsing.
- giong has no default feature (every feature is off unless asked; the templates ask for
  none) and no build script. Its 4.3-5.5 s is volume: about 3,500 function bodies; in a
  self-profile, type checking 1.0 s, borrow checking 0.9 s, coherence 0.5 s, metadata
  0.6 s and code generation 1.2 s, with no item standing out. The frontend (3.5-4 s) is
  what the next crates wait for.
- giong-mcp is heavy for its size (4,660 lines, 257k lines of LLVM IR, 7,030 instances):
  giong-http's server is instantiated in it twice, for TCP and for Unix sockets (67k
  lines), and its `json!` schemas are 11k lines.
- In the application crate, giong-web's code generic over the state type (`Router::build`,
  the middleware futures) is about 3.5k of the lib's 41k LLVM IR lines (8%), and the
  async handlers' state machines are the application's own: monomorphisation in the user
  crate is not what an edit costs.

## Incremental rebuilds

A one-line edit of a handler in `src/lib.rs` (web + SQLite, 440-518 ms) rebuilds two
crates. With `-Ztime-passes` on the application crate only (wrapper overhead included,
load 3): the lib took 0.34 s (code generation 0.11 s, metadata for the binary 0.06 s,
type checking and coherence 0.07 s, monomorphisation 0.03 s, macro expansion 0.02 s),
then the binary 0.36 s, of which **linking 0.18 s** and code generation 0.08 s. Cargo
itself (the no-op build) is 40-60 ms. An edit of `main.rs` is the second half alone.

Settings tried on the edits (`data/ab-incr-web-sqlite.csv`, 5 rounds, 10 edits each, load
1.3):

| Setting | Edit lib.rs | Edit main.rs |
|---|---|---|
| template as it is | 444 ms (355-526) | 272 ms (239-362) |
| `-Clink-arg=-Wl,-O0` (lld without string merging) | 436 ms (366-494) | 239 ms (230-443) |
| `[profile.dev] debug = 0` (no file:line in backtraces) | 428 ms (362-533) | 255 ms (216-329) |

## Profile settings tried (clean and incremental, web + SQLite)

`data/ab-profile-web-sqlite.csv`, 5 rounds interleaved, load 5-7 (noisy; the clean build
spreads are wide, the conclusions are not close):

| Setting | Clean debug | Edit lib.rs | Edit main.rs |
|---|---|---|---|
| template as it is | 14.20 s (10.79-23.90) | 524 ms | 299 ms |
| `[profile.dev.build-override] opt-level = 1` | 24.81 s (23.62-31.75) | 464 ms | 288 ms |
| `[profile.dev.build-override] opt-level = 3` | 28.12 s (24.85-55.95) | 721 ms | 430 ms |
| `[profile.dev] split-debuginfo = "unpacked"` | 17.86 s (10.20-30.03) | 529 ms | 357 ms |
| `[profile.dev] debug = 0` | 13.23 s (10.23-18.54) | 439 ms | 262 ms |
| `[profile.dev.package."*"] opt-level = 1` | 41.91 s (30.74-44.80) | 573 ms | 278 ms |

- build-override's opt-level does not reach the C compiler (`OPT_LEVEL` for
  libsqlite3-sys's build script stays 0: checked with `CC_ENABLE_DEBUG_OUTPUT=1`); it
  makes syn, serde_derive and the build scripts slower to compile and buys nothing
  measurable at run time of the macros.
- `package."*"` opt-level 1 also compiles SQLite at -O1 (13.7-16.7 s alone).
- The template's profile (line tables for the project's crates, no debug information for
  dependencies, incremental on, rust-lld) is already the fastest of these that keeps
  file:line in backtraces. Not tried: `-Zshare-generics` and `-Zthreads` (nightly);
  `codegen-units` (no effect on incremental builds, which partition by module).

## SQLite

`sqlite-cc.sh` (gcc 13.3 with libsqlite3-sys 0.40's flags, 3 rounds, load 9-15):

| Level | Compile time | Object |
|---|---|---|
| -O0 | 4.9-5.7 s (load 6-7) | |
| -O1 | 13.7-16.7 s | 2.59 MB |
| -Os | 21.6-26.0 s | 2.31 MB |
| -O2 | 30.0-35.4 s | 2.71 MB |
| -O3 | 43.5-52.2 s | 3.26 MB |

clang 18 at -O0: 1.8-3.0 s against gcc's 5.1-5.6 s in the same interleaved runs.

Run time (`sqlite-speed.c`: 200k inserts in a transaction, 200k point reads by key, 100k
by unique index, 20 `GROUP BY` scans, 100k updates; CPU seconds, 5 rounds,
`data/sqlite-speed.txt`): -O3 1.217 s (1.140-1.272), -O2 1.235 s (1.158-1.869),
-Os 1.326 s, -O1 1.370 s.

Clean release build, web + SQLite (`data/ab-release-web-sqlite.csv`; the last 3 rounds at
load 2-3): template as it was 55.9 s (55.5-56.8), with
`[profile.release.package.libsqlite3-sys] opt-level = 2` 48.3 s (43.4-50.0). In the
timings: the SQLite unit 41.4 s → 30.7 s, the whole build 54.9 s → 44.5 s, the binary
5.28 MB → 4.79 MB. Committed (the web template writes it for SQLite projects).
Over all 10 rounds at load 2-10: 68.8 s (55.4-77.6) against 60.9 s (43.3-73.2).

## giong-mcp's `web` feature and `serde_core`

`data/ab-mcp-web.csv` (6 rounds, load 3.3), clean debug of the `--db none` web project:

| giong crates | giong-mcp `web` on (template) | giong-mcp `web` off |
|---|---|---|
| as on main | 8.60 s (8.33-9.08) | 7.57 s (7.26-9.25) |
| giong-json and giong-web on `serde_core` (`proposals/serde-core.patch`) | 8.67 s (8.13-9.21) | 7.53 s (6.44-7.58) |

With SQLite the SQLite chain is as long, so `web` off changes nothing
(`data/ab-mcp-web-sqlite.csv`: 10.04 s against 10.12 s). The `serde_core` patch moves
giong-json from 5.3 s to 1.5 s into the build (`timings/serde-core-web-none.json`) and
takes serde_derive off the critical path, but giong's own chain is as long, so the wall
time does not move today (`data/ab-serde-core.csv`: within noise on three templates).

## Release profile: cross-crate LTO

`data/ab-release-lto-web-pg.csv` (3 rounds, load 2.4-3.6), postgres web project: the
template's `lto = "thin"` 42.99 s (42.69-44.15), `lto = false` (thin LTO within each crate)
38.57 s (38.50-40.06); the binary 7.65 MB against 7.59 MB. Run-time effect not measured;
not committed.

## What was committed

- `perf(cli)`: the web template compiles the bundled SQLite at -O2 in release builds
  (`[profile.release.package.libsqlite3-sys] opt-level = 2`, SQLite projects only). Clean
  release build 55.9 s → 48.3 s, binary 9% smaller, SQLite as fast (above).

## Proposals (need the owner: API, default features, template behaviour or CLI)

Ordered by expected gain for the projects `giong new` writes. "Measured" means an A/B
above; "estimate" means read off the critical paths, not run.

1. **TLS out of the critical path of database and gRPC projects.** giong-postgres,
   giong-redis and giong-grpc (through giong-http's `client`) depend on giong-tls, so
   cc → ring → rustls → giong-tls (7-9 s in debug, 17-22 s in release) gates every
   postgres, redis, worker and grpc project, `--tls` or not. A default-on `tls` feature in
   those crates would let a project without TLS skip it. Estimate: the postgres web
   project would build like `--db none` plus giong-postgres, about 8.5 s instead of
   12.35 s debug (-30%), and the TLS crates' 7 s of CPU would go. But production
   PostgreSQL usually needs TLS, so the template should keep it: the gain is for those who
   turn it off, and the feature is an API change for the three crates.
2. **giong-mcp's routes tool without a dependency on giong-web.** The tool only needs
   `giong_web::RouteList::live()` as JSON. If giong-web registered its route lists in a
   per-worker hook that giong-mcp reads (a hidden item in giong or giong-http), giong-mcp
   would compile beside giong-web instead of after it. Measured (the `web` feature off as
   a stand-in): web `--db none` 8.60 s → 7.57 s (-12%); no change with SQLite. New
   (hidden) public item: owner's call. Done since, with the hook in giong:
   [../mcp-without-web-2026-12-10/](../mcp-without-web-2026-12-10/README.md) measured
   about -0.7 s (8%) on web `--db none`, no measurable change with SQLite.
3. **giong-json and giong-web on `serde_core`** (`proposals/serde-core.patch`, builds and
   checks with and without `--cfg fuzzing`): no wait for syn and serde_derive. Measured:
   giong-json starts at 1.5 s instead of 5.3 s, but the wall time does not move until
   giong's own chain gets shorter (proposal 4); it raises the minimum serde to 1.0.220
   (a `cfg(any())` dependency keeps serde and serde_core the same traits in a user's lock
   file). Worth landing together with 4.
4. **A smaller giong frontend.** giong's 3.5-4 s frontend is on the critical path of every
   web project. It has no default feature to turn off; modules a web service rarely uses
   (`sandbox` 4.7k lines, `ipc` 1.9k, `metrics` 1.2k, `budget` 1.1k, about 9k of roughly
   60k compiled lines) could move behind default-on features that the templates leave
   off. Estimate: about 15% of giong's frontend, 0.5 s, on web templates once 3 is in.
   Changes default features and what `default-features = false` means: owner's call.
5. **SQLite with clang when it is installed.** clang compiles the amalgamation at -O0 in
   1.8-3.0 s against gcc's 5.1-5.6 s (measured, same runs). The SQLite chain is within a
   second of the giong chain in a debug build and longer under load. `giong new` or
   `giong dev` could set `CC=clang` when clang is on the PATH (a template `.cargo/config.toml`
   cannot, as clang may be missing). CLI behaviour: owner's call.
6. **lld without string merging for debug links.** `-Clink-arg=-Wl,-O0` measured main.rs
   edit 272 → 239 ms (-12%), lib.rs edit within noise. Only possible through a template
   `.cargo/config.toml` with target rustflags, which also reach release builds (larger
   binaries) and are replaced by any `RUSTFLAGS`. Small gain, new file: owner's call.
7. **Release without cross-crate LTO.** Measured -10% on the postgres project's release
   build (above), same binary size; the run-time cost needs measuring first.
8. **The worker template without serde_json.** It parses its jobs with serde_json while
   giong-json is already in the tree (through giong-mcp); giong-json's `Value` would drop
   serde_core and serde_json (about 2.2 s of CPU, off the critical path: small wall-time
   gain). Template code change: owner's call.

Not worth it: build-override or dependency opt-levels, split debuginfo, fewer codegen
units, SQLite at -O1 in release (17 s less to compile than -O2 but 11% slower SQLite).
