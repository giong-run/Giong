# giong's own socket layer: instruction counts

`scripts/instr.py measure --rounds 1` on this change (`instr-branch.csv`), compared with
the same measurement of the io_uring binding change it is built on
(`../own-uring/instr-branch.csv`), same machine (cloud VM, Linux 6.18, Rust 1.97.0,
valgrind 3.22.0).

Instructions per operation: udp-echo +4 on both drivers (io_uring 3735.4 -> 3739.4,
+0.11%; epoll 4464.6 -> 4468.6, +0.09%), io_uring h2-streams +0.06%; every other case
within 0.05%. Allocations: unchanged in every case. Idle memory: within the run-to-run
spread (io_uring idle-h2 rss -0.53%, every other row within 0.06%).

The udp-echo cost is the conversion of the destination address on each `send_to`
(`SockAddr::from`). The first version cost +10 instructions; building the `sockaddr_in`
whole and writing it into the storage once brought it to +4. socket2 does the same
work; the rest is code layout.
