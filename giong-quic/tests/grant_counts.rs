//! What a server asks of a capability grant, by the counts of the grant,
//! which only giong's `unstable-grants` has. The rest is in `grants.rs`.

use giong::grant::Grant;
use giong_quic::{Endpoint, ServerConfig};
use rustls_pki_types::PrivatePkcs8KeyDer;

/// A server asks once for the rule to listen, on a port of its choice and on
/// any free one: an audit would else have two lines for it.
#[test]
fn a_server_asks_once_to_listen() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let free = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    giong::block_on(async {
        for at in ["127.0.0.1:0", &free] {
            let config = ServerConfig::with_single_cert(
                vec![cert.cert.der().clone()],
                key.clone_key().into(),
            );
            let config = config.unwrap().alpn(&[b"giong-test"]);
            let audits = Grant::builder("audits").audit().build().unwrap();
            let serve = || async { Endpoint::server(at.parse().unwrap(), config) };
            audits.scope(serve).await.unwrap();
            assert_eq!(audits.stats().audited, 1, "{at}");
        }
    });
}
