# The giong command: size, build time, start-up, runner memory (2026-12-10)

What the `giong` binary is made of, what each release-profile setting would cost and
save, and the effect of the two changes on branch `claude/project-thread-4dhs91-clilean`
(SHA-256 in place; one compiled sort). Base: `main` at ef4b8f70 (giong-cli 1.6.17).

## Machine and method

- Shared cloud container, 4 vCPU, 15 GB, Linux 6.18.44, Rust 1.100.1. Other agents built
  in parallel the whole time (load average 5 to 17), so every comparison is interleaved
  round by round (the order alternates) and reported as median [min-max].
- The binary measured is the one users download: `release.yml` builds
  `cargo auditable build --release --locked -p giong-cli --target x86_64-unknown-linux-musl`
  with the workspace's release profile (`opt-level = 3`, `lto = true`,
  `codegen-units = 1`, and cargo's implicit `strip = "debuginfo"`), no `RUSTFLAGS`, no
  strip in `scripts/package-cli.sh`. Profile variants are the same build with
  `CARGO_PROFILE_RELEASE_*` set.
- Scripts here: `profiles.sh` (one build per profile variant), `buildtime.sh` (build
  time A/B from `git archive` snapshots, so editing the worktree during a run changes
  nothing), `startup.py`, `loadgen.py`, `runner.sh`, `groups.py` (groups
  `cargo bloat --message-format json` output), `cpubench/` and `shabench/` (CPU-bound
  code of the command built alone at each opt-level). Raw output in `raw/`.

## What the binary is made of

x86_64-unknown-linux-musl, release, 4,008,456 bytes (auditable):

| Part | Bytes |
|---|---:|
| `.text` (code) | 2,536,358 |
| `.rodata` (constants) | 711,916 |
| symbol table (removed by `strip = "symbols"`) | 382,160 |
| `.eh_frame` + `.eh_frame_hdr` (unwind tables) | 159,356 |
| `.gcc_except_table` (landing pads; `catch_unwind` is used, so kept) | 97,752 |
| `.rela.dyn` + `.data.rel.ro` | 105,440 |

Inside `.text` (`cargo bloat`, glibc build, `raw/bloat-groups-base-gnu.txt`): giong's own
code is about 1.5 MiB spread over the commands (`dev` 148 KB, `db` 134 KB, `record`
104+63 KB, the build store 92 KB, `bench` 88 KB, `image` 73 KB, `fix` 57 KB, the dashboard
56 KB, `doctor` 55 KB, ...: no single item dominates); the standard library's share is
795 KiB, of which the backtrace symbolizer that the default panic hook links (gimli,
addr2line, miniz_oxide) is 207 KB, slice sorts 128 KB (146 KB in the musl binary: one
copy per element type and comparison), drop glue 59 KB, B-trees 56 KB, formatting 52 KB;
giong-json 62 KB.

Inside `.rodata`: the embedded documents are 506 KB of the 712 KB: the error pages of
`src/pages.rs` 352,723 B (331 pages), the project templates 104,908 B, the dashboard page
35,501 B, the agent skill 13,341 B. gzip -9 makes them 104,122 B (pages as one stream;
200,791 B page by page), 25,988 B and 11,025 B.

## Release-profile settings (not applied: proposals)

| Setting | Binary (B) | Archive gz -9 (B) | Build, 7 rounds (s) | Runner RSS (KB) |
|---|---:|---:|---:|---:|
| as shipped (opt 3) | 4,008,456 | 1,711,219 | 48.2 [45.1-54.1] | 2,232 [2,216-2,248] |
| + `strip = "symbols"` | 3,625,896 | 1,639,052 | 49.4 (1 build) | (as shipped: symbols are not loaded) |
| `opt-level = "s"` | 3,454,256 | 1,453,322 | 41.5 [38.6-44.9] | 2,024 [2,024-2,032] |
| `opt-level = "s"` + strip | 3,044,576 | 1,376,063 | 45.8 (1 build) | 2,024 [2,020-2,032] |
| `opt-level = "z"` + strip | 2,786,528 | 1,222,565 | 31.8 [29.7-36.2] (no strip) | 1,792 [1,788-1,836] |
| thin LTO, 16 units | 4,801,664 | | 21.3 (1 build) | |

The stripped opt 3 row and the thin LTO row come from `profiles.sh` (plain `cargo build`,
without the 400-byte auditable section); the others from `cargo auditable build`.
`.dep-v0` survives `strip = "symbols"` (checked with cargo-auditable 0.7.7).

Cost on the hot code (`raw/cpubench.txt`, 7 interleaved rounds, LTO, MB/s):

