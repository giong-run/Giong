# The TLS key vault: what it costs

Change: `giong-tls/src/vault.rs` (new), `giong-tls/src/records.rs`
(`changelog.d/tls-key-vault.md`). Off by default; `KeyVault::Preferred` or `GIONG_TLS_VAULT=on` (used here) turns it on.
Measured on a 4-vCPU cloud VM (Intel Xeon, family 6 model 173, PKU and OSPKE on), Linux
6.18.44, Rust 1.97.0, against the tree it is based on (29faab2, the server key schedule of
#707).

With the vault on, the keys of a TLS 1.3 connection in giong-tls' own record layer (the
expanded AEAD keys, the key bytes and IVs, a server's two traffic secrets) live in
per-thread arenas of `memfd_secret` pages tagged with the thread's memory protection key
and sealed with `mseal`. The thread's PKRU register denies that key except inside a
*gate*: one per `Records::open` call (every whole record one read brought) and one per
`Records::seal` call (every record of one write). A gate is two `WRPKRU` instructions
(open, close) and one `RDPKRU`.

## Where the cost is: one gate, about 24 ns

`cargo test -p giong-tls --release --lib vault_cost -- --ignored --nocapture --test-threads=1`
(`vault-cost.csv`): in one thread, a client seals a record (one gate) and the server opens
it (one gate), 20,000 times per round, vault off and on in interleaved rounds; median of
14 rounds (the first is warm-up).

| record | off | on | change |
|---|---:|---:|---:|
| 64 B | 199.4 ns | 247.1 ns | +47.7 ns (+23.9%) |
| 1 KiB | 371.5 ns | 429.1 ns | +57.6 ns (+15.5%) |
| 16 KiB | 3,007.1 ns | 3,078.3 ns | +71.3 ns (+2.4%) |

All of it is the PKRU writes: the same run with the arena's protection key taken away (the
same vault memory, the same code, gates that write nothing; measured on the first version
of this change, before the layout below was slimmed) gave +0.4, −0.1 and −19.2 ns. So the vault memory itself (`memfd_secret`, the slot indirection) costs nothing
measurable; two gates cost about 48 ns, a little more on 16 KiB records.

An HTTPS request to a server is one read (one gate) and one write (one gate), however many
records each holds: about 48 ns per request, which is 0.9% of the 5.5 µs of server CPU a
small keep-alive request takes here (`json` below), and 0.2% of a 64 KiB response's
26.6 µs. That is an estimate from the gate's cost, not a measurement of the request: see
the next section for why.

## HTTPS end to end: below what this VM can resolve

`SERVERS="giong-http-tls giong-http-tls-vault" ENDPOINTS="json users bytes64k"
OUT=results/tls-vault bench/tls.sh 9 5` (`wrk-raw.csv`, `wrk-summary.txt`): one server
core, wrk on the other three, 50 keep-alive connections, nine interleaved rounds of 5 s.

| endpoint | req/s off | req/s on | median of the per-round ratio | server µs/request off / on |
|---|---:|---:|---:|---:|
| `json` | 180,199 | 172,330 | −0.05% (−11.5% to +8.0%) | 5.54 / 5.79 |
| `users` | 59,417 | 60,015 | +0.85% (−9.7% to +6.9%) | 16.73 / 16.60 |
| `bytes64k` | 37,138 | 35,505 | −0.40% (−21.5% to +4.6%) | 26.61 / 27.78 |

Rounds move by ±10% and more on this shared VM, so these runs neither show nor rule out a
cost of 1%. A machine of our own (bare metal) is the place to settle it; the gate cost
above is the number to trust until then. strace on the vault server shows what it set up:
one `pkey_alloc`, and per chunk `memfd_secret`, `pkey_mprotect` and `mseal`, all
succeeding.

## bench/instr

`scripts/instr.py measure --cases https,idle-https,idle-h2-tls,http1` on the base tree
(`instr-base.csv`), on this change (`instr-vault-off.csv`) and on this change with
`GIONG_TLS_VAULT=on` (`instr-vault-on.csv`). Under Valgrind the CPU reports no PKU
(Valgrind's CPUID clears OSPKE and it cannot run `RDPKRU`), so the vault runs there without
a protection key: these rows count the vault's memory and bookkeeping, not the gate (whose
cost is above). Medians of 3 rounds, io_uring / epoll:

| | base | vault off | vault on (no PKU) |
|---|---:|---:|---:|
| `https` instructions per request | 23,618.7 / 24,548.7 | 23,654.6 / 24,585.0 (+0.15%) | 23,662.4 / 24,599.7 |
| `idle-https` heap per connection | 927.6 / 984.3 | 919.6 / 976.3 (−8 B) | 952.2 / 1,009.0 |
| `idle-https` resident per connection | 3,897.3 / 3,692.5 | 3,858.4 / 3,776.5 | 4,079.6 / 3,876.9 |
| `idle-h2-tls` heap per connection | 3,306.2 / 3,267.0 | 3,298.2 / 3,259.0 (−8 B) | 3,330.8 / 3,291.6 |
| allocations per idle connection | 125.5 / 124.4 | 125.5 / 124.4 | 123.5 / 122.4 |
| `http1` instructions (control) | 6,425.5 / 7,267.8 | 6,425.4 / 7,267.7 | |

The `KeyVault` API on the acceptor and connector (a flag per connection, a check after
each handshake) was measured again after it landed (`instr-api-off.csv`, vault off):
`https` 23,649.2 / 24,584.8 instructions (+0.13% / +0.15% on base), heap per idle
connection unchanged (919.6 / 976.3, 3,298.2 / 3,259.0).

Off, the change costs 36 instructions per HTTPS request (both ends, four record calls:
the checks for a vaulted connection) and takes 8 bytes off each connection (`Records`
went from 352 to 344 bytes). On, an idle connection keeps 208 bytes in the vault (its two
keys' bytes and IVs, 48 bytes each, and a server's traffic secrets, 112): resident memory
per connection rises by about that (+221 / +100 B), and the heap by 32 B, the arena's list
of free slots (8 bytes per slot). The expanded keys (544 bytes each) go back to the vault
when a connection rests, as they went back to the heap before.

## Limits, stated

- The vault keeps keys from reads, not from code an attacker runs: such code can execute
  `WRPKRU` itself. Keeping the certificate key out of the process and sealing the process
  are separate pieces of work.
- What rustls holds during the handshake, a client's next-key secrets (rustls'
  `KernelConnection` keeps them) and a server whose configuration came from `from_rustls`
  without the secret catcher stay on the heap. kTLS connections hand their keys to the
  kernel.
- Copies the cipher leaves in registers and on the stack while it runs are not covered;
  building a key scrubs 8 KiB of the stack below the function that built it.
- Vault memory is never given back to the system: sealed pages cannot be unmapped. Freed
  slots are zeroed and reused, and a thread's arena goes to the next thread when it ends.
  `memfd_secret` pages count against `RLIMIT_MEMLOCK` (8 MiB by default on recent
  distributions: about 40,000 resting connections at 208 bytes, or 6,000 busy ones at
  1,296); past it the vault
  uses ordinary pages, still behind the protection key.
- The strong form needs x86-64 with PKU (Intel since Skylake-SP, AMD since Zen 3). arm64
  servers today have neither POE nor MTE exposed; there the vault is `memfd_secret` and
  sealing only.
