//! A peer that reads slowly, but all the time.

use std::io::Read;
use std::time::{Duration, Instant};

/// Whether a peer that takes a little all the time gets all of an answer of
/// `len` bytes, its head not counted, from a server that gives up on one
/// that takes nothing for `timeout`: 1.5 s here. `connect` opens a
/// connection and asks for the answer.
///
/// The peer never goes a whole timeout without taking any. The server
/// cannot see that by its writes alone: Linux lets it write again only once
/// about a third of what it holds for the peer has gone, and this one takes
/// longer than the timeout for that (#1105).
///
/// A machine that stops the reader for long makes it a peer that takes
/// nothing: such a try does not count.
pub fn gets_it_whole<S: Read>(timeout: Duration, len: usize, mut connect: impl FnMut() -> S) {
    for _ in 0..5 {
        let (got, pause) = read_slowly(&mut connect(), len);
        if got > len {
            return;
        }
        assert!(pause > timeout / 3, "cut after {got} bytes");
        eprintln!("cut after {got} bytes: the reader stood still for {pause:?}");
    }
    panic!("the machine stopped the reader each time");
}

/// Reads more than `len` bytes from `stream`: some 480 KB a second for 6 s,
/// then the rest at once. Gives how much came, and the reader's longest
/// pause.
pub fn read_slowly(stream: &mut impl Read, len: usize) -> (usize, Duration) {
    let start = Instant::now();
    let (mut got, mut longest) = (0, Duration::ZERO);
    let mut buf = vec![0; 48 * 1024];
    let mut last = start;
    while got <= len {
        // Full each time: TLS gives a record of 16 KB at most.
        let mut filled = 0;
        while filled < buf.len() && got + filled <= len {
            match stream.read(&mut buf[filled..]) {
                // Not a pause of the reader, however long it waited here: the
                // end of what came before it was cut off.
                Ok(0) | Err(_) => return (got + filled, longest),
                Ok(n) => filled += n,
            }
        }
        got += filled;
        if start.elapsed() < Duration::from_secs(6) {
            std::thread::sleep(Duration::from_millis(100));
        }
        longest = longest.max(last.elapsed());
        last = Instant::now();
    }
    (got, longest)
}
