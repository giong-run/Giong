# giong-tls

TLS for the [giong](../README.md) runtime, built on [rustls](https://github.com/rustls/rustls)' handshake (TLS 1.2 and 1.3, no OpenSSL), with its own TLS 1.3 record layer and its own ML-KEM, ML-DSA, X25519 and P-384 beside the rest of *ring*'s cryptography: `TlsAcceptor` for servers, `TlsConnector` for clients.

```rust,no_run
use giong::net::TcpListener;
use giong_tls::{Certificates, TlsAcceptor};

fn main() -> std::io::Result<()> {
    let acceptor = TlsAcceptor::with_certificates(&Certificates::from_pem(
        &std::fs::read("cert.pem")?,
        &std::fs::read("key.pem")?,
    )?)?;

    giong::block_on(async move {
        let listener = TcpListener::bind("0.0.0.0:8443")?;
        loop {
            let tcp = listener.accept().await?;
            let acceptor = acceptor.clone();
            giong::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else { return };
                while let Ok(data) = tls.recv().await {
                    if data.is_empty() {
                        break; // the peer closed
                    }
                    if tls.write_all(data).await.0.is_err() {
                        break;
                    }
                }
                let _ = tls.shutdown().await;
            });
        }
    })
}
```

For HTTPS you do not need to write this loop yourself: turn on the `tls` feature of [`giong-http`](../giong-http/README.md) and call `Server::serve_tls`.

A client, checking the server's certificate against the certificate authorities installed on the machine:

```rust,no_run
use giong::net::TcpStream;
use giong_tls::TlsConnector;

fn main() -> std::io::Result<()> {
    let connector = TlsConnector::with_system_roots()?;

    giong::block_on(async move {
        let tcp = TcpStream::connect("example.com:443").await?;
        let tls = connector.connect("example.com", tcp).await?;
        let request = b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n";
        tls.write_all(request.to_vec()).await.0?;
        loop {
            let data = tls.recv().await?;
            if data.is_empty() {
                break;
            }
            print!("{}", String::from_utf8_lossy(&data));
        }
        Ok(())
    })
}
```

## API

| | |
|---|---|
| `TlsAcceptor::with_certificates(&certs)` | The certificates the server presents, a `Certificates` set: `Certificates::from_pem(cert, key)` makes one from a certificate chain and its private key in PEM form. TLS 1.2 and 1.3, the default rustls cipher suites, no client authentication, no ALPN (add it with `.alpn(..)`). Of the suites both sides allow, the server picks AES-128-GCM first, as Go's and BoringSSL's servers do (see [Handshakes](#handshakes)); a client that lists ChaCha20-Poly1305 before AES-GCM, as clients without AES instructions do, gets ChaCha20. The set can hold several chains, each handshake getting the first one valid for the name the client asked for (SNI) whose key makes signatures the client can check, and the first such of all when it asked for none or none matches; a Merkle Tree Certificate goes to the clients that can check it ([below](#merkle-tree-certificates)). `certs.add_pem(cert, key)` adds one; `certs.replace_pem(&[(cert, key), ..])` swaps the whole set while the server runs, for renewed certificates: every acceptor made from the set (or a clone of it) presents the new one from the next handshake on, connections already open are untouched, and on an error nothing changes. |
| `Certificates::from_pem_isolated(cert, key_file)` | The same, with the private key kept out of the server: a separate, sealed process reads `key_file` and signs the handshakes (see [Key process](#key-process)). `add_pem_isolated` and `replace_pem_isolated(&[(cert, key_file), ..])` as above. Linux only. |
| `.require_client_cert(ca_pem)`, `.request_client_cert(ca_pem)` | Mutual TLS: every client must present a certificate issued by one of these authorities, or may present one (`tls.peer_certificates()` says who did). A certificate from another authority fails the handshake either way. On an acceptor made with `from_rustls` they fail with `GIONG-E2013`. |
| `TlsAcceptor::from_rustls(config)` | Bring your own `rustls::ServerConfig`, for what the rest does not cover. Needs the `unstable-rustls` feature, which also re-exports `rustls` so that you use the matching version; outside the semver promise, because the rustls version may rise in a minor release (see [Stability](#stability)). |
| `.handshake_timeout(duration)` | The longest a handshake may take, 10 s by default. |
| `.ktls(Ktls::Auto)` | Kernel TLS: after the handshake the kernel encrypts and decrypts (see [below](#kernel-tls)). `Ktls::Off` by default. Also on `TlsConnector`. |
| `acceptor.accept(tcp)` | Runs the handshake and returns a `TlsStream`. |
| `TlsConnector::with_system_roots()` | Trusts the certificate authorities installed on the machine: `SSL_CERT_FILE` / `SSL_CERT_DIR` if set, otherwise the distribution's bundle (`/etc/ssl/certs/ca-certificates.crt` and the other usual places). A clear `NotFound` error if there are none, as in an image built `FROM scratch`. |
| `TlsConnector::with_webpki_roots()` | Mozilla's root certificates compiled into the program, for machines without a bundle. Needs the `webpki-roots` feature. |
| `TlsConnector::with_root_pem(pem)` | Trusts only the given authorities: a private CA, or a server's own self-signed certificate. A self-signed certificate must not be marked as an authority, which `openssl req -x509` does unless given `-addext "basicConstraints=critical,CA:FALSE"`: a server that presents an authority's certificate as its own is refused (`GIONG-E2004`), trusted or not. |
| `TlsConnector::with_root_pem_any_name(pem)` | Trusts only the given authorities and does not check the host name, for servers whose certificates name none (MySQL's generated ones, `ssl-mode=VERIFY_CA`). Use it only with an authority that signs for that server alone. |
| `TlsConnector::from_rustls(config)` | Bring your own `rustls::ClientConfig`. Needs the `unstable-rustls` feature, as `TlsAcceptor::from_rustls`. |
| `.alpn(&[b"h2", b"http/1.1"])`, `.client_auth(cert, key)` | Protocols to offer through ALPN; a client certificate for servers that ask for one (mutual TLS). |
| `connector.connect(name, tcp)` | Runs the handshake, checking that the certificate is valid for `name` (a DNS name, sent through SNI, or an IP address). A certificate for another name, expired, or from an unknown authority fails with `InvalidData` and a message saying which. Clones of a connector share a session cache, so reconnecting resumes the session. |
| `tls.recv()` | Decrypted data, as a `Received`: it derefs to `&[u8]`, can be passed straight to `write_all`, and `into_vec()` gives a `Vec<u8>`. An empty one means the peer closed. |
| `tls.received_close_notify()` | Whether the peer ended the connection with `close_notify`. Without it, the TCP connection merely closed, which anyone on the path can cause: check it before trusting data that ends where the connection ends. |
| `tls.write_all(buf)` | Encrypts and sends all of `buf` (a `Vec<u8>`, `Box<[u8]>`, `&'static [u8]`, ...), then hands the buffer back, like `TcpStream::write_all`. |
| `tls.write_all_vectored(bufs)` | The same for several buffers in order (a header and a body), without copying them into one first. |
| `tls.send_file(&file, offset, len)` | Sends a range of a `giong::fs::File`. With kernel TLS the kernel encrypts it straight from the page cache (`sendfile`), the fastest way to serve a file over TLS; otherwise it is read and encrypted in 256 KiB pieces. |
| `tls.shutdown()` | Sends `close_notify`, then closes the sending direction. `Ok` also when the peer has closed its socket already (`EPIPE`, `ECONNRESET`), since nobody is left to tell. |
| `tls.alpn_protocol()`, `tls.tcp()` | The protocol agreed through ALPN; the TCP socket underneath, for its addresses and options only (sending or receiving on it would corrupt the TLS stream). |
| `tls.peer_certificates()`, `tls.resumed()` | The certificate chain the other side presented; whether the handshake resumed an earlier session. |
| `tls.is_ktls()` | Whether the kernel encrypts this connection. |
| `giong_tls::ktls_support()`, `ktls_stats()` | What the running kernel can do for kernel TLS, in one line for a log; how many connections went to the kernel, stayed in the process, and changed keys. |

Things to remember:

1. `recv()` is cancel safe: wrapping it in a `timeout` loses no data.
2. `write_all()`, `write_all_vectored()` and `send_file()` are not. If the future is dropped in the middle of a TLS record, the record stream has been cut, so every later send returns an error instead of sending corrupt data. Data the peer already sent can still be received, and `shutdown()` still closes the TCP side.
3. One task may receive while others send on the same `TlsStream`. Each write goes out whole: two tasks writing at once never interleave their data, in the process or with kernel TLS. Only one task may receive at a time.
4. Data that arrived intact is always returned before an error that happened after it.
5. An empty `recv()` is the end of the stream, with or without `close_notify`. If the end of the stream is what marks the end of your data (an HTTP response without a length), check `received_close_notify()`: otherwise someone on the path could cut the data short.
6. A key encrypts at most 2^24 records with AES-GCM. TLS 1.3 then changes keys; TLS 1.2 cannot, so the connection sends `close_notify` and every later write fails with `GIONG-E2012`, in the process and with kernel TLS. Small writes reach the limit after 16.7 million of them: open a new connection then.

## Records after the handshake

rustls does every handshake and checks every certificate. Once a TLS 1.3 handshake is over, giong-tls takes the connection's traffic keys from rustls (the same hand-over kernel TLS uses) and encrypts and decrypts the records itself, with *ring*'s AES-GCM and ChaCha20-Poly1305, the same code rustls calls. A peer sees no difference, and neither does the program: `recv`, the writes, `shutdown`, `alpn_protocol`, `peer_certificates` and `resumed` work as before.

The record layer follows RFC 8446 §5 and does what rustls does where the RFC leaves a choice: it answers a malformed, oversized or tampered record, a record of an unexpected type and a handshake message not allowed after the handshake with the alert rustls sends, tolerates the same number of warning alerts and key updates, changes its own keys before a key has encrypted the suite's limit of records (2^24 with AES-GCM), answers a peer's key update request, hands session tickets to rustls so that the client's session cache gets them, and reads records however the bytes are split. What stays with rustls: TLS 1.2 connections, configurations given to `from_rustls` that do not set `enable_secret_extraction`, connections the kernel takes (`Ktls::Auto`), and every connection when the environment variable `GIONG_TLS_RECORDS` is `rustls`.

Why: a record no longer goes through rustls' general state machine, and an idle connection can give its expanded keys back. An HTTPS request through giong-http takes 13.3% fewer instructions (12.8% on epoll) and 8 allocations instead of 12; an idle HTTPS/1.1 connection, which gives its keys back after giong-http's `park_idle_after` (1 s), holds 2.7 KiB of heap instead of 4.9, and 8,000 of them take 27.7 MiB of resident memory instead of 44.7 (`bench/instr`, `bench/tls-idle.sh`; [`bench/results/tls-records/`](../bench/results/tls-records/README.md)). giong-http now also parks such a connection out of its task, and 8,000 take 19.3 MiB ([`bench/results/tls-park/`](../bench/results/tls-park/README.md)); its HTTP client and the database pools give back the keys of a pooled connection left idle (about 1.1 KiB each). A server keeps the TLS 1.3 key schedule itself after the handshake (the two traffic secrets, from which a `KeyUpdate` makes the next keys) and drops rustls' connection state, 664 bytes per connection: 8,000 idle HTTPS connections take 14.1 MiB ([`bench/results/tls-schedule/`](../bench/results/tls-schedule/README.md)). A client keeps rustls' state, which also takes the server's session tickets. The handshake costs what it did, plus about 4 allocations for the hand-over. With `GIONG_TLS_RECORDS=rustls` a request costs 0.2% more than before this change, for the secrets rustls now keeps ready to hand over.

## Key process

`Certificates::from_pem_isolated(cert, key_file)` never reads the private key into the server. It starts a small child process, the key process (`giong-tls-key-process` in `ps`), which reads `key_file`, checks the key, makes itself non-dumpable (another process of the same user, the server included, cannot ptrace it or read its memory), turns core dumps off, closes every descriptor it inherited, and seals itself with a seccomp filter: any system call but sending and receiving on the sockets it already has, memory without `PROT_EXEC`, random numbers, the clock, sleeping, futexes and exit kills it. From then on it only answers "sign these bytes with this scheme", over one `SOCK_SEQPACKET` socket per thread of the machine; rustls is given a signing key whose signatures come from there, and does everything else as before.

So a bug that lets an attacker read the server's memory, or run code in it, can at most ask for signatures while it lasts: it cannot take the key away and impersonate the service after the hole is closed. That is the guarantee, and its limits:

- The server's user can still read `key_file` from disk. Deny it to the server after start-up (Landlock, a container policy, or a file only another user can read) to keep the key out of reach entirely.
- The child is this program started again (`/proc/self/exe`, entered before `main`), so make the certificates before a sandbox that forbids running programs.
- The function that makes a program a key process runs in every program that links giong-tls, whoever starts it. It serves only a caller with the program's own rights: in a program that gets rights from its file (`setcap`, a set-user-ID or set-group-ID bit) it exits instead, so such a server cannot use a key process (`GIONG-E2030`); give it its rights from the service manager (systemd's `AmbientCapabilities=`, a socket passed in).
- A key process that dies (an OOM kill) fails full handshakes with `GIONG-E2031` until the certificates are loaded again (`replace_pem_isolated`); resumed handshakes go on. A key process that hangs holds the worker signing for it up to 2 seconds per full handshake before that handshake fails. It exits when the last set using it is dropped, and with the server.
- Linux on x86_64 and aarch64 only; elsewhere `GIONG-E2030`. Client certificates (`TlsConnector::client_auth`) still load their key into the process.

What it costs (`bench/key-process.sh`, [results](../bench/results/key-process/README.md), 4-vCPU cloud VM): only full handshakes sign, once each, so resumed ones cost the same. A full handshake took 11-12 µs more when the key process shares the server's core (+2.9% for ECDSA P-256 and Ed25519, +1.5% for RSA-2048, client and server together), and a server pinned to one core made 3.7% fewer full handshakes per second (6,553 instead of 6,805, ECDSA P-256). When the key process has to be woken on an idle core instead, a full handshake took 51-66 µs more (+8% to +15%) on that VM, where waking an idle virtual CPU is slow. The key process holds 316 KiB of its own memory (733 KiB proportional, the program's pages being shared) and adds about 2 ms to start-up.

## Key vault (off by default)

`KeyVault` keeps the keys of the records above (the expanded AEAD keys, the key bytes and IVs, and a server's traffic secrets) where a memory-read bug cannot reach them. Each thread gets an arena of `memfd_secret` pages (out of the kernel's direct map, never swapped or in a core dump), tagged with a memory protection key of its own (Intel and AMD PKU) and sealed with `mseal`. The thread's PKRU register denies that key except inside a gate: one around each read's records and one around each write's. A buffer over-read or use-after-free anywhere else in the process, on any thread, faults with `SEGV_PKUERR` instead of reading a key; a test reads a key without the gate and checks for exactly that.

```rust,no_run
use giong_tls::{Certificates, KeyVault, TlsAcceptor};

fn main() -> std::io::Result<()> {
    let certs = Certificates::from_pem(&std::fs::read("cert.pem")?, &std::fs::read("key.pem")?)?;
    let acceptor = TlsAcceptor::with_certificates(&certs)?.key_vault(KeyVault::Preferred)?;
    // ... accept connections as above
    Ok(())
}
```

| Mode | What it does |
|---|---|
| `KeyVault::Off` | The default: the keys stay on the heap with the rest of the connection. `GIONG_TLS_VAULT=on` in the environment turns it into `Preferred`, without a rebuild. |
| `KeyVault::Preferred` | The keys go into the vault with what the machine offers. A connection whose keys rustls keeps (TLS 1.2, a FIPS suite) keeps them on the heap. |
| `KeyVault::Required` | The keys go into the vault behind a protection key, or the connection fails: `.key_vault()` fails with `GIONG-E2014` without PKU, and a handshake whose keys rustls keeps fails with `GIONG-E2015` before any data. Connections kernel TLS takes are not refused: their keys are in the kernel. |

The cost is the gate: about 24 ns (two `WRPKRU`s), so about 48 ns per HTTPS request, 0.9% of a small keep-alive request's server CPU on our test VM and 0.2% of a 64 KiB response's. Off, the change costs 36 instructions per request and takes 8 bytes off each connection; on, a resting connection keeps 208 bytes in the vault ([`bench/results/tls-vault/`](../bench/results/tls-vault/README.md)). Without PKU (arm64, Valgrind) the vault is `memfd_secret` and sealing only; past `RLIMIT_MEMLOCK` it uses ordinary pages behind the protection key. It protects against reads, not against code an attacker runs, and not what rustls holds during the handshake or a client's next-key secrets.

## Kernel TLS

With kernel TLS (kTLS), rustls still does the handshake and checks the certificates; then giong-tls hands the connection's keys to the kernel, which encrypts what the program sends and decrypts what it receives. The program keeps the same `TlsStream` API, and the kernel can send encrypted data straight from its own buffers, which is what makes zero-copy sending possible over TLS.

```rust,no_run
use giong_tls::{Certificates, Ktls, TlsAcceptor};

fn main() -> std::io::Result<()> {
    let certs = Certificates::from_pem(&std::fs::read("cert.pem")?, &std::fs::read("key.pem")?)?;
    let acceptor = TlsAcceptor::with_certificates(&certs)?.ktls(Ktls::Auto)?;
    if let Some(why) = acceptor.ktls_unavailable() {
        eprintln!("kernel TLS is off: {why}");
    }
    // ... accept connections as above
    Ok(())
}
```

| Mode | What it does |
|---|---|
| `Ktls::Off` | The default: rustls encrypts in the process. |
| `Ktls::Auto` | The kernel takes a connection when it can do everything rustls would have done for it; otherwise the connection stays in the process. Fails because of kTLS only if the kernel then refuses keys it said it would take (`GIONG-E2010`): by then the connection cannot go back to the process. |
| `Ktls::Required` | The kernel takes every connection. `.ktls()` fails with `GIONG-E2009` if the kernel cannot, and so does a handshake on a stream that cannot be handed over. |

What the kernel needs, checked once per process on throwaway loopback sockets (`ktls_support()` says what it found):

- **Linux 5.15 or newer, except 6.0**, whose kernel TLS can crash the kernel when a connection closes: giong-tls refuses it and says why. Tested on 5.15, 6.1, Ubuntu's 6.8, 6.18 and 7.0.
- **The `tls` module.** `modprobe tls` on the host, or `tls` in `/etc/modules-load.d/`. A container cannot load it; the host has to. Distribution kernels build it as a module (tested on Ubuntu's).
- **Every cipher suite the configuration allows**, in both directions: AES-128-GCM, AES-256-GCM and ChaCha20-Poly1305 for TLS 1.2 and 1.3, which every kernel since 5.11 has.
- **For TLS 1.3, new keys on a live connection** (Linux 6.14 or newer): a peer may change its keys at any time with a `KeyUpdate`, and giong-tls changes its own before a key has encrypted 2^24 records. On older kernels `Auto` keeps configurations that allow TLS 1.3 in the process; `Required` takes them anyway, and a peer's `KeyUpdate` then ends the connection with `GIONG-E2011`. Linux 6.14+ takes every handshake record that starts with the byte 24 for a `KeyUpdate` and receives nothing more until it gets keys, also when the record is a later piece of a message split over records (a session ticket, say); giong-tls joins the messages itself and, when no `KeyUpdate` came, gives the kernel its keys back so that it goes on.

Two more cases stay in the process under `Auto` and fail under `Required`: a configuration that allows 0-RTT data, and a stream on which `TcpStream::recv` was used before the handshake (giong may hold bytes the kernel would never see; read a plaintext greeting with `TcpStream::read` instead). Once the kernel has taken a connection it behaves as before: session tickets reach the client's session cache, alerts and `close_notify` are handled as rustls handles them, renegotiation is refused, a tampered record is an error, `recv` is cancel safe, and a cancelled `write_all` stops the stream from sending.

### When it pays off

Kernel TLS is not faster by itself. Measured on bare metal (AMD EPYC 4345P, Linux 7.0, loopback, the server on one core, TLS 1.3 with AES-256-GCM, medians of five rounds; `bench/tls.sh` and `bench/http-client.sh`, recorded in [`bench/results/bare-metal-epyc-4345p/linux-7.0/ktls/`](../bench/results/bare-metal-epyc-4345p/linux-7.0/ktls/summary.txt)):

| What the server sends | rustls in the process | Kernel TLS | |
|---|---|---|---|
| **1 MiB from a file** (`send_file`, `Body::file`) | 4,484 req/s, 223 µs CPU each | **6,104 req/s, 164 µs** | **+36%** |
| 64 KiB from a file | 62,927 | 55,763 | −11% |
| 1 MiB from memory | 5,038 | 4,101 | −19% |
| 64 KiB from memory | 69,989 | 54,693 | −22% |
| A small JSON response | 414,168 | 347,206 | −16% |
| An 8 KB JSON response | 100,697 | 96,931 | −4% |
| A new connection per request | 14,306 | 13,255 | −7% |

On the receiving side (giong-http's client on one core) the kernel decrypting 64 KiB bodies gives +11% (63,273 → 70,492 req/s), 1 MiB bodies +6% with noisy rounds, and small JSON responses −8%. For comparison, nginx 1.24 on the same machine serves the 1 MiB file at 6,039 req/s with kernel TLS and `sendfile` (166 µs of CPU each), and at 3,547 with OpenSSL in the process.

Why: rustls with `ring`'s AES-GCM is fast, and data sent from memory has to be copied into pages the kernel allocates and zeroes for every record, which costs more than it saves. With `sendfile` nothing is copied: the profile of the 1 MiB file shows the ~20% that rustls spends copying (`pread`, then `send`) gone and the kernel's AVX-512 AES-GCM encrypting straight from the page cache. The next cost is page zeroing on allocation (`kernel_init_pages`, 11% of the kernel TLS server's time with `init_on_alloc=1`, Ubuntu's default); booting with `init_on_alloc=0` should remove most of it, which has not been measured. At 64 KiB per response the kernel's fixed costs still outweigh the copy saved; the crossover is somewhere between 64 KiB and 1 MiB.

So `Ktls::Off` stays the default. Use `Ktls::Auto` on a server whose large responses (hundreds of KiB and up) come from files through `send_file` or giong-http's `Body::file`, and on a client that downloads large bodies. Keep rustls in the process for small responses and for bodies built in memory. `bench/tls.sh` measures your own sizes: `SERVERS="giong-http-tls giong-http-ktls" ENDPOINTS="file64k file1m" bench/tls.sh`.

## Performance

Measured with `bench/tls.sh` on one core, with the same rustls and `ring` on both sides (4-vCPU VM, seven rounds, [`bench/results/tls/`](../bench/results/tls/README.md)): HTTPS through `giong-http` reaches 146.6k req/s on `/json` against 81.2k for Axum + rustls, and 48.7k against 18.5k with 8 KB responses. The handlers differ: giong-http's sends `/json` as a ready string and writes the 8 KB of JSON by hand, Axum's uses serde for both, a difference worth about 1.05 times on `/json` and 1.7 times on the 8 KB answer without TLS ([giong-web](../giong-web/README.md#performance)). Details and how to read the numbers are in [docs/BENCHMARKS.md](../docs/BENCHMARKS.md#https); kernel TLS has its own numbers [above](#when-it-pays-off).

### Handshakes

With a new connection for every request, giong-http + giong-tls does 8.4k per second against 7.1k for Axum + rustls (+18%), at 116 µs of server CPU per connection against 136, with p99 latency 4.2 ms against 7.1. giong-tls 0.8.0 did 6.8k (142 µs). Two things changed:

- **Fewer packets.** A TLS 1.3 server's session tickets wait for its first response (or for a receive that would have to wait) instead of going out alone, `shutdown` sends `close_notify` in the same segment as the FIN, and the head and body of one write go out in one send. Both directions together: 14.4 TCP segments per connection, against 16.5 for 0.8.0 and 14.0 for Axum.
- **AES-128-GCM first.** `TlsAcceptor::with_certificates` picks it whatever order the client lists, as Go's and BoringSSL's servers do. OpenSSL's clients (wrk, curl, Python) list AES-256-GCM first, and its TLS 1.3 suite hashes with SHA-384, about a sixth of a resumed handshake's CPU time; SHA-256 runs in hardware on current processors. Bulk encryption gains too: 64 KiB responses went from 26.3k to 31.9k per second. Browsers list AES-128-GCM first already. A client that lists ChaCha20-Poly1305 before every AES-GCM suite (one without AES instructions) gets ChaCha20.

Most of the handshake gain is the cipher suite: Axum with its rustls set to the same order reaches the same 8.4k (116 µs), with p99 latency 6.2 ms. An acceptor made with `TlsAcceptor::from_rustls` uses the configuration as given. wrk resumes sessions, so these are resumed handshakes; a full handshake adds the certificate's signature, which is the same cryptography on both sides.

### Memory

8,000 idle HTTPS connections to one worker of giong-http take 14.1 MiB of resident memory, 1.23 KiB each, and 32.5 MiB with HTTP/2, since 1.6.10, where a connection that rests leaves its task and gives its record keys back ([`bench/results/tls-schedule/`](../bench/results/tls-schedule/README.md)). How it got there: before that, an idle connection, encrypted in the process, held 2.7 KiB of heap once it had rested (`bench/instr`'s `idle-https`, which counts the server's side after a handshake and one request; see [Records after the handshake](#records-after-the-handshake)), down from 4.9 KiB before giong-tls encrypted records itself and 10.8 KiB before 1.5.2, and 3.9 KiB with HTTP/2 (`idle-h2-tls`, 6.0 KiB before, 9.5 KiB before 1.5.2); 8,000 of them took 27.7 MiB (44.7 before, 89.8 before 1.5.2), and 38.1 MiB with HTTP/2 (54.3 before; [`bench/results/h2-tls-rest/`](../bench/results/h2-tls-rest/README.md)) (`bench/tls-idle.sh`, [`bench/results/tls-idle/`](../bench/results/tls-idle/README.md), [`bench/results/h2-idle-memory/`](../bench/results/h2-idle-memory/README.md)). For comparison, on bare metal in November 2026 nginx 1.24 with OpenSSL took 15.4 KiB of resident memory per idle HTTPS connection at 20,000 connections, on top of the 64 MiB it allocates for its slots up front, where giong-http 0.8.0 took 10.5 ([small box](../bench/results/bare-metal-epyc-4345p/linux-7.0/README.md)).

- **No receive buffer while idle.** rustls runs through its unbuffered API: received bytes are processed from a scratch buffer each thread shares, and a connection keeps bytes of its own only while it holds part of a record. rustls' buffered connection kept a 4 KiB buffer for the life of every connection.
- **No send buffer while idle.** Outgoing records are written through scratch buffers each thread shares (up to four of up to 16 KiB), where every stream kept its own.
- **No room for sends in a waiting receive.** On an established stream a receive only ever sends a key update or an alert, which go out without waiting, so a waiting `TlsStream::recv` is 136 bytes; it held 640, room for the handshake's sends, in every idle connection's task.
- What is left is mostly the connection's task and its TLS state: the 32-byte traffic secrets, rustls' state kept for key updates and session tickets, and the peer's certificates when it sent any. The expanded keys are built again, once, when the next record comes or goes.

Requests cost the same or less: 1.1% fewer instructions per HTTPS request (`bench/instr`'s `https`, client and server), and `bench/tls.sh` measured no loss on any endpoint (requests per second, median of five rounds, against 1cb2988: small JSON +1.5%, 8.5 KiB JSON +7.8%, new connections +3.8%, 64 KiB answers +2.3%, with less server CPU per request on all four).

## Stability

The stable API uses only giong-tls's own types and `CertificateDer` from `rustls-pki-types` 1.x, so a new rustls version, which giong-tls will take up as it comes, changes nothing for code that uses it. What takes rustls' types (`from_rustls`, `KtlsSupport::supports`, the `rustls` re-export) needs the `unstable-rustls` feature and follows the rustls version giong-tls uses. `TlsAcceptor::new`, `TlsConnector::new` and `TlsConnector::with_roots` are deprecated and go in 1.0.0.

## Post-quantum key exchange

Servers and clients offer X25519MLKEM768 first (RFC 10024): X25519 combined with ML-KEM-768 (FIPS 203), secret as long as either holds. Traffic recorded today then stays secret from an attacker who gets a quantum computer later, which is the part of post-quantum security that cannot be added afterwards. Certificates keep their classical signatures: forging one takes the quantum computer at the time of the connection. Peers that do not know the group agree on X25519 as before, in the same round trips, because the client sends an X25519 share alongside and the server goes by the client's order: rustls' own servers since 0.23.49 take secp384r1 from such a client wherever it lists it, for one more round trip. TLS 1.2 has no such group and is unchanged.

X25519 is giong-tls' own too (`src/pq/x25519.rs`), in X25519MLKEM768 and in the plain X25519 group, in place of *ring*'s: on x86-64 processors with BMI2, ADX and AVX2 the Montgomery ladder runs as one block of assembly with `mulx`, `adcx` and `adox`, and a public key comes from a table of edwards25519 multiples; elsewhere the same algorithms run in Rust. It is checked against every Wycheproof X25519 case (518), against *ring* in handshakes both ways (TLS 1.3 and 1.2) and byte for byte by the fuzz target `x25519_reference`, and for constant time like the rest of `src/pq` (`scripts/ct.sh`). A server's side of a key exchange takes 26.4 µs instead of 48.6 with *ring* (aws-lc-rs: 26.3), a client's 28.2 instead of 49.1 (aws-lc-rs: 25.7): [results](../bench/results/x25519/README.md). `GIONG_TLS_KX=classical` keeps *ring*'s X25519. ML-KEM-768 and the SHA-3 under it are giong-tls' own (`src/pq`: no branch, table index or division that depends on a secret; its `unsafe` is the volatile writes that wipe secrets and, on x86-64, what runs code for AVX2 where the processor has it: the same safe text compiled a second time, and the NTTs, the sampling of the matrix and Keccak on four states at once with AVX2 intrinsics, the last compiled once more for AVX-512VL where the processor has that too and the compiler is Rust 1.89 or later), since *ring* has neither and the crates that do need a C toolchain or a newer Rust than giong-tls' 1.80. It is checked against every ML-KEM-768 case of NIST's ACVP server (key generation, encapsulation, decapsulation with changed ciphertexts, key checks), against the digest of 10,000 accumulated rounds that Go's `crypto/mlkem` checks itself with, by handshakes with aws-lc-rs' X25519MLKEM768 in both directions, and byte for byte against libcrux's formally verified ML-KEM-768 by the fuzz target `mlkem_reference`; `key_shares` fuzzes what a peer can send. The vectors and the fuzz target go through both codes, the one for AVX2 and the one for any processor, and unit tests check that each AVX2 kernel gives the plain one's numbers bit for bit. It has had no independent audit.

What it costs, per new connection (`bench/tls-handshake.sh`, [results](../bench/results/tls-handshake/README.md)): the ClientHello grows by 1,222 bytes and the ServerHello by 1,088; client and server together run 4.47 M instructions for a full handshake instead of 3.85 M (+16%) and 2.90 M for a resumed one instead of 2.20 M (+31%), which on the test machine was about 35 µs more (337 µs instead of 303 and 206 instead of 171, medians of nine rounds). ML-KEM-768 itself is 23 µs of that for a key pair, an encapsulation and a decapsulation, against 36 µs for aws-lc-rs' (each of the three is faster: 7.7, 8.8 and 6.4 µs against 10.7, 11.5 and 13.6); 26 µs on a processor with AVX2 but not AVX-512VL. On a processor without AVX2, and on other architectures, it is 5.14 M and 3.56 M instructions and about 56 µs of ML-KEM. tokio-rustls with rustls' defaults (aws-lc-rs, the same group) runs 4.35 M and 2.89 M instructions, 3% and 0.3% fewer, but takes 373 and 252 µs: giong-tls is 10% and 18% faster. Part of that is the cipher suite: giong-tls picks AES-128-GCM with SHA-256 here, tokio-rustls by rustls' default AES-256-GCM with SHA-384 (tokio-rustls with AES-128-GCM first was not measured). With giong-tls' own X25519 (`bench/x25519.sh`, [results](../bench/results/x25519/README.md), another run on the same VM) the post-quantum handshake, with the same difference in suites, runs 3.75 M and 2.17 M instructions, 13.6% and 24.8% fewer than tokio-rustls on aws-lc-rs, and takes 301 and 168 µs against 370 and 244: about what giong-tls' classical handshake on *ring*'s X25519 takes. Nothing changes after the handshake.

Each worker counts the handshakes it completes by what they agreed on. `giong::observe::snapshot()` lists them as a source of kind `tls` named `key exchange`, with `post_quantum`, `classical`, `resumed_without` (TLS 1.2 sessions resumed, which have no exchange of their own) and `refused_classical` (below), and giong-mcp's `sources` tool reports them: the share of a service's connections that a recording could still be decrypted from later.

SecP384r1MLKEM1024 (draft-ietf-tls-ecdhe-mlkem, codepoint 0x11ED) is there too, after X25519MLKEM768: P-384 ECDH with ML-KEM-1024, the parameters NSA's CNSA 2.0 names, for peers that ask for them. A client giong-tls builds names it in its list of groups but still sends X25519MLKEM768's key share first; a server takes it from a client that sends it, in one round trip. Both halves are giong-tls' own: the P-384 [below](#p-384), and ML-KEM-1024, the same code as ML-KEM-768 with four polynomials a vector and 11 and 5 bits a coefficient in the ciphertext. The client's share and the server's are 1,665 bytes each, the secret the 48 bytes of ECDH then the 32 of ML-KEM. ML-KEM-1024 is checked against every case of NIST's ACVP server for it and byte for byte against libcrux's by `mlkem_reference`, the group by handshakes both ways with one put together from aws-lc-rs' secp384r1 and ML-KEM-1024 (rustls has no such group), and both for constant time by `scripts/ct.sh`. A client's side takes 184 µs against 198 µs for the aws-lc-rs parts, a server's 168 µs against 175 µs, and ML-KEM-1024 alone 34 µs against 48 µs ([results](../bench/results/p384-secret/README.md)). TLS 1.2 has no such group.

`GIONG_TLS_KX=classical` in the environment (read once per process) keeps X25519 first, *ring*'s, for a network path that drops a ClientHello of two packets. `GIONG_TLS_KX=post-quantum-only` goes the other way: X25519MLKEM768 and SecP384r1MLKEM1024 are the only groups offered and accepted, so a peer with neither, or one that offers TLS 1.2 alone, is refused with [`GIONG-E2016`](../docs/errors/E2016.md) on both sides, and counted as `refused_classical`. It is meant for the links between a service's own parts (internal mTLS, a database on OpenSSL 3.5), where NSA's advisory of December 2026 asks to "block fallback to classical defaults": a fallback to X25519 alone leaves a recording that a quantum computer, or a break of 256-bit elliptic curves, could decrypt. A value giong-tls does not know (`hybrid` included: the default is the variable unset) is taken as `post-quantum-only` and said so once on standard error and in each refusal, so a typing slip never lets classical peers through; `GIONG_TLS_SIG` takes an unknown value as `classical`. Configurations given to `from_rustls` keep their own provider. With the `post-quantum` feature giong-tls uses aws-lc-rs instead of *ring* for all its cryptography and offers aws-lc-rs' X25519MLKEM768; building it needs a C compiler and CMake.

## Post-quantum certificates

Certificates and TLS 1.3 handshakes signed with ML-DSA-44, ML-DSA-65 or ML-DSA-87 (FIPS 204; certificates as RFC 9881 lays them out, handshakes with the schemes 0x0904-0x0906 of draft-ietf-tls-mldsa) are verified like any other: a client accepts a server whose chain is ML-DSA, a server that asks for client certificates accepts ML-DSA ones, and a chain may mix the three sets. Public CAs issue none yet; a private PKI (a service mesh, internal mTLS, a database on OpenSSL 3.5) can today, and a signature stays unforgeable by a quantum computer only if it is one. A client offers the three schemes after the others, as rustls with aws-lc-rs does, so nothing changes against a classical server.

The verification is giong-tls' own (`src/pq/mldsa.rs`, on the SHA-3 and four-way Keccak of the key exchange), since *ring* has none. It reads only public data. It is checked against every pure ML-DSA sigVer case of NIST's ACVP server (135 cases; the repository keeps one per kind of failure and set, 45), against a chain and a signature OpenSSL 3.5 made (root ML-DSA-87, intermediate ML-DSA-65, leaf ML-DSA-44), by handshakes with OpenSSL 3.5 in both directions and with rustls on aws-lc-rs (a server signing with ML-DSA, and a client presenting an ML-DSA certificate), and against libcrux's formally verified ML-DSA by the fuzz target `mldsa_reference`, which also feeds it keys and signatures made of arbitrary bytes. It has had no independent audit.

The cost is on the wire: an ML-DSA-65 chain (leaf and intermediate) makes the server's first flight 14,862 bytes instead of 1,364 with ECDSA P-256, just over the 10 segments a TCP connection may send before its first acknowledgement, so a cold connection takes one more round trip. Checking it is not a cost any more on a processor with AVX2: one ML-DSA-65 verification takes 27 µs here against 40 µs for aws-lc-rs' (35.6 µs with AVX2 but not AVX-512VL; giong-tls' code without AVX2 takes 91 µs, 2.3 times as long as aws-lc-rs' with AVX2; aws-lc-rs without AVX2 was not measured), and a client spends 194 µs on a full handshake with an ML-DSA-65 chain against 242 µs with ECDSA P-256 and 240 µs for rustls on aws-lc-rs with the same chain; numbers and method in [`bench/results/mldsa`](../bench/results/mldsa/README.md).

Certificate compression (RFC 8879) saves only about 230 of those bytes, since keys and signatures do not compress. What does help, in a private PKI, is leaving the intermediate out: give clients the intermediate's certificate as their anchor (`TlsConnector::with_root_pem`) and the server a PEM with its leaf alone. The flight is then 9,312 bytes, inside one window, and a client checks two signatures instead of three (154 µs). The cost is that clients must have a new intermediate before a server uses it. Merkle Tree Certificates ([below](#merkle-tree-certificates)) are the web's answer to the same problem.

A server or client can also hold an ML-DSA certificate of its own. `Certificates::from_pem`, `Certificates::from_pem_isolated` (the key in its [own process](#key-process)) and `TlsConnector::client_auth` take an ML-DSA private key in PKCS#8 as RFC 9881 lays it out (the 32-byte seed, the expanded key, or both, as OpenSSL 3.5 writes them), and the handshake signs with it. The signing is giong-tls' own too (`src/pq/mldsa_sign.rs`): hedged, with 32 fresh random bytes each time, as FIPS 204 recommends. It is checked against every pure ML-DSA keyGen and sigGen case of NIST's ACVP server (345 cases; the repository keeps 27), by handshakes whose ML-DSA signatures aws-lc-rs checks, with keys OpenSSL 3.5 made, and against libcrux's ML-DSA byte for byte by the fuzz target `mldsa_sign_reference` (`mldsa_private_key` feeds the key reader arbitrary bytes). Unlike the verification it handles a secret, so `scripts/ct.sh` checks key generation, key loading and signing for constant time on every pull request, like ML-KEM. One ML-DSA-65 signature takes 110 µs here against 128 µs for aws-lc-rs' (11% to 27% faster over the three sets), and making a key from a seed 39 µs against 42 µs (4% to 11% faster with AVX-512; with AVX2 alone 11% to 13% slower, once per process). Without AVX2, giong-tls' signing takes 1.9 to 2.2 times as long as aws-lc-rs' with AVX2 and making a key 2.3 to 2.5 times (aws-lc-rs without AVX2 was not measured); arm64 runs the same portable code, for verification too, and was not measured. Numbers in [`bench/results/mldsa-sign`](../bench/results/mldsa-sign/README.md). It has had no independent audit, and none of giong-tls is FIPS 140-validated.

`GIONG_TLS_SIG=classical` in the environment (read once per process) leaves the signature algorithms as *ring* has them and refuses ML-DSA private keys, should a fault be found in this code before an upgrade can be made. With the `post-quantum` feature aws-lc-rs verifies and signs ML-DSA itself.

## Merkle Tree Certificates

A Merkle Tree Certificate (MTC, draft-ietf-plants-merkle-tree-certs-09) replaces the chain of signatures by one signature of the authority over many certificates and a proof that this one is among them: the post-quantum certificate Chrome takes on the public web. It is a file like any other to `Certificates::from_pem` and `add_pem`, with an ML-DSA key. Most clients refuse it, and some of them (Python, Node and Go, with OpenSSL 3.5 or Go 1.27) offer ML-DSA signatures all the same, so a server needs an ordinary certificate for the same name beside it and has to tell the clients apart:

```rust,no_run
use giong_tls::{Certificates, TlsAcceptor};
use std::fs::read;

fn acceptor() -> std::io::Result<TlsAcceptor> {
    let certs = Certificates::from_pem(&read("ecdsa.pem")?, &read("ecdsa.key")?)?;
    // The order does not matter.
    certs.add_pem(&read("merkle-tree.pem")?, &read("ml-dsa.key")?)?;
    TlsAcceptor::with_certificates(&certs)
}
```

giong-tls sends the MTC to a client that offers TLS 1.3, names the certificate's authority (or a landmark of its log) in the extension `trust_anchors` (draft-ietf-tls-trust-anchor-ids-08) and checks signatures of the certificate's key; every other client gets the ordinary one. It reads the authority from the certificate's issuer, and from the `CERTIFICATE PROPERTIES` an authority may put in the PEM file. Checked with Chrome 161, which names the authorities it trusts, and with Python, curl and Go, in both orders. A server with one certificate presents it to everyone, as before.

Not there: the answer to `trust_anchors` in the handshake, which the draft asks servers for and rustls 0.23 cannot send (Chrome 161 takes the certificate without it); landmark certificates (the smaller kind, without signatures), which need that answer and are not chosen while there is another certificate for the name; a `TlsConnector` that checks an MTC; HTTP/3, whose server holds one certificate. An authority added to Chrome by policy is trusted but not named, so its clients get the ordinary certificate. The fuzz target `trust_anchors` feeds all that is read for the choice arbitrary bytes.

## P-384

Chains signed with ECDSA on P-384 are what a PKI moves to as 256-bit curves fall out of favour (Chrome and Edge stop trusting P-256 authority keys on 2027-03-15), and *ring*'s code for that curve is about three times slower than its P-256. giong-tls verifies P-384 signatures itself (`src/pq/p384.rs`, SHA-384 and SHA-256, in certificates and in CertificateVerify, on the client and the server), in place of *ring*'s: one verification takes 136 µs here against 506 µs for *ring* and 165 µs for aws-lc-rs (192 µs on a processor without BMI2 and ADX, and on other architectures), and a client spends 609 µs on a full handshake with a P-384 chain (leaf and intermediate) against 2,048 µs on *ring* alone and 744 µs for rustls on aws-lc-rs. Numbers and method in [`bench/results/p384`](../bench/results/p384/README.md).

It reads only public data (a key, a message, a signature), so it may branch on it: width-7 NAF digits against a table of G made once per process, width-5 against a table of the key made per signature, Montgomery products and squares reduced by the prime's shape, each one block of `mulx`/`adcx`/`adox` (inline assembly, the one `unsafe` there) where the processor has BMI2 and ADX, and inversions by division steps that stop as soon as they are done. It is checked against every P-384 case of Project Wycheproof (976, SHA-384 and SHA-256), against *ring* on signatures it makes and on the same signatures, keys and messages changed, by chains rcgen makes checked through rustls, and against *ring* on any input by the fuzz target `p384_reference`, where RustCrypto's `p384` makes the keys and signatures. `GIONG_TLS_SIG=classical` goes back to *ring*'s verification, with ML-DSA's.

A P-384 private key signs with giong-tls' code too, and the key exchange on secp384r1 is giong-tls' (`src/pq/p384_secret.rs`). `Certificates::from_pem`, `Certificates::from_pem_isolated` and `TlsConnector::client_auth` take the key in PKCS#8 or SEC 1 (`EC PRIVATE KEY`) as before; a public key written beside it must be its own. One signature takes 34.5 µs here against 282 µs for *ring* and 68.5 µs for aws-lc-rs, a key pair 29.7 µs against 42.3 µs for aws-lc-rs, and a server spends 191 µs of its own work on a full handshake with a P-384 key and secp384r1, against 545 µs on *ring* alone and 212 µs for rustls on aws-lc-rs (it makes its key pair and the shared secret with one inversion). The shared secret alone is still 6% slower than aws-lc-rs' (126 µs against 119 µs), so a client's ECDH is 3% slower (164 µs against 160 µs). Numbers and method in [`bench/results/p384-secret`](../bench/results/p384-secret/README.md).

This code holds secrets, so it takes no decision on them: the scalar is recoded into signed 5-bit digits, every table entry is read and the wanted one kept by a mask, multiples of G are added as affine points to a Jacobian sum (no addition of a point to itself or its negation can occur for a scalar below the group order, and a zero digit or the empty sum is masked), a peer's point is multiplied with Jacobian doublings and the last addition done with complete formulas (Renes, Costello and Batina, 2016), the only one where the sum can meet the added point; inversions are Bernstein and Yang's division steps, a fixed 1,121 of them (their bound for 384 bits), and the nonce is hedged, made with SHA-512 from the key, the message's hash and 32 fresh random bytes, so a weak random source alone does not leak the key and no two messages share one. `scripts/ct.sh` checks key generation, ECDH and signing for constant time on every pull request, like ML-KEM and ML-DSA; it found LLVM turning two of the masks into branches, which a value barrier now prevents. Keys *ring* and rcgen write load as theirs, *ring* verifies its signatures, handshakes with *ring* on the other side agree on secp384r1 in TLS 1.3 and TLS 1.2, and the fuzz target `p384_private_key` reads any bytes as a key and checks that every PKCS#8 key *ring* loads loads here as the same key. `GIONG_TLS_SIG=classical` also leaves P-384 keys to *ring*, and `GIONG_TLS_KX=classical` leaves secp384r1 to *ring* with the other groups. None of this has had an independent audit.

## Not there yet

HashML-DSA (pre-hashed ML-DSA, which TLS does not use). Checking certificate revocation on the client side (rustls can, through `TlsConnector::from_rustls` with your own verifier). All of them can be added in 1.x without breaking anything. The crate has had a [security review](../docs/reviews/2026-11-giong-tls.md) by the project's AI agent, which found and fixed two issues in its users, and a second one for kernel TLS, but no independent audit yet. The handshake and the cryptography are rustls's and *ring*'s, except ML-KEM-768 and ML-KEM-1024 ([above](#post-quantum-key-exchange)), ML-DSA ([above](#post-quantum-certificates)) and P-384 ([above](#p-384)); after a TLS 1.3 handshake the record layer is giong-tls's own ([above](#records-after-the-handshake); `GIONG_TLS_RECORDS=rustls` keeps rustls'), and the kernel's once it takes a connection.

## Tests

`cargo test -p giong-tls --all-features`: 17 server tests on real sockets with a rustls client (TLS 1.2 and 1.3, 4 MB in each direction, the cipher suite `with_certificates` picks for clients listing suites in OpenSSL's, a browser's and a phone's order, a vectored write of a header, a large body and a trailer, a file read and encrypted in the process, ALPN and a server from PEM that offers none, `recv` cancelled over and over, and dropped at the poll that sends the server's session tickets with the stream still able to send, two tasks sending at once, a write cancelled half way and a shutdown after it, broken or stalled handshakes, records arriving one byte at a time, a forged record after the handshake, random bytes instead of a handshake, `close_notify` told apart from a cut connection); 2 tests in `tests/writes.rs` (three tasks writing 1 MiB each at once, plain and vectored, arrive whole and in order; a TLS 1.2 write past the cipher suite's record limit fails with `GIONG-E2012` instead of vanishing) and one in `tests/memory.rs` (after a 1 MiB write, a connection pair keeps less than 48 KiB more than before it); 3 tests in `tests/key_process.rs` (handshakes signed through a key process for ECDSA P-256, P-384 and Ed25519 keys, TLS 1.3 and 1.2, the child sealed with seccomp, keeping no descriptor the server left open across exec, and gone with the last set using it; a missing file, a file without a key and another certificate's key refused with their codes; a killed key process failing a handshake with `GIONG-E2031` until `replace_pem_isolated`); 5 server tests through the stable API alone in `tests/server.rs` (the certificate picked by the name the client asks for, and a client refusing the fallback; certificates replaced while serving, a connection opened before keeping its own; client certificates required, with ALPN kept, a client without one and one from another authority refused; requested and missing; `GIONG-E2013` on an acceptor from `from_rustls`); 16 client tests against giong's own server and a blocking rustls server (TLS 1.2 and 1.3 with 4 MB each way, a certificate for another name, an unknown authority, a self-signed certificate marked as an authority refused with the reason and the `openssl` option that fixes it, an IP address as the name, ALPN, mutual TLS with and without a client certificate, session resumption, also from a server that only reads, a server that never answers or hangs up mid-handshake); 13 unit tests for choosing a certificate by name, records a receive could not send whole going out first and in order, replacing a set all or nothing, the post-quantum key exchange coming first with the feature, finding the machine's certificates, parsing server names, a connection keeping a receive buffer only while it holds part of a record, telling clients that want ChaCha20 apart, and when keys are extracted; 6 documentation examples.

Kernel TLS has 23 tests in `tests/ktls.rs`, one in `tests/writes.rs` and 9 unit tests in `src/ktls.rs`: every cipher suite with the kernel on the server, the client or both sides, with plain and vectored writes and files sent with `sendfile` (whole, a range, and past the file's end); interoperation with blocking rustls peers; data sent in the same write as the last handshake message, and a key update sent in it too; ALPN, peer certificates and session resumption (TLS 1.3 tickets arrive through the kernel) after the handoff; key updates from either peer, and a key used up (new keys on TLS 1.3 with Linux 6.14+, `close_notify` and `GIONG-E2012` otherwise); the TLS 1.2 nonces read off the wire, so the kernel never reuses one rustls used; a tampered record; alerts, renegotiation requests and records of unexpected types, also in the middle of a handshake message split over records; a peer that cuts its records to 32 bytes, so the handoff comes in the middle of a record; a session ticket cut so that its later records start with the byte of a `KeyUpdate`, which Linux 6.14+ takes for one; `recv` cancelled over and over, and dropped as it answers a key update, a cancelled write, vectored write or file send, one task receiving while another sends, and three tasks writing at once; a stream already read with `recv`; and what `Auto` and `Required` do on a machine without the module. The fuzz target `ktls_records` (`cd giong-tls && cargo +nightly fuzz run ktls_records`) checks what the kernel path reads of the peer's records itself, the record framing during the handshake and the handshake messages after it, however the bytes are split; a unit test runs the same checks on 3,000 streams in every `cargo test`. Most of the tests need the `tls` module and pass without it, saying so, unless `GIONG_KTLS_REQUIRED` is set; `KTLS=1 scripts/kernels.sh 5.15.225 6.1.155 6.18.63` runs them on real kernels in QEMU, with and without key updates (CI also runs Ubuntu's 6.8).

The record layer giong-tls uses after a TLS 1.3 handshake ([above](#records-after-the-handshake)) has 16 unit tests in `src/records.rs`: every TLS 1.3 suite carrying data both ways, up to three full records and a piece; TLS 1.2 staying with rustls; giong-tls' records on one end of a connection and rustls on the other, a key update request included; key updates both ways and at the record limit; keys built again after an idle connection gave them back; session resumption with tickets the record layer read; malformed, oversized and tampered records answered with rustls' alerts; handshake messages a client may not send; `close_notify`, and a `user_canceled` warning tolerated; records split at every byte; 300 random streams of data, raw records of any type, key updates, padding and corrupted bytes, checked against what was sent; and the fuzz target's seeds. The fuzz target `records` (`cd giong-tls && cargo +nightly fuzz run records`) runs the same checks on what libFuzzer makes up.

A soak test (`tests/soak.rs`, ignored by default; `scripts/check.sh soak tls`, or `GIONG_SOAK_SECS=3600 cargo test --release -p giong-tls --all-features --test soak -- --ignored --nocapture`) churns TLS connections between giong's own acceptor and connector on every worker for as long as asked: TLS 1.3 and 1.2, resumed sessions and full handshakes, kernel TLS on half the stream ends where the `tls` module is loaded, clean closes checked for `close_notify` on both sides, dropped connections, handshakes given up part-way, receives cancelled and taken up again with every byte checked, and writes cancelled inside a record. Afterwards no descriptor, memory or driver state may be left over. CI runs it for two hours every night, on the runner's kernel and on Linux 6.18 in QEMU, both with kernel TLS.

Twelve end-to-end HTTPS tests live in `giong-http` (`cargo test -p giong-http --features tls`).
