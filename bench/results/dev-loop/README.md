# giong dev: from a save to the new code answering

How long `giong dev` takes from a save to the first response of the new build, how much of
that is cargo's own build, and what clients see meanwhile. Measured for the inotify
watcher and for the old build stopping to accept when the new one binds (2026-12-10).

## Result

What `giong dev` adds to cargo's build (save to the new code's first response, less the
build), median (min-max) of 21 saves per giong, the three interleaved:

| | before | file events (inotify) | + old build stops at the new one's bind |
|---|---|---|---|
| fresh `giong new` project (no `.env`) | 554 ms (514-612) | 276 ms (264-289) | 270 ms (247-294) |
| `LISTEN` in `.env` (socket handed down) | 325 ms (289-392) | 50 ms (39-66) | 48 ms (40-83) |

From the save to the `changed` event: 309 ms (270-365) before, 33 ms (31-37) after; that
is the 30 ms of quiet `giong dev` waits for once every written file was closed, and a
look at the files.

The whole save to the first new response (cargo included), and `giong dev`'s own
`ready` event:

| run | giong | save to new response | build (cargo) | save to `ready` | `ready`'s `took_ms` (from the change seen) |
|---|---|---|---|---|---|
| fresh project | before | 1340 (1131-1718) | 751 (588-1157) | 1633 (1428-1995) | 1431 (1237-1814) |
| | events | 1072 (797-1328) | 795 (526-1052) | 1363 (1087-1621) | 1359 (1086-1617) |
| | events + stop at bind | 987 (726-1497) | 709 (464-1222) | 1278 (1022-1792) | 1275 (1022-1791) |
| `LISTEN` in `.env` | before | 1059 (822-1447) | 728 (502-1118) | 1278 (1034-1658) | 1076 (848-1471) |
| | events | 777 (423-1038) | 732 (381-989) | 992 (639-1249) | 991 (637-1246) |
| | events + stop at bind | 840 (546-1032) | 785 (503-983) | 1051 (750-1252) | 1048 (748-1247) |

Before, `took_ms` counted from when the 250 ms poll saw the change, not from the save;
"save to `ready`" is the comparable figure. The build times move with the machine's load
(other jobs shared it), which is why the table above subtracts them save by save.

Under load, `LISTEN` in `.env`, 16 clients each looping `GET /health` on a new
connection, 20 saves per giong (two runs of 10, interleaved):

| giong | requests | failed | responses from old code after the new code had answered | saves with any |
|---|---|---|---|---|
| before | 285,678 | 0 | 12,209 | 20 of 20 |
| events | 278,727 | 0 | 8,914 | 20 of 20 |
| events + stop at bind | 290,939 | 0 | 20 | 2 of 20 |

The old build used to take connections for the 200 ms in which `giong dev` watches a new
build after its bind (a build that binds and then fails is a failed start); it now stops
accepting at the bind. The latencies of the load runs are not compared: the load average
went from 7 to 16 during them (`load-listen-in-env.out` has `uptime` around each run).

Where the rest goes, in the fresh project: `giong dev` knows no address (there is no
`.env`, and the template's `LISTEN` is in `.env.example`), so it stops the old build
before starting the new one and waits for it to exit. The service's own shutdown takes
about 200 ms on `SIGTERM` when idle (about 100 ms without `GIONG_MCP`; measured by
starting the debug binary by hand and timing `SIGTERM` to exit), and the port is closed
meanwhile. With `LISTEN` known, the old build retires in the background and the new one
answers about 15 ms after cargo finishes.

## Release 1.6.41, in the build sandbox and outside it

Since 1.6.41 a project from `giong new` builds in a [sandbox](../../../docs/design/build-sandbox.md)
where the system has what it needs. The released binary (musl, from the GitHub release) on a fresh
`giong new api --no-git`, 21 saves each way, the two interleaved, on 2026-12-28; median (min-max):

| | save to new response | build (cargo, and what giong does around it) | what giong adds after that | save to `ready` |
|---|---|---|---|---|
| in the sandbox, as `giong new` writes the project | 750 ms (661-860) | 727 (639-815) | 22 (20-45) | 963 (879-1072) |
| outside it (`GIONG_BUILD_SANDBOX=0`) | 560 ms (488-968) | 538 (467-944) | 23 (19-29) | 778 (709-1189) |

A save costs about 0.19 s more in the sandbox, all of it in the build. What `giong dev` adds to the
build is the same both ways, and less than the 47 ms further down: it waits 10 ms for quiet
instead of 30 (`detect_ms` 12) and starts the new build sooner.

```sh
python3 bench/results/dev-loop/devloop.py ~/api 18437 7 3 ./giong-sandbox ./giong-no-sandbox
```

`giong-sandbox` and `giong-no-sandbox` are two-line scripts that set `GIONG_BUILD_SANDBOX` to 1 or 0
and run the release. Raw output: `release-1.6.41.out`. Cloud VM, 4 vCPU (Intel Xeon @ 2.10GHz),
Linux 6.18.44, Rust 1.97.0, load average 0.2 at the start and 1.0 at the end. These times
are not to be compared with the ones above and below, which are from a busier machine.

Not done: starting the build at the first event and restarting it when more changes
come. The wait it would save is the 30 ms of quiet, about 3% of a save here, against
killing cargo mid-build at every editor "save all".

## Machine

Cloud VM, 4 vCPU (Intel Xeon @ 2.30GHz), Linux 6.18.44, shared with other jobs building
at the same time: the load average was 5 to 8 during the latency runs and up to 16 during
the load runs (each output file starts and ends with `uptime`). Rust 1.100.1, Python 3.13.
`giong` built with `cargo build --release -p giong-cli` (the workspace profile) at each
commit: main `ef4b8f70` ("before"), the inotify commit ("events"), and the commit that
stops the old build at the bind ("events + stop at bind").

## Method

The project: `giong new api --no-git` (web + SQLite, crates.io giong 1.6.17), built once,
with its default address and `.env.example`'s `LISTEN` moved from port 8080 (taken by
another job on the machine) to 18437.

