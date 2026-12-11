# giong-mcp without giong-web: clean build of the projects `giong new` writes (2026-12-10)

giong-mcp's `routes` tool used to read `giong_web::RouteList::live()` itself, so its `web`
feature (on in the web template) made giong-mcp depend on giong-web: giong-mcp could only
start compiling once giong-web's metadata was out, and in a web project with `--db none` it
was the last crate before the binary on the critical path
([../build-time-2026-12-10/](../build-time-2026-12-10/README.md), proposal 2, which measured
8.60 s → 7.57 s with the `web` feature off as a stand-in). Now giong-web registers a
function with a hidden hook in giong (`giong::observe::register_route_lists`), giong-mcp
reads it through `giong::observe::route_lists`, and the `web` feature pulls nothing in.

- before: `fe043e4f` (origin/main, giong 1.6.17)
- after: `5a4bc8e0` (`perf(mcp): read giong-web's routes through giong, without depending on giong-web`)

## Machine and method

- Shared cloud container, 4 vCPU (Intel Xeon @ 2.30GHz), Linux 6.18.44, Rust 1.100.1
  (rust-lld). Other agents built on the same machine: the load average is in every CSV
  line (column 5) and in the tables.
- Projects: `giong new web-none --template web --db none --no-git` and `giong new
  web-sqlite --template web --no-git` (SQLite is the default), each copied twice with a
  `[patch.crates-io]` entry for every giong crate it uses, pointing at a `git archive`
  export of the before or the after commit. The two copies of a project lock the same
  versions of every other crate (checked).
- Each build: `cargo build` in an empty target directory with
  `--config ../build-time-2026-12-10/registry-like.toml` (incremental off for the
  patched crates, so they build as crates from crates.io do), timed by
  `../build-time-2026-12-10/measure.sh` (`clean`); `ab_projects.sh` interleaves the two
  sides round by round (A B, then B A). A warm-up build of each copy downloaded the
  sources first.
- `paired.py` gives the median [min-max] of each side and of the difference within each
  round (both builds of a round ran back to back, at about the same load).
- `run.sh <work-dir> <before-rev> <after-rev> <rounds> <tag>` does all of it (exports,
  projects, rounds, one untimed `cargo build --timings` per project and side). Batches 1
  and 2 were run by hand with the same scripts and projects, batch 3 with `run.sh`.

## Results

Clean debug build, seconds, median [min-max]; "per round" is the median [min-max] of
after - before within each round.

| Project | Batch (rounds, load) | before | after | per round |
|---|---|---|---|---|
| web, `--db none` | 1 (8, 1.9-3.2) | 8.90 [8.61-9.68] | 8.14 [7.75-9.41] | -0.74 [-1.67 to +0.80] |
| web, `--db none` | 2 (8, 3.0-4.2) | 9.48 [8.79-10.21] | 9.00 [7.76-9.56] | -0.55 [-2.28 to +0.08] |
| web, `--db none` | 3 (6, 2.6-3.8) | 9.44 [8.75-10.94] | 8.90 [8.33-9.90] | -0.63 [-1.50 to +0.39] |
| web, `--db none` | all (22) | 9.15 [8.61-10.94] | 8.72 [7.75-9.90] | **-0.74 [-2.28 to +0.80]** |
| web, SQLite | 1 (8, 2.6-4.8) | 13.32 [9.95-14.15] | 11.28 [10.70-13.17] | -1.13 [-2.78 to +1.00] |
| web, SQLite | 2 (8, 2.0-5.3) | 13.10 [10.86-18.28] | 12.33 [11.24-14.80] | -0.14 [-5.87 to +2.12] |
| web, SQLite | 3 (6, 3.9-4.5) | 11.17 [9.63-12.92] | 11.76 [10.57-13.86] | +0.74 [-1.37 to +3.05] |
| web, SQLite | all (22) | 11.92 [9.63-18.28] | 11.75 [10.57-14.80] | +0.11 [-5.87 to +3.05] |

- **`--db none`: about 0.7 s (8%) faster**, in every batch; the quietest batch went from
  8.90 s to 8.14 s (the build-time stand-in measured 8.60 → 7.57 s at load 3.3). The
  target directory is the same size (124 MB).
- **SQLite: no measurable change.** The batches disagree in sign and the spreads are
  several seconds wide: the machine was busier during these runs, and gcc compiling the
  SQLite amalgamation (5.5-7.6 s here) moves with the load.

## Why (critical paths)

From `timings/` (`critical_path.py` of the build-time bench on one `cargo build --timings`
per project and side; files without a suffix were taken after batch 1, `-3` by `run.sh`):

- web, `--db none`, before: libc → giong → giong-http → giong-web (to its metadata) →
  giong-mcp (to its end) → binary, 9.80 s (9.53 s in `-3`); giong-mcp starts at 7.59 s,
  after giong-web's metadata.
- after: libc → giong → giong-http → giong-mcp → binary, 8.77 s (8.68 s); giong-mcp starts
  at 6.59 s, with giong-web, both as soon as giong-http's metadata is out.
- web, SQLite, before: the same giong chain is the longest (11.70 s, 9.71 s), with the
  SQLite build script → rusqlite → the project's lib beside it: the lib waited for
  giong-mcp 0.6-1.1 s after rusqlite's metadata was out.
- after: the SQLite chain is the longest (13.23 s, 10.32 s): the giong chain got shorter,
  but the build now waits for SQLite instead, so the gain is at most what the giong chain
  was longer (0.6-1.1 s in these timings), and nothing when gcc is slower: its build
  script took 5.2-5.7 s in the two before timings and 6.4-7.6 s in the two after ones.

## Files

- `data/ab-web-none*.csv`, `data/ab-web-sqlite*.csv`: `tag,project,kind,seconds,load1,bytes`
  (bytes: the target directory after the build), one line per build, in the order run.
- `timings/*.json`: cargo's `UNIT_DATA` of each `--timings` build; `timings/*.txt`: the
  critical path and the longest units.
- `run.sh`, `paired.py`: above.
