# Limits

What giong does not do, what costs something, and where another runtime is the better choice. Where giong loses a benchmark is in [the benchmark tables](BENCHMARKS.md), next to where it wins.

## Maturity

- **One production user so far**: its author's own service. The API has been frozen since 1.0 ([what that covers](STABILITY.md)), and [every change is tested hard](TESTING.md), but measure your own workload before you switch.
- **No independent audit.** giong-tls takes the handshake and the certificate checks from rustls; its TLS 1.3 record layer and its ML-KEM, ML-DSA, X25519 and P-384 are its own, and no independent cryptographer has read them. The project's own [review of giong-tls](reviews/2026-11-giong-tls.md) of November 2026 is older than that code.

## Platforms

- **Linux is where giong is fast.** On epoll, where io_uring is blocked or the kernel is older than 6.0, it is as fast as other epoll runtimes, not faster.
- **macOS is for development.** Every crate, correct and tested on every change, tuned less than Linux ([numbers](BENCHMARKS.md#macos)): files run on a pool of blocking threads, CPU pinning is skipped, kernel TLS and UDP segmentation offloads are Linux only, and the listen backlog is macOS's 128.
- **Windows is tuned less than Linux.** Every crate builds and passes its tests, and the runtime is measured against Tokio on CI's virtual machines only: with a single connection its latency is higher ([BENCHMARKS.md](BENCHMARKS.md#windows)). Kernel TLS is Linux's; processor groups beyond 64 CPUs are not used; Unix sockets need Windows 10 version 1803 or later; the UDP offloads for QUIC are used where the running Windows has them. MySQL and MariaDB offer named pipes rather than Unix sockets there, which giong-mysql does not speak: it connects over TCP.

## The Tokio ecosystem

Crates that need the Tokio runtime itself (its reactor, timers or `tokio::spawn`, as in sqlx, reqwest or tonic's `transport`) do not run on giong. Crates that are generic over the stream and driven by you (h2, tokio-rustls, hyper's connection API, tokio-util's codecs) run through [`giong-compat`](../giong-compat/README.md), at the cost of a copy. Crates that only use `std::future` run as they are. [Choose a crate for the job](guides/choosing-crates.md) has the giong crate for each.

## Scheduling and overload

- **A started task does not move.** Balancing happens where work starts: `Handle::spawn_balanced` goes to the first idle worker, and listeners bound with `TcpListener::bind_balanced` hand new connections to less busy workers (by counts of tasks, or with `Builder::balance_by_cpu_time` by recent CPU time). A connection already being served stays on its worker, however busy that worker gets. HTTP clients that reuse the connection they used last (most do) can so keep one worker full after a slow spell while the others have time to spare; `Server::spread_connections(true)` makes that worker close some of its connections, but cannot split what a single connection carries (HTTP/2): with handlers that compute, up to twice as many connections as another worker has and four more stay where they are, however many requests they carry. Workers that share one listening socket (systemd's, a Unix socket) can get every new connection on the same worker with io_uring: there it does not help. The other exception is opt-in too, and on Linux: with giong-http's `rescue` feature and `Server::rescue_after`, an idle worker answers the HTTP/1.1 requests waiting for a worker held up in one handler, at a cost of 14 to 20% of the peak throughput on io_uring, depending on how often it looks ([results](../bench/results/rescue/README.md)).
- **Graceful draining is opt-in.** By default, when a worker's main future returns, the remaining connections are dropped. Set `.shutdown_grace(..)` and use `until_shutdown` in the connection loop (`giong-http` does). Connections still in the kernel's accept queue when the listener closes are refused; have the load balancer stop sending first.
- **Budgets charge what they can see.** A `giong::budget::Budget` counts reserved memory and task futures, not every allocation of the tenant's code. It does not charge time on the workers (heavy work belongs on the compute lane, which it shares fairly), work spawned on another worker, the blocking lane, `giong-http`'s per-worker request byte budget, or what tenants share: name lookups, and pooled connections to a database, Redis or another service that carry several requests at a time.
- **The memory limit sees memory, not requests.** `Builder::memory_limit` reads the cgroup every millisecond near the limit, so memory taken faster than that (24 requests that each take a share of 1.5 times the limit at the same instant) still kills the process in 12 of 18 runs. While an allocation attack lasts, well-behaved clients get about 1% of their rate, refused with `GIONG-E0082` until memory comes back. In one case measured (64 MiB, io_uring, 15,000 idle connections) a connection flood kept 0.27 of the normal rate with the limit against 0.65 without. Without a cgroup limit, `memory_limit(0)` fails with `GIONG-E0084`; give it a number of bytes instead ([results](../bench/results/memory-limit/README.md)).
- **Overload control can refuse when nothing is overloaded.** `Server::max_queue_delay` takes a stall of the machine for a queue: at 80% load on a cloud VM that loses about 20 ms of CPU now and then, `max_queue_delay(20 ms)` refused 2.9% of requests on io_uring and 7.7% on epoll, in exchange for a p99 of 17 ms instead of 38 and 25 instead of 67. Offered 1.5 and 2 times what it can serve on io_uring, it answered 79 and 84% of its capacity in time there (53 and 42% of the requests offered) and refused the rest; under the same load on epoll, 79 and 72% of its capacity. Every server measured without control answered none in time ([results](../bench/results/overload/README.md)).

## Names, files and sockets

- **Names come from files and DNS only.** `connect` and `lookup_host` resolve without blocking, from `/etc/hosts` and the DNS servers in `/etc/resolv.conf`; other Name Service Switch sources (mDNS, LDAP) are not used. `bind` takes IP addresses only, so it never waits on a lookup.
- **Reading a directory is a direct system call** on the worker (io_uring cannot read directories): quick on a local disk, a network round trip on NFS.
- **On the epoll driver files run on a pool of blocking threads**, and an operation that is cancelled while it runs finishes there.
- **Zero-copy send covers only bytes that cannot change** (`&'static`, `Rc<[u8]>`, `Arc<[u8]>`); a `Vec` is copied.
- **Not there**: multicast, `set_len`, file locks, `O_DIRECT` with registered buffers. Fixed files would save 0.6% of a request and are not used; nor is `SQPOLL`, which cost more CPU than it saved on bare metal.

## Outside the 1.x promise

These are behind features named `unstable-*` and may still change:

- **Record and replay** (`unstable-record`) replays one worker at a time. Work sent to it from another thread (`Handle::spawn_on`, `spawn_balanced`) stops a replay with `GIONG-E0043`; code that reads `std::time::Instant::now`, shares memory with other threads or makes its own system calls can make a replay differ, which it reports. Not on Windows yet.
- **The UDP offloads** (`unstable-udp-offload`).
- **giong's own QUIC engine** (`unstable-native-quic` with `GIONG_QUIC_ENGINE=native`). giong-quic runs on quinn-proto's engine by default. Both engines pass h3spec (86 of 86). In the QUIC interop runner (2026-12-26) giong-quic passes 169 cases on the native engine and 157 on quinn-proto; five of the difference are Retry cases, which giong's test endpoint can switch on only for the native engine ([results](../giong-quic/interop/RESULTS.md)). The native engine is slower than quinn-proto on paths that lose 3% of their packets or more ([measured](BENCHMARKS.md#the-native-engine)), writes no `tracing` events, its longest soak so far is two hours, and it has not run on bare metal yet. It becomes part of the promise when it becomes the default.
