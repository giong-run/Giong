//! What a server can make a client keep.

use super::*;

/// A server that never confirms the handshake (HANDSHAKE_DONE), nor
/// acknowledges what comes after it, but sends now and then so that the
/// connection does not time out. The client's PINGs were remembered for
/// good, one for each interval of its keep-alive, and looked through for
/// each new one.
#[test]
fn a_keep_alive_that_no_server_answers() {
    let mut p = pair(Config {
        keep_alive: Some(Duration::from_secs(10)),
        ..Config::default()
    });
    let mut buf = vec![0; 2048];
    while !p.client.is_established() {
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
        p.now += Duration::from_millis(50);
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            p.client.handle(p.now, &mut buf[..n]);
        }
    }
    assert!(!p.client.confirmed);
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"GET /")));
    for n in 0..2_000 {
        while p.client.poll_transmit(p.now, &mut buf).is_some() {}
        p.now += Duration::from_secs(10);
        let r = (p.client).handle_payload(p.now, SpaceId::Data, Kind::Short, 1_000 + n, &[0x01]);
        assert_eq!(r, Ok(()));
        p.client.restart_idle_timer(p.now);
        p.client.on_timeout(p.now);
        assert!(!p.client.has_ended());
    }
    let tracked = p.client.spaces[2].sent().count();
    assert!(tracked < 500, "{tracked} packets tracked");
}
