# What a full server spends on a client it turns away, December 2026

An endpoint holds 1,024 connections that the application has not taken, handshakes included.
When they are all held, a new client gets the place of one that has to make room, or none
(CONNECTION_REFUSED). Who has to make room was worked out anew for every client that asked, so
one with an address of its own could have it done with every packet. It is worked out once for
all that ask within 10 ms now ([`waiting.rs`](../../../../giong-quic/src/native/waiting.rs)).

```sh
cargo test --release -p giong-quic --all-features --lib -- --ignored --nocapture \
  turning_a_client_away
```

The server's CPU time for one Initial packet that ends in a refusal, in µs, on the default
engine: median of 5 rounds of 2,000, the lowest and the highest in brackets
([`before.csv`](before.csv), [`after.csv`](after.csv), [`env.txt`](env.txt)). The client
answered a Retry before. "Refused at once" is the same packet at an endpoint that looks for no
one to make room: what decrypting it and answering cost by themselves.

| The places are held by | before | after | refused at once |
|---|---|---|---|
| one address | 118.6 (65.0-127.5) | 7.0 (6.9-7.6) | 6.9 (6.8-7.2) |
| 256 addresses of a /24 | 146.1 (142.5-160.6) | 5.9 (5.3-6.4) | 5.4 (5.2-5.9) |
| 1024 networks (/16) | 245.9 (223.2-350.9) | 5.3 (5.2-5.5) | 5.3 (5.1-6.7) |

The rounds of one endpoint are alike; between endpoints the VM differs by up to 40%, which is
why "refused at once" is 5 µs in one row and 7 in another.
