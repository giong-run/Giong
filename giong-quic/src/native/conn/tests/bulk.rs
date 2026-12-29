//! What a transfer both ways puts in its datagrams.

use super::*;

const MS: Duration = Duration::from_millis(1);

/// 4 MiB each way at once over 20 ms, `lost` dropping datagrams by
/// direction and size. Returns the sizes that were sent, handshake and
/// what came after the data left out.
fn both_ways(p: &mut Pair, mut lost: impl FnMut(usize, usize) -> bool) -> Vec<usize> {
    const SIZE: usize = 4 << 20;
    p.run_delayed(
        10 * MS,
        200 * MS,
        |_| at(CLIENT_AT),
        |_, _| false,
        |_, _, _| false,
    );
    let ids = [&mut p.client, &mut p.server].map(|c| {
        let id = c.open(Dir::Uni).unwrap();
        assert!(c.write(id, Bytes::from(vec![7; SIZE])));
        id
    });
    let (mut got, mut sizes) = ([0; 2], Vec::new());
    let done = p.run_delayed(
        10 * MS,
        60_000 * MS,
        |_| at(CLIENT_AT),
        |dir, len| {
            sizes.push(len);
            lost(dir, len)
        },
        |client, server, _| {
            for (i, c) in [server, client].into_iter().enumerate() {
                while let Some(b) = c.read_chunk(ids[i]) {
                    got[i] += b.len();
                }
                events(c);
            }
            got == [SIZE; 2]
        },
    );
    assert!(done, "{got:?} of {SIZE} in a minute");
    sizes
}

fn wide_pair() -> Pair {
    addressed_pair_with(Config {
        stream_window: 8 << 20,
        conn_window: 8 << 20,
        datagram_frame_size: Some(65_535),
        ..Config::default()
    })
}

#[test]
fn a_packet_of_stream_data_fills_its_datagram() {
    let mut p = wide_pair();
    let sizes = both_ways(&mut p, |_, _| false);
    let mtu = p.client.stats().mtu;
    let short = sizes.iter().filter(|n| (1_000..mtu).contains(n)).count();
    let full = sizes.iter().filter(|n| **n == mtu).count();
    assert!(full > 5_000 && short < 10, "{full} of {mtu}, {short} less");
}

/// A queue that overflows drops every other datagram for a round trip. What
/// carries an ACK as well has a few bytes less of a stream, and leaves room
/// for no other piece when it goes again: such a datagram is padded, or one
/// a few bytes smaller than those lost would tell of a narrower path.
#[test]
fn losses_of_a_transfer_both_ways_are_no_black_hole() {
    let mut p = wide_pair();
    let mut n = 0;
    both_ways(&mut p, |dir, len| {
        n += usize::from(dir == 0 && len > 1_000);
        dir == 0 && len > 1_000 && (500..1_500).contains(&n) && n % 2 == 0
    });
    assert!(p.client.lost_packets > 300, "{}", p.client.lost_packets);
    assert_eq!(p.client.stats().mtu, p.server.stats().mtu);
}

/// A path that gets narrower by less than the search looks for is found
/// out all the same.
#[test]
fn a_transfer_both_ways_goes_on_where_the_path_narrows_by_a_few_bytes() {
    for path in [1_440, 1_300] {
        let mut p = wide_pair();
        let mut n = 0;
        let start = p.now;
        both_ways(&mut p, |_, len| {
            n += 1;
            n > 1_000 && len > path
        });
        let took = p.now - start;
        assert!(p.client.stats().mtu <= path, "{}", p.client.stats().mtu);
        assert!(took < Duration::from_secs(20), "{path}: {took:?}");
    }
}

/// The path comes to carry less, and the peer has something to say all the
/// time: beside the full datagrams, which are lost, only ACKs alone go out.
/// Those are not remembered, but the peer acknowledges them with what else it
/// has: each time the full ones before are lost, no probe timeout goes off,
/// and that the ACKs arrive is all there is to tell of the narrower path.
#[test]
fn a_stream_goes_on_where_nothing_but_acks_fits_the_narrower_path() {
    let mut p = wide_pair();
    both_ways(&mut p, |_, _| false);
    assert!(p.client.stats().mtu > 1_300);
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, vec![7; 1 << 20].into());
    let (mut buf, mut fits) = (vec![0; 2_048], false);
    for _ in 0..100 {
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            fits |= (1_000..=1_200).contains(&n);
        }
        // Two packets that ask for an ACK at once, which goes alone.
        p.client.takes_frames(p.now, &[1]);
        p.client.takes_frames(p.now, &[1]);
        let last = p.client.spaces[2].next_pn();
        assert!(p.client.poll_transmit(p.now, &mut buf).is_some());
        while p.client.poll_transmit(p.now, &mut buf).is_some() {}
        // It arrived.
        p.now += 50 * MS;
        p.client
            .takes_frames(p.now, &rfc9000::fr(2, &[last, 0, 0, 0], &[]));
        p.client.on_timeout(p.now);
    }
    assert!(fits, "still sends {} bytes", p.client.stats().mtu);
}

/// An application whose own datagrams just fit the narrower path: that they
/// arrive says nothing for the larger ones, which a stream fills and which
/// would be lost for good.
#[test]
fn a_stream_goes_on_where_other_datagrams_just_fit_the_narrower_path() {
    const SIZE: usize = 4 << 20;
    // Eight bytes less, as PPPoE takes, and packets of 1,439 bytes.
    const PATH: usize = 1_444;
    let mut p = wide_pair();
    p.run_delayed(
        10 * MS,
        200 * MS,
        |_| at(CLIENT_AT),
        |_, _| false,
        |_, _, _| false,
    );
    let id = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![7; SIZE])));
    let (mut n, mut got, mut fit, mut next) = (0, 0, 0, p.now);
    let done = p.run_delayed(
        10 * MS,
        20_000 * MS,
        |_| at(CLIENT_AT),
        |_, len| {
            n += 1;
            fit += usize::from(n > 1_000 && (PATH - 10..=PATH).contains(&len));
            n > 1_000 && len > PATH
        },
        |client, server, now| {
            if now >= next && client.max_datagram_size().is_some_and(|m| m >= 1_410) {
                client.send_datagram(Bytes::from(vec![1; 1_410])).unwrap();
                // Often: the MTU comes down within some 20 ms.
                next = now + 2 * MS;
            }
            while let Some(b) = server.read_chunk(id) {
                got += b.len();
            }
            while server.recv_datagram().is_some() {}
            drop((events(client), events(server)));
            got == SIZE
        },
    );
    assert!(fit > 2, "{fit} datagrams that just fit");
    assert!(
        done,
        "{got} of {SIZE} in 20 s, mtu {}",
        p.client.stats().mtu
    );
}
