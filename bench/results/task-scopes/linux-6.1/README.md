# Linked timeouts and deferred task work on Linux 6.1

The merge queue's kernel matrix failed `a_read_waiting_at_the_deadline_is_cancelled_by_the_kernel`
on Linux 6.1.155 only (6.0.19, 6.12, Ubuntu 6.8 and 6.18 passed). In QEMU with
`scripts/kernels.sh 6.1.155` it failed 15 of 15 runs (old test) and 5 of 5 (test reworked to
rule out timing): the read linked to the deadline took data that arrived after it.

`ltprobe.rs` (io-uring 0.7.16, no giong) submits a recv on an idle TCP socket linked to a
100 ms timeout, writes data at 300 ms while the thread sleeps, and reaps at 500 ms:

| kernel | ring | recv | timeout |
|---|---|---|---|
| 6.18.44 | default | -125 (ECANCELED) | -62 (ETIME) |
| 6.18.44 | SINGLE_ISSUER + DEFER_TASKRUN | -125 | -62 |
| 6.0.19 | default | -125 | -62 |
| 6.1.155 | default | -125 | -62 |
| 6.1.155 | SINGLE_ISSUER + DEFER_TASKRUN | **4 (the late data)** | **-2 (ENOENT)** |

(The same with `IORING_TIMEOUT_ABS` and `IOSQE_CQE_SKIP_SUCCESS`.) With deferred task work,
both the fired timeout and the socket's wake-up wait until the next `io_uring_enter` that
waits, and 6.1 runs the later one first. giong's worker rings use DEFER_TASKRUN from 6.1 on,
so the driver leaves `linked-deadlines` off on those rings below Linux 6.8
(`defer_keeps_link_order` in `src/driver/uring.rs`): 6.8 (Ubuntu), 6.12 and 6.18 keep the
order, 6.2 to 6.7 were not tested. Decided by version, not by a probe at start, which would
cost every process's start (about 0.2 ms, 22 ms on 6.1). The scope's timer still ends the
work there.

After the change, in QEMU: on 6.1.155 tests/task.rs, tests/driver.rs (expecting
`registered-ring` only) and tests/ipc.rs pass; on 6.12.117 the same binaries pass with
`linked-deadlines` in use.
