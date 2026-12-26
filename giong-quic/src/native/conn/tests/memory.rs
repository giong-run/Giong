//! What a connection holds once a burst is over: no more than one that was
//! never busy.

use super::attacks::held;
use super::*;

const MS: Duration = Duration::from_millis(1);

/// Writes `size` bytes on stream `id`, in pieces of `piece`, reads them all
/// at the other end, and waits until nothing is under way. One datagram in
/// `loses` is lost, none if that is 0.
fn moves(p: &mut Pair, id: StreamId, up: bool, size: usize, piece: usize, loses: usize) {
    let (mut left, mut got) = (size, 0);
    let mut app = |client: &mut Connection, server: &mut Connection| {
        let (from, to) = if up {
            (client, server)
        } else {
            (server, client)
        };
        while left > 0 {
            let room = from.write_room().min(from.stream_credit(id).unwrap());
            let n = left.min(piece).min(room as usize);
            if n == 0 {
                from.want_room();
                break;
            }
            assert!(from.write(id, Bytes::from(vec![7; n])));
            left -= n;
        }
        while let Some(b) = to.read_chunk(id) {
            got += b.len();
        }
        drop((events(from), events(to)));
        got == size && from.flushed()
    };
    app(&mut p.client, &mut p.server);
    let mut n = 0;
    let lost = |_, _| {
        n += 1;
        loses > 0 && n % loses == 0
    };
    let done = p.run_delayed(
        10 * MS,
        600_000 * MS,
        |_| at(CLIENT_AT),
        lost,
        |c, s, _| app(c, s),
    );
    assert!(done, "{size} bytes in ten minutes");
    // The last ACKs, and what the reader's side sent.
    p.run_delayed(
        10 * MS,
        500 * MS,
        |_| at(CLIENT_AT),
        |_, _| false,
        |_, _, _| false,
    );
}

/// What both ends hold more after `size` bytes each way, on a stream that
/// stays open, than after a small request and its answer.
fn kept(size: usize, piece: usize, loses: usize) -> i64 {
    let mut p = addressed_pair();
    p.run(|client, server| drop((events(client), events(server))));
    let id = p.client.open(Dir::Bi).unwrap();
    // The keys of the next phase come with a few packets more.
    for _ in 0..20 {
        for up in [true, false] {
            moves(&mut p, id, up, 100, 100, 0);
        }
    }
    let before = held();
    for up in [true, false] {
        moves(&mut p, id, up, size, piece, loses);
    }
    held() - before
}

#[test]
fn a_transfer_leaves_nothing_behind_on_a_quiet_connection() {
    let more = [
        ("large writes", 4 << 20, 1 << 16, 0),
        ("small writes", 1 << 20, 50, 0),
        ("losses", 4 << 20, 1 << 16, 20),
    ]
    .map(|(what, size, piece, loses)| (what, kept(size, piece, loses)));
    assert!(more.iter().all(|m| m.1 < 8_192), "{more:?}");
}

/// Many requests at once, their streams over since.
#[test]
fn a_burst_of_streams_leaves_nothing_behind() {
    let mut p = addressed_pair();
    p.run_delayed(
        10 * MS,
        500 * MS,
        |_| at(CLIENT_AT),
        |_, _| false,
        |_, _, _| false,
    );
    let mut requests = |n: usize| {
        let ids: Vec<_> = (0..n).map(|_| p.client.open(Dir::Bi).unwrap()).collect();
        for id in &ids {
            assert!(p.client.write(*id, Bytes::from(vec![7; 3_000])));
            assert!(p.client.finish(*id));
        }
        let mut asked = Vec::new();
        p.run_delayed(
            10 * MS,
            1_000 * MS,
            |_| at(CLIENT_AT),
            |_, _| false,
            |client, server, _| {
                asked.extend(std::iter::from_fn(|| server.accept_stream()));
                asked.retain(|id| {
                    while server.read_chunk(*id).is_some() {}
                    let over = server.is_finished(*id);
                    if over {
                        assert!(server.write(*id, Bytes::from(vec![7; 3_000])));
                        assert!(server.finish(*id));
                    }
                    !over
                });
                for id in &ids {
                    while client.read_chunk(*id).is_some() {}
                }
                drop((events(client), events(server)));
                false
            },
        );
        assert!(p.client.streams.is_empty() && p.server.streams.is_empty());
    };
    for _ in 0..20 {
        requests(1);
    }
    let before = held();
    requests(64);
    let more = held() - before;
    assert!(more < 8_192, "two ends keep {more} bytes");
}
