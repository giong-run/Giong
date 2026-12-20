# Cost of the cache-hint check in the request scanner, hints off

The scanner now notes whether a request's top level has `cache_control` or
`prompt_cache_key` (two more names in the match on a top-level key that is
none of `model`, `stream`, `system`, `tools`, `messages`, `prompt`, `input`).
Every request pays for that, with `cache_hints` on or off.

Measured 2026-12-19 on the cloud VM (x86_64, Rust 1.100.0, release profile),
`time_a_scan` in `giong-gateway/src/scan.rs` over `body.json` here (29,342
bytes: 12 tools, a system message, 48 turns), 20,000 scans per run:

    BODY=bench/results/gateway/2026-12-19-cloud/body.json \
      valgrind --tool=callgrind <test binary> --ignored --nocapture --test-threads=1 time_a_scan
    callgrind_annotate --inclusive=yes <out> | grep 'scan::scan'

| build | instructions in `scan::scan`, 20,000 scans | per scan |
| --- | --- | --- |
| before (branch without cloud upstreams) | 3,464,278,579 | 173,214 |
| after | 3,438,978,579 | 171,949 |

After is 0.73% lower. That is the compiler placing the code differently
(`Scanner::value` is no longer inlined into `scan`), not a gain of the change:
the change adds work, a string comparison on keys that match no known name.
Read it as "no cost that this method can see".

Wall time on this VM does not settle it: three alternating runs gave
12.5 / 13.8 / 14.6 µs before and 8.7 / 14.2 / 12.4 µs after.

Not measured apart: the per-request choice of key header (`KeyForm::of`) and
of the `anthropic-version` default, a few comparisons of the engine and the
path on each request sent to a backend.
