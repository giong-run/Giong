# Client requests: the last route, the turn's clock, one-pass URLs

Change: `giong-http/src/client/mod.rs`, `pool.rs` and `url.rs`
(`changelog.d/perf-client-request.md`).

Before a request leaves, the giong-http client parses its URL, finds the pool of the
request's route (scheme, host, port) in a `HashMap`, and stamps or checks idle times by
reading the clock. On main, with the HTTP/2 change before this one, a profile of
`http1-client` showed about 1,100 instructions per request in `url::parse`, which walked
the authority and the host several times (find the end, split off user info, find the
port, check the host, lowercase it), about 400 in hashing the route (SipHash), and a
clock read or two per request for idle times.

Now:

- the client remembers the route and pool of its last request. A request to the same
  origin compares the route, about a tenth of what hashing it cost, and falls back to the
  map otherwise. A sweep of idle connections forgets the remembered route first, so it
  never keeps a pool alive;
- idle times are stamped and checked with `giong::time::turn_clock()`, the clock the
  worker read when its turn began, instead of `Instant::now()`;
- `url::parse` reads the authority in one pass (it stops at `/`, `?` or `#` and notes the
  last `@` and the last `:`) and the host in another (non-ASCII, invalid and uppercase
  bytes in the same loop).

Every URL parses to the same answer as before. The old parser stays in the tests as
`parse_reference`, and `the_one_pass_parser_answers_as_the_old_one_did` compares the two on
every string of two or three of 36 pieces (schemes, ports, IPv6 brackets, user info,
non-ASCII, empty and odd parts): 47,952 strings, each strict and lenient.
`the_route_of_the_last_request_is_forgotten_with_its_idle_connection` checks that a
remembered route does not keep its idle connection open past the idle timeout.

## bench/instr

`scripts/instr.py measure --rounds 3` on main 408ed51 merged with #588, with the HTTP/2
encoder change (`bench/results/hpack-encode/`), and on that with this change, the same
4-vCPU cloud VM (Intel Xeon 6975P-C, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). Output:
`instr-main.txt`, `instr-change.txt`; every round: `instr-*-raw.csv`.

| case | io_uring, main | change | | epoll, main | change | |
|---|---:|---:|---:|---:|---:|---:|
| `http1-client` | 16,993.5 | 16,340.9 | −3.8% | 17,997.0 | 17,344.4 | −3.6% |
| `h2-streams` | 206,635.7 | 199,899.8 | −3.3% | 207,596.7 | 201,152.3 | −3.1% |
| `https` | 27,867.2 | 27,171.6 | −2.5% | 28,852.7 | 28,163.9 | −2.4% |
| `h2` | 26,107.8 | 25,468.7 | −2.4% | 27,127.7 | 26,500.0 | −2.3% |

Every other row is within 0.1% on both drivers: only these cases use the client.
Allocations and the heap rows of the idle cases are unchanged.

## How to reproduce

```sh
scripts/instr.py measure --rounds 3            # on main, then on the change
```
