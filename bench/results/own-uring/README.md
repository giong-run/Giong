# giong's own io_uring binding: instruction counts

`scripts/instr.py measure --rounds 1` on main 84bfa7d (`instr-main-84bfa7d.csv`) and on
the change (`instr-branch.csv`), same machine (cloud VM, Linux 6.18, Rust 1.97.0,
valgrind 3.22.0), one after the other.

io_uring, instructions per operation: spawn 1027.4 -> 1011.4 (-1.56%), yield 329.2 ->
321.2 (-2.43%), channel 1391.4 -> 1375.4 (-1.15%), redis-get -0.52%, postgres-query
-0.39%, mysql-query -0.28%, tcp-echo -0.25%, udp-echo -0.21%, every other case between
-0.11% and 0.00%. No case costs more.

epoll (code unchanged): every case within 0.06% except udp-echo +0.31%.
Allocations: unchanged in every case.

Where the saving comes from: the crate made a submission or completion queue view at
each use (`ring.submission()`, `ring.completion()`), which loads the shared head and
tail and stores the tail back when dropped; giong's `Ring` keeps its own copy of the
submission tail and the completion head, so the checks the event loop makes on every
turn (`sq_is_empty`, `cq_is_empty`, `taskrun`) are one load each.
