# QUIC: `flushed` with early data, and `acknowledged` after a reset

These are the three edge cases left over from the review of #561, fixed in
`changelog.d/fix-quic-flushed-early-data.md`:

- **Early streams not yet accepted.** A server takes the streams a client opens in 0-RTT data
  from quinn-proto before the handshake ends. quinn-proto counts their sending halves from that
  point, but giong-quic counted them only once `accept_bi` handed them out. So
  `Connection::flushed` waited for streams nobody had accepted, until the caller gave up. In an
  HTTP/3 shutdown, that is `write_timeout`. The count now starts when the stream is taken.
- **Refused early data.** When the server refuses a client's early data, quinn-proto forgets
  the streams opened in it, but giong-quic still counted their handles. `flushed` could then
  return before the streams opened after the refusal were acknowledged. The count now restarts
  with the new epoch, and handles from the refused data no longer change it.
- **`acknowledged` after `reset`.** quinn-proto gives no event when the peer acknowledges a
  reset, so the call waited until something else woke the task. In the test, that was the
  connection's idle timeout, 30 s later. A waiter on a reset stream is now woken each time the
  connection is driven, and the documentation says what the call returns.

## Tests

The three tests are in `giong-quic/tests/echo.rs`. Each one fails with its fix taken out:

| test | without the fix | with it |
|---|---|---|
| `flushed_does_not_wait_for_early_streams_not_accepted_yet` | `flushed` still waiting after 2 s | returns at once |
| `flushed_after_refused_early_data_waits_for_the_new_streams` | the server never gets the whole 512 KiB stream | 512 KiB read |
| `acknowledged_after_a_reset_waits_for_the_reset_to_be_acknowledged` | fails after 30 s, at the idle timeout | 0.01 s |

## Cost per request (callgrind)

This uses the method of [`../h3-priorities`](../h3-priorities):

- the `h3` example under callgrind, with 100 and then 600 GET requests of `/` on one
  connection (an aioquic client);
- instructions per request = (Ir after 600 − Ir after 100) / 500;
- three rounds;
- base is `c4c2a87` (1.6.0).

Raw data is in [`callgrind-raw.txt`](callgrind-raw.txt). The fix's three rounds ran after the
base's, not interleaved with them. Interleaved with the base ran a first version, which emptied
the list of reset waiters even when it was already empty.

| round | base | fix |
|---|---:|---:|
| 1 | 59,796 | 59,375 |
| 2 | 59,636 | 59,708 |
| 3 | 58,835 | 59,624 |
| median | 59,636 | 59,624 |

The totals move ±2% from run to run, so they are read per function instead
([`callgrind-functions.txt`](callgrind-functions.txt), from `../h3-priorities/instr-diff.sh`).
One function changed by the same amount in all three rounds: `serve_h3`'s connection task,
−23 instructions per request. Every other function went up in some rounds and down in others,
in step with the number of packets: `proto::drive` −15/+20/+62, `handle_one` −9/+6/+19,
`recv_from` −18/+20/+61. Nothing costs more in every round. The first version showed
`State::process` at +19, +63 and +95, the same direction each time. The fix checks that the list
is empty before waking it.
