//! The native QUIC engine, built for thread-per-core and io_uring. Work in
//! progress: see DESIGN.md. Crypto and the TLS 1.3 handshake stay with
//! rustls (and ring); this module owns packets, frames, loss recovery,
//! congestion control and the connection state machine.
//!
//! The connection engine (frames to `conn`) compiles only with the
//! `unstable-native-quic` feature, off by default; `cid`, `hello`,
//! `packet` and `varint` also serve the quinn-proto engine today.

#[cfg(feature = "unstable-native-quic")]
pub mod assemble;
pub mod cid;
#[cfg(feature = "unstable-native-quic")]
pub mod conn;
#[cfg(feature = "unstable-native-quic")]
pub mod endpoint;
#[cfg(feature = "unstable-native-quic")]
pub mod frame;
pub mod hello;
#[cfg(feature = "unstable-native-quic")]
pub mod keys;
#[cfg(feature = "unstable-native-quic")]
pub mod mtu;
#[cfg(feature = "unstable-native-quic")]
pub mod pack;
pub mod packet;
#[cfg(feature = "unstable-native-quic")]
pub mod params;
#[cfg(feature = "unstable-native-quic")]
pub mod ranges;
#[cfg(feature = "unstable-native-quic")]
pub mod recovery;
#[cfg(feature = "unstable-native-quic")]
pub mod space;
#[cfg(feature = "unstable-native-quic")]
pub mod stream;
#[cfg(feature = "unstable-native-quic")]
pub mod tls;
#[cfg(feature = "unstable-native-quic")]
pub mod token;
pub mod varint;
pub(crate) mod waiting;

#[cfg(all(test, feature = "unstable-native-quic"))]
mod interop;
