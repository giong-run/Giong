//! giong's own QUIC engine, built for thread-per-core and io_uring: see
//! DESIGN.md. Crypto and the TLS 1.3 handshake stay with rustls (and ring);
//! this module owns packets, frames, loss recovery, congestion control and
//! the connection state machine. `cid`, `hello`, `packet` and `varint` also
//! serve the quinn-proto engine.

pub mod assemble;
pub mod cid;
pub mod conn;
pub mod endpoint;
pub mod frame;
pub mod hello;
pub mod keys;
pub mod mtu;
pub mod pack;
pub mod packet;
pub mod params;
pub mod ranges;
pub mod recovery;
pub mod space;
pub mod stream;
pub mod tls;
pub mod token;
pub mod varint;
pub(crate) mod waiting;

/// Random bytes of the system's, for connection IDs, tokens and the like.
fn random<const N: usize>() -> [u8; N] {
    use ring::rand::SecureRandom;
    let mut b = [0; N];
    #[cfg(test)]
    if torture::seeded(&mut b) {
        return b;
    }
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .expect("the system's random source");
    b
}

#[cfg(test)]
mod interop;
#[cfg(test)]
mod torture;
