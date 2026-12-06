# giong-web's JSON path: serde_json against giong-json

`Req::json` and `json()` moved from serde_json to giong-json. This measures the two
libraries on what giong-web does with them, in one process:

- the bodies `bench/giong-web` writes for `/json` (one field) and `/users` (100 users,
  about 8 KB);
- a small request body read into a struct with a `Cow<str>` field, as in the `Req::json`
  docs.

## Conditions

- A cloud VM, not bare metal: 4 vCPU Intel Xeon @ 2.30 GHz, Linux 6.18, rustc 1.100.1,
  pinned to CPU 2 (`machine.txt`).
- serde_json 1.0.154 with its default features, as giong-web used it.
- Release build with LTO.
- Each case: the fastest of 7 rounds, the two libraries alternated in each round.
- Three runs in a row, all in `raw.tsv`.

Command:

```sh
cd bench/web-json && cargo build --release && taskset -c 2 target/release/web-json-bench
```

## Results

ns per operation (run 1 of `raw.tsv`; the other two runs are within 4%):

| case | serde_json | giong-json | speedup |
|---|---:|---:|---:|
| write `/json` | 21.2 | **14.8** | 1.43x |
| write `/users` (100 users) | 6,364.1 | **3,688.3** | 1.73x |
| read a small body into a struct | 218.0 | **161.8** | 1.35x |

There is no loss in these cases.

These are library times, not requests per second. The service-level table in
`giong-web/README.md` was measured with serde_json and was not measured again.