`devloop.py PROJECT PORT BLOCKS SAVES GIONG...` runs, for each block, each giong in turn
(the order reversed every other block): `giong dev --background`, three edits of the
`/health` handler's text in `src/lib.rs` (written in place, as an editor without atomic
saves does), `giong dev stop`. After each edit it polls `GET /health` on a new
connection every 2 ms until the new text comes back, then reads `giong dev`'s events from
`.giong/runner.log` (`changed`, `built` with cargo's `took_ms`, `ready`), and waits 0.8 s
before the next edit. `load.py PROJECT PORT SAVES CLIENTS` runs against a running
`giong dev`: the clients loop, each edit waits for the first new answer and then 1 s; a
request fails on any connect error, reset, timeout or empty response, and a response is
counted as old code after the new code when it carries an older text and was sent after
some client had received the new one. `run.sh` runs them all; `summarize.py` makes the
tables.

```sh
B=/path/to/giong-binaries
STEPS="fresh env load" bench/results/dev-loop/run.sh ~/api 18437 out $B/giong-old $B/giong-events $B/giong-stop-at-bind
python3 bench/results/dev-loop/summarize.py out/*.out
```

In the raw output `giong-old` is "before", `giong-c1` "events" and `giong-c2` "events + stop at bind". Raw output: `fresh-project.out`, `listen-in-env.out`, `load-listen-in-env.out` (the runs
above), and `inotify-ab.out`, an earlier run of the fresh project, before and with the
inotify commit only (21 saves each: save to new response 1314 ms (980-1647) before, 965 ms
(731-1488) with events; save to `changed` 307 ms and 32 ms), made with a `devloop.py`
that did not yet print `serve_minus_build_ms`.

## LISTEN from .env.example

Measured for the commit that makes `giong dev` take `LISTEN` from `.env.example` when
neither `--listen`, the environment nor `.env` has it, on the fresh project (no `.env`),
interleaved with "before" and with the two commits above (`giong-c2`; `giong-c4` has the
`.env.example` commit). Same machine, load average 12 at the start and 6 at the end of the
latency run (`env-example-fresh-project.out`); 21 saves each:

| giong | save to new response | added to cargo's build | build (cargo) | save to `ready` |
|---|---|---|---|---|
| before | 1213 (906-1743) | 550 (507-612) | 671 (356-1196) | 1503 (1192-2030) |
| events + stop at bind | 1013 (638-1686) | 270 (257-286) | 737 (374-1400) | 1300 (930-1960) |
| + LISTEN from `.env.example` | 608 (385-1261) | 47 (38-69) | 565 (345-1213) | 828 (587-1474) |

Under load (16 looping clients, 20 saves each, `env-example-load.out`): 2,080 and 2,055
failed requests (connections refused while the old build stops and the new one starts,
with nothing to hand down) for the first two, none with the address from `.env.example`.

```sh
STEPS="fresh loadfresh" bench/results/dev-loop/run.sh ~/api 18437 out $B/giong-old $B/giong-c2 $B/giong-c4
```
