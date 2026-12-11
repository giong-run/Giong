# giong-postgres without TLS: clean build of a `giong new --db postgres` project, 2026-12-11

Proposal 1 of [../build-time-2026-12-10/](../build-time-2026-12-10/README.md): giong-postgres
depended on giong-tls unconditionally, so cc → *ring* → rustls → giong-tls was on the
critical path of every PostgreSQL project, TLS used or not. giong-postgres and giong-redis
now have a `tls` feature, on by default; this measures what `default-features = false`
saves. The gate set before building it for real: at least 15% off the clean debug build.

## Machine and method

- Shared cloud container, 4 vCPU (Intel Xeon @ 2.10GHz), Linux 6.18.44, Rust 1.100.1
  (rust-lld), gcc 13.3. Other agents built on the same machine: the 1-minute load average is
  column 5 of every CSV line.
- Projects: `giong new pga --db postgres --no-git --giong-path <checkout>` with the CLI of
  this checkout (the `web` template, PostgreSQL, no `--tls`), and a copy, `pgb`, whose only
  difference is `default-features = false` on its `giong-postgres` line (and the crate name).
  Both build against the same checkout, the one with the feature: `pga` builds what `main`
  builds (giong-postgres with giong-tls; the only change in its code is `cfg` attributes).
- `ab.sh` interleaves the two projects round by round (A B, then B A), each with its own
  target directory, with `../build-time-2026-12-10/measure.sh` (`clean`: empty target dir,
  `cargo build`; `release`: empty target dir, `cargo build --release`) and
  `--config ../build-time-2026-12-10/registry-like.toml` (the giong crates built without
  incremental compilation, as crates.io dependencies are). Summaries by
  `../build-time-2026-12-10/summarize.py`: median, min and max.

## Results

Clean debug build, `data/ab-pg-web-debug.csv` (6 rounds, load 3.4-4.6, the quietest set):

| Project | Clean debug | Target dir |
|---|---|---|
| `giong-postgres` default features (TLS) | 13.36 s (13.29-19.32) | 214 MB |
| `giong-postgres`, `default-features = false` | 9.55 s (9.09-10.91) | 164 MB |

**-28.5%** (median against median). Two more sets under heavier load from other agents
(`data/ab-pg-web-debug-2.csv`, 4 rounds, load 5.6-8.4: 24.66 s (17.43-30.52) against
18.66 s (17.81-20.33); `data/ab-pg-web-debug-3.csv`, 6 rounds, load 2.4-7.1: 22.29 s
(15.65-25.64) against 15.78 s (10.25-18.38)) agree. Over all 16 rounds, the paired
ratio (B over A within a round) is 0.71 median (0.51-1.02): one round of 16 under load
had B slower.

Clean release build, `data/ab-pg-web-release.csv` and `data/ab-pg-web-release-2.csv`
(2 + 2 rounds, load 3.3-7.4, noisy): 58.54 s (47.62-71.96) against 36.16 s
(28.11-47.86), target dir 155 MB against 123 MB; paired ratio 0.63 median (0.57-0.68).

Gate: -28.5% ≥ 15%, so the feature was built (commits `feat(postgres)` and `feat(redis)`).

## Why not more

*ring* stays: giong-postgres uses it for SCRAM-SHA-256 (PBKDF2, HMAC, SHA-256) and its nonce,
so cc and *ring*'s build script are still built; what goes is rustls-webpki, rustls and
giong-tls (and the 50 MB of their artefacts). giong-redis without `tls` loses *ring* too
(not measured here).

Not done: giong-grpc. Its client is giong-http's `client` feature, which turns on
giong-tls; leaving TLS out of a gRPC project needs giong-http's client without giong-tls,
which is a change to giong-http's features (see the report).

## Files

- `ab.sh`: the interleaved A/B driver.
- `data/*.csv`: `tag,project,kind,seconds,load1,target-dir bytes`.
