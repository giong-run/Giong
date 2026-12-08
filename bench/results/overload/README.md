# bench/overload.sh

More requests than one worker can serve, open loop: how many still get a 2xx within 100 ms
of when they fell due? giong-http without and with `Server::max_queue_delay(20 ms)`, and
axum (Tokio) without and with tower's `ConcurrencyLimit(128)` behind `LoadShed`. Method in
the script's header.

Machine: cloud VM, 4 vCPUs (server on CPU 0, load generator on CPUs 2-3), Linux 6.18,
Rust 1.100.1, 2026-12-08. `raw-*.jsonl` holds every run, `summary-*.md` the medians of 3
rounds of 15 s.

What it shows (summary-20261208T0737Z.md):

- At 150% and 200% of capacity, without control every server answers 0 requests in time
  (p50 3.6-6.8 s): the queue grows for everyone.
- With `max_queue_delay(20 ms)`, giong answers 6,754 (150%) and 7,193 (200%) requests a
  second in time on io_uring, 79% and 84% of its closed-loop capacity, p99 28 ms; on epoll
  6,191 and 5,652, p99 34 and 47 ms. The rest get a fast 503.
- tower's `ConcurrencyLimit` + `LoadShed` refuses nothing here: the handler computes
  without awaiting, so no more than one request is ever inside the service; the queue is in
  front of it (the runtime, the sockets), where a concurrency limit cannot see it.
- Loss: at 80% load (no overload), the control refuses some requests after the stalls this
  VM has (about 20 ms of lost CPU now and then): 200/s (2.9%) on io_uring, 521/s (7.7%) on
  epoll, which runs at 86% of its own capacity there; in exchange p99 falls from 38 to 17 ms
  and from 67 to 25 ms.