| | opt 3 | opt s | opt z |
|---|---:|---:|---:|
| SHA-256 (`giong image` layers) | 242.5 [222.0-256.5] | 208.0 [170.1-227.2] | 191.4 [174.9-220.8] |
| giong-json parse + write of cargo's JSON messages (`giong dev`, `giong check`) | 224.9 [185.5-248.8] | 209.6 [177.8-237.7] | 142.9 [122.7-150.4] |

`giong bench` against a release build of `giong new api` (`/health`, 2 workers, 16
connections, `raw/loadgen-profiles2.txt`, 9 rounds): requests per second at `--rate max`
180,188 [83,839-277,112] as shipped, 167,365 [70,492-276,319] stripped (the same code: the
spread is the machine), 161,408 [89,510-220,631] at opt-level s; the generator's own user
CPU per request at a fixed 20,000 req/s 2.44 µs [0.95-3.64], 2.84 [1.59-4.13] and
4.51 [1.55-5.59]. The throughput spread is too wide to call, but the user CPU says opt-level
s costs the load generator about 2 µs per request, so "s" is not proposed as is.

## Start-up

`raw/startup.txt`, 9 rounds of 100 spawns each (posix_spawn to exit), median of round
medians, ms:

| | `--version` | `help` | `explain GIONG-E5006` |
|---|---:|---:|---:|
| musl, as shipped | 0.276 [0.231-1.361] | 0.345 [0.302-2.706] | 0.278 [0.231-0.740] |
| musl, with the sort change | 0.293 [0.222-3.963] | 0.384 [0.317-3.938] | 0.352 [0.240-3.726] |
| musl, opt-level s + strip | 0.328 [0.239-3.932] | 0.397 [0.315-3.979] | 0.330 [0.245-4.002] |
| glibc (`cargo build`/`cargo install`) | 1.317 [1.131-2.377] | 1.274 [1.145-2.376] | 1.259 [1.149-3.913] |

An empty Rust program built the same way (`raw/startup-floor.txt`, 7 rounds) starts in
the same time: 0.497 ms musl, 1.379 ms glibc, against 0.581 and 1.930 ms for giong in that
(noisier) run. `strace` of the musl `giong --version`: 23 system calls, no file opened,
nothing before dispatch. The glibc build's extra millisecond is the dynamic loader
(libgcc_s, libc) and glibc's start-up (std reads `/proc/self/maps` for the main thread's
stack guard), not giong. The baseline's 1.57 ms was the glibc build.

## Runner memory

`raw/runner-profiles.txt`, `raw/runner-sort.txt`: `giong dev --background` in
`giong new api --no-git`, 7 rounds, KB, from `/proc/<pid>/smaps_rollup`:

| | RSS idle | Private dirty idle | RSS after a rebuild | CPU per 30 s idle |
|---|---:|---:|---:|---:|
| musl, as shipped | 2,232 [2,216-2,248] | 208 [204-208] | 2,256 | 30-40 ms |
| musl, with the sort change | 2,104 [2,060-2,108] | 208 [208-212] | 2,128 | |
| glibc (one sample) | 4,396 (libc.so 1,748, shared) | 476 | | |

The runner's own memory (heap, three thread stacks) is about 0.2 MB on musl and 0.5 MB on
glibc; the rest is pages of the binary and of libc, shared and dropped first under memory
pressure. A smaller binary is what lowers RSS. Idle CPU is the 250 ms poll, about 0.1%, at
the 10 ms resolution of `/proc/<pid>/stat`.

## The two changes

- **SHA-256 in place** (`raw/sha256-old-new.txt`, 30 MB of random bytes, 7 rounds): peak
  RSS 60,508 KB -> 31,436 KB; 167.8 MB/s [149.0-224.3] -> 201.7 MB/s [189.0-258.6].
- **One compiled sort** (`raw/buildtime.tsv`, 7 rounds): binary 4,008,128 -> 3,894,984 B
  (-113,144); at opt-level s 3,453,896 -> 3,358,552 B; build 48.2 s [45.1-54.1] ->
  48.4 s [41.6-51.5] (no measurable change); runner RSS 2,244 -> 2,104 KB.

## Installing with cargo

`cargo install giong-cli --version 1.6.17 --locked` from an empty target directory, the
registry already downloaded (`raw/cargo-install.txt`, 3 runs): 27.9, 22.4 and 24.5 s; a
4,679,936-byte glibc binary. The workspace's `[profile.release]` is not published with the
crate, so crates.io users (and `install.sh`'s cargo fallback) build with cargo's default
release profile: no LTO, 16 codegen units, faster to build on several cores and 22% larger
than the workspace's glibc build (3,850,320 B).
