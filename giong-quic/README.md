# giong-quic

QUIC (RFC 9000) for the [giong](https://github.com/giong-run/Giong) runtime: endpoints, connections, bidirectional and unidirectional streams, and 0-RTT, with TLS 1.3 from [rustls](https://github.com/rustls/rustls). It carries giong-http's HTTP/3 server (`Server::serve_h3`) and client, behind giong-http's `http3` feature.

Every worker runs its own endpoint on the same port, and a connection stays on one worker for its whole life, so there is no lock between connections. Connection IDs name their worker: when a client's address changes (a NAT rebinding) and the kernel delivers its packets to another worker, that worker passes them on.

```rust,no_run
use giong_quic::{Endpoint, ServerConfig};

fn tls() -> rustls::ServerConfig {
    // A rustls configuration that allows TLS 1.3 and names an ALPN protocol.
    unimplemented!()
}

fn main() -> std::io::Result<()> {
    giong::block_on(async {
        let ep = Endpoint::server("0.0.0.0:4433".parse().unwrap(), ServerConfig::new(tls())?)?;
        while let Some(conn) = ep.accept().await {
            giong::spawn(async move {
                // Each stream is answered with its own bytes.
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let req = recv.read_to_end(64 * 1024).await?;
                    send.write_all(&req).await?;
                    send.finish()?;
                }
                std::io::Result::Ok(())
            });
        }
        Ok(())
    })
}
```

Errors are `io::Error`s carrying a giong error code (`GIONG-E3601` to `GIONG-E3605`) that says what happened and how to fix it; see [docs/errors](https://github.com/giong-run/Giong/tree/main/docs/errors).

The engine underneath is giong's own, built for io_uring and one core per connection. quinn-proto, the engine of earlier releases, is there too: `GIONG_QUIC_ENGINE=quinn` in the environment of a process runs its endpoints on it, and nothing of either appears in the API. Both pass h3spec (86 of 86); in the QUIC interop runner (2026-12-26) giong-quic passes 169 cases on its own and 157 on quinn-proto, five of the difference Retry cases, which giong's test endpoint can switch on only for its own ([results](interop/RESULTS.md)). Between two machines giong's own answers 9% more small requests on one core than quinn does and 12% more than on quinn-proto, moves 19.1 Gbit/s in bulk against their 14.5 and 17.1, and holds a silent HTTP/3 connection in 3.1 KB instead of 32; it is 4 to 7% slower than quinn where every tenth packet is lost, and 5% on a clean path of 20 ms ([measured](https://github.com/giong-run/Giong/blob/main/docs/BENCHMARKS.md#the-native-engine)).

Both engines write `tracing` events at the `debug` and `trace` levels: giong's own tells of each connection when it is there, when it moves to another address and why it ended, by a name (`conn`) that is the same at both ends, and of the clients it turns away. `giong_quic=debug` is the filter that shows them (`quinn_proto=debug` for the other engine). Their text and fields are for people, and may change in any release.

The configurations giong-quic builds itself (`ServerConfig::with_single_cert`, `ClientConfig::with_roots` and the others that take certificates) offer X25519MLKEM768 first: the post-quantum key exchange of [giong-tls](https://github.com/giong-run/Giong/tree/main/giong-tls#post-quantum-key-exchange), on the same ML-KEM-768 (a copy of giong-tls' `src/pq`, checked to be identical), and SecP384r1MLKEM1024 (P-384 with ML-KEM-1024) after it for peers that ask for that one. A ClientHello then takes two Initial packets. Peers without the group agree on X25519 in the same round trips, `GIONG_TLS_KX=classical` in the environment keeps X25519 first, `GIONG_TLS_KX=post-quantum-only` refuses peers with neither hybrid (`GIONG-E2016`), and configurations given to `new` keep their own provider. The same configurations verify certificates and handshakes signed with ML-DSA, and sign with an ML-DSA private key given in PKCS#8 ([giong-tls](https://github.com/giong-run/Giong/tree/main/giong-tls#post-quantum-certificates)), and verify, sign and agree keys on P-384 with giong-tls' own code, on x86-64 with BMI2 and ADX faster than *ring*'s and, but for a client's ECDH (3% slower), aws-lc-rs'; without them it verifies and agrees keys more slowly than aws-lc-rs does with them (aws-lc-rs without them was not measured) ([giong-tls](https://github.com/giong-run/Giong/tree/main/giong-tls#p-384)); `GIONG_TLS_SIG=classical` turns the signatures off, `GIONG_TLS_KX=classical` the key exchange.

Linux, macOS and Windows, like giong. Minimum Rust version 1.85, above giong's 1.80: quinn-proto needs it.

## License

MIT or Apache-2.0, at your option.
