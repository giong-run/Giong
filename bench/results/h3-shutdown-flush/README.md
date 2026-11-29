# HTTP/3: closing at shutdown only once the last responses are acknowledged

The fix for [#560](https://github.com/giong-run/Giong/issues/560). At the end of a shutdown,
`Server::serve_h3` now waits for `Connection::flushed` (at most `write_timeout`) before it closes
the connection. Closing drops what QUIC has not sent or the client has not acknowledged.

## What it fixes

`h3::server_tests::a_shutdown_closes_the_connection_only_once_the_last_response_has_arrived`
sends a request whose handler sleeps for 100 ms and then answers with 512 KiB. It shuts the
server down 50 ms in, and reads the response only after the server has closed the connection.
Before the fix, the client got `closed by peer: 256` with most of the body missing, on every
run on Linux. After the fix it gets the whole body, 15 runs out of 15. The two-step shutdown
test that failed on macOS in the queue for the 1.6.0 release PR (run 46201918820) failed the
same way with a 5-byte body.

## Cost per request (callgrind)

The method of [`../h3-priorities`](../h3-priorities):

- the `h3` example under callgrind, with 100 and then 600 GET requests of `/` on one
  connection (an aioquic client, no shutdown);
- instructions per request = (Ir after 600 − Ir after 100) / 500;
- three rounds, interleaved;
- base `c0b74dc` (main), compared against the fix.

Raw data: [`callgrind-raw.txt`](callgrind-raw.txt).

| round | base | fix |
|---|---:|---:|
| 1 | 59,408 | 59,240 |
| 2 | 59,072 | 59,345 |
| 3 | 58,583 | 59,442 |
| median | 59,072 | 59,345 |

The totals move ±2% from run to run, so the cost is read per function instead:
[`callgrind-functions.txt`](callgrind-functions.txt), from `../h3-priorities/instr-diff.sh`.
The figures are the same in all three rounds:

| function | instructions per request |
|---|---:|
| `serve_h3`'s connection task (split out of its `LocalTask::run`, which lost 189) | +18 |
| `SendStream::drop` (counts a stream dropped before its end) | +27 |
| `SendStream::finish` (counts the stream as written) | +17 |
| `Shared::stream` (counts a new sending half) | +10 |
| the request task's `LocalTask::run` | −13 |
| **total** | **+59 (+0.10%)** |

## Rejected: waiting in every request

The first version kept each request active until `SendStream::acknowledged`, bounded by
`write_timeout`. In total that cost 1,495, 2,541 and 1,869 more instructions per request in
the three rounds (+2.5% to +4.3%; raw data at the end of `callgrind-raw.txt`). About 1,100 of
those were in the same functions every round: a timer armed and cancelled per request, and a
wake-up when the acknowledgement arrives. The connection-wide wait above costs nothing until the shutdown.
