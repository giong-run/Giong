//! Stream receives that wait: what they hold meanwhile, and what becomes of
//! the data that comes while nobody asks for it. On Windows a receive waits
//! with a pool buffer while there are enough, and has to give it back.

use std::cell::Cell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::{TcpListener, TcpStream};
use giong::observe::worker_stats;
use giong::time::{sleep, timeout};
use giong::RecvBuf;

const LONG: Duration = Duration::from_secs(20);

fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    (l, addr)
}

async fn pair(l: &TcpListener, addr: SocketAddr) -> (TcpStream, TcpStream) {
    let client = TcpStream::connect(addr).await.unwrap();
    (client, l.accept().await.unwrap())
}

/// Sends `byte` and receives it on the other side.
async fn pass(from: &TcpStream, to: &TcpStream, byte: u8) -> RecvBuf {
    from.write_all(vec![byte]).await.0.unwrap();
    let got = timeout(LONG, to.recv())
        .await
        .expect("a byte sent")
        .unwrap();
    assert_eq!(&got[..], [byte]);
    got
}

fn runtime(buffers: usize) -> giong::Builder {
    giong::Builder::new().recv_buffers(buffers, 4096)
}

#[test]
fn idle_connections_end_up_holding_no_buffer() {
    const IDLE: usize = 40;
    runtime(16)
        .block_on(async {
            let (l, addr) = listener();
            let mut clients = Vec::new();
            let mut tasks = Vec::new();
            for i in 0..IDLE {
                let (c, s) = pair(&l, addr).await;
                clients.push(c);
                tasks.push(giong::spawn(async move {
                    let got = s.recv().await.unwrap();
                    assert_eq!(&got[..], [i as u8]);
                    s
                }));
            }
            // A connection that keeps receiving, for longer than one may
            // hold a buffer in silence.
            let (c, s) = pair(&l, addr).await;
            let start = Instant::now();
            giong::spawn(async move {
                while start.elapsed() < Duration::from_millis(2500) {
                    sleep(Duration::from_millis(5)).await;
                    c.write_all(vec![1]).await.0.unwrap();
                }
            });
            loop {
                let got = timeout(LONG, s.recv()).await.expect("ends").unwrap();
                if got.is_empty() {
                    break;
                }
            }
            sleep(Duration::from_millis(50)).await;
            let stats = worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
            // They still get what comes.
            for (i, c) in clients.iter().enumerate() {
                c.write_all(vec![i as u8]).await.0.unwrap();
            }
            for task in tasks {
                timeout(LONG, task).await.expect("woken").unwrap();
            }
        })
        .unwrap();
}

#[test]
fn a_worker_with_nothing_but_idle_connections_holds_no_buffer() {
    runtime(64)
        .block_on(async {
            let (l, addr) = listener();
            let mut clients = Vec::new();
            let mut tasks = Vec::new();
            for i in 0..10u8 {
                let (c, s) = pair(&l, addr).await;
                clients.push(c);
                tasks.push(giong::spawn(async move {
                    // Longer than a page first, then short.
                    for len in [4096, 3] {
                        let mut got = 0;
                        while got < len {
                            let data = s.recv().await.unwrap();
                            assert!(!data.is_empty() && data.iter().all(|&b| b == i));
                            got += data.len();
                        }
                        assert_eq!(got, len);
                    }
                }));
            }
            for (i, c) in clients.iter().enumerate() {
                c.write_all(vec![i as u8; 4096]).await.0.unwrap();
            }
            sleep(Duration::from_millis(2500)).await;
            let stats = worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
            for (i, c) in clients.iter().enumerate() {
                c.write_all(vec![i as u8; 3]).await.0.unwrap();
            }
            for task in tasks {
                timeout(LONG, task).await.expect("woken").unwrap();
            }
        })
        .unwrap();
}

#[test]
fn data_that_comes_as_the_pool_runs_dry_is_not_lost() {
    use std::io::Write;
    const READERS: usize = 12;
    for round in 0..20u64 {
        runtime(64)
            .block_on(async {
                let (l, addr) = listener();
                let mut clients = Vec::new();
                let mut tasks = Vec::new();
                for i in 0..READERS {
                    let client = std::net::TcpStream::connect(addr).unwrap();
                    client.set_nodelay(true).unwrap();
                    clients.push(client);
                    let s = l.accept().await.unwrap();
                    tasks.push(giong::spawn(async move {
                        let mut got = Vec::new();
                        loop {
                            let data = s.recv().await.unwrap();
                            if data.is_empty() {
                                break;
                            }
                            got.extend_from_slice(&data);
                        }
                        assert_eq!(got, [i as u8, 1, 2, 3], "reader {i}");
                    }));
                }
                // User code holds what the readers left of the pool.
                let (c, s) = pair(&l, addr).await;
                let (_silent, other) = pair(&l, addr).await;
                let mut held = Vec::new();
                while worker_stats().free_recv_buffers > 0 && held.len() < 64 {
                    held.push(pass(&c, &s, 9).await);
                }
                // Data comes for some readers before the next receive finds
                // the pool empty, and this worker cannot have seen it yet;
                // for the others it comes at about the same time.
                let mut late = clients.split_off(READERS / 2);
                for (i, client) in clients.iter_mut().enumerate() {
                    client.write_all(&[i as u8]).unwrap();
                }
                let writer = std::thread::spawn(move || {
                    for (i, client) in late.iter_mut().enumerate() {
                        client.write_all(&[(READERS / 2 + i) as u8]).unwrap();
                    }
                    late
                });
                std::thread::sleep(Duration::from_micros(round * 20));
                let _ = timeout(Duration::from_millis(1), other.recv()).await;
                drop(held);
                clients.extend(writer.join().unwrap());
                for client in &mut clients {
                    client.write_all(&[1, 2, 3]).unwrap();
                }
                drop(clients);
                for task in tasks {
                    timeout(LONG, task).await.expect("the end").unwrap();
                }
            })
            .unwrap();
    }
}

#[test]
fn a_waiting_receive_ends_when_the_reading_side_is_shut() {
    runtime(16)
        .block_on(async {
            let (l, addr) = listener();
            for _ in 0..20 {
                let (_c, s) = pair(&l, addr).await;
                let s = Rc::new(s);
                let reader = s.clone();
                let waiting = giong::spawn(async move { reader.recv().await.unwrap().len() });
                sleep(Duration::from_millis(1)).await;
                s.shutdown(std::net::Shutdown::Read).unwrap();
                let got = timeout(LONG, waiting).await.expect("woken").unwrap();
                assert_eq!(got, 0);
            }
            sleep(Duration::from_millis(20)).await;
            let stats = worker_stats();
            assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
        })
        .unwrap();
}

#[test]
fn waiting_receives_give_their_buffers_to_those_that_have_data() {
    const BUFFERS: usize = 16;
    runtime(BUFFERS)
        .block_on(async {
            let (l, addr) = listener();
            let mut idle = Vec::new();
            for i in 0..8u8 {
                let (c, s) = pair(&l, addr).await;
                let waiting = giong::spawn(async move { s.recv().await.unwrap().to_vec() });
                idle.push((i, c, waiting));
            }
            sleep(Duration::from_millis(20)).await;
            // User code holds every buffer of the pool but one.
            let (c, s) = pair(&l, addr).await;
            let mut held = Vec::new();
            let start = Instant::now();
            for i in 1..BUFFERS {
                held.push(pass(&c, &s, i as u8).await);
            }
            let took = start.elapsed();
            assert!(took < Duration::from_millis(900), "starved for {took:?}");
            for (i, got) in held.iter().enumerate() {
                assert_eq!(&got[..], [i as u8 + 1]);
            }
            drop(held);
            for (i, c, waiting) in idle {
                c.write_all(vec![i; 3]).await.0.unwrap();
                let got = timeout(LONG, waiting).await.expect("woken").unwrap();
                assert_eq!(got, [i; 3]);
            }
        })
        .unwrap();
}

#[test]
fn data_that_came_for_a_dropped_receive_does_not_keep_the_pool() {
    runtime(16)
        .block_on(async {
            let (l, addr) = listener();
            // Each gave up a receive, and then the data came.
            let mut given_up = Vec::new();
            for i in 0..12u8 {
                let (c, s) = pair(&l, addr).await;
                let waited = timeout(Duration::from_millis(2), s.recv()).await;
                assert!(waited.is_err());
                c.write_all(vec![i; 5]).await.0.unwrap();
                given_up.push((c, s));
            }
            sleep(Duration::from_millis(20)).await;
            let (c, s) = pair(&l, addr).await;
            let mut held = Vec::new();
            for i in 0..15 {
                held.push(pass(&c, &s, i).await);
            }
            drop(held);
            for (i, (_c, s)) in given_up.iter().enumerate() {
                let got = timeout(LONG, s.recv()).await.expect("sent").unwrap();
                assert_eq!(&got[..], [i as u8; 5]);
            }
        })
        .unwrap();
}

/// The buffers that the pool asks back are on their way with data in them,
/// for connections nobody reads. The connection that waits for a buffer gets
/// one all the same.
#[test]
fn data_nobody_reads_does_not_keep_the_buffers_asked_back() {
    use std::io::Write;
    const BUFFERS: usize = 16;
    const GIVEN_UP: usize = 4;
    runtime(BUFFERS)
        .block_on(async {
            let (l, addr) = listener();
            let (c, s) = pair(&l, addr).await;
            let mut other = std::net::TcpStream::connect(addr).unwrap();
            let reader = l.accept().await.unwrap();
            let mut given_up = Vec::new();
            for _ in 0..GIVEN_UP {
                let client = std::net::TcpStream::connect(addr).unwrap();
                let s = l.accept().await.unwrap();
                // In a task of its own: its data wakes that one, not this.
                let waited = giong::spawn(async move {
                    let waited = timeout(Duration::from_millis(1), s.recv()).await;
                    assert!(waited.is_err());
                    s
                });
                given_up.push((client, waited.await.unwrap()));
            }
            // User code holds the others.
            let mut held = Vec::new();
            for i in 0..BUFFERS - GIVEN_UP {
                held.push(pass(&c, &s, i as u8).await);
            }
            #[cfg(windows)]
            assert_eq!(worker_stats().free_recv_buffers, 0);
            // This worker cannot have seen the data yet when the pool is
            // found empty.
            for (client, _) in &mut given_up {
                client.write_all(&[7; 5]).unwrap();
            }
            other.write_all(&[1]).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let start = Instant::now();
            let got = timeout(LONG, reader.recv()).await;
            assert_eq!(got.expect("a buffer").unwrap()[..], [1]);
            // At its end a timeout asks once more, and finds a buffer then.
            assert!(start.elapsed() < LONG / 2, "woken only by the timer");
            for (_client, s) in &given_up {
                let got = timeout(LONG, s.recv()).await.expect("sent").unwrap();
                assert_eq!(got[..], [7; 5]);
            }
        })
        .unwrap();
}

#[test]
fn receives_dropped_and_mixed_with_recv_into_lose_nothing() {
    const TOTAL: usize = 400_000;
    fn byte(at: usize) -> u8 {
        (at % 253) as u8
    }
    /// A small xorshift: the same choices every run.
    struct Pick(u32);
    impl Pick {
        fn below(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 % n
        }
    }
    runtime(16)
        .block_on(async {
            let (l, addr) = listener();
            let mut tasks = Vec::new();
            for seed in 1..=8u32 {
                let (c, s) = pair(&l, addr).await;
                tasks.push(giong::spawn(async move {
                    let mut pick = Pick(seed * 7919);
                    let mut sent = 0;
                    while sent < TOTAL {
                        let n = match pick.below(3) {
                            0 => 1 + pick.below(200),
                            1 => 4096,
                            _ => 1 + pick.below(30_000),
                        };
                        let end = (sent + n as usize).min(TOTAL);
                        let piece: Vec<u8> = (sent..end).map(byte).collect();
                        c.write_all(piece).await.0.unwrap();
                        sent = end;
                        if pick.below(4) == 0 {
                            sleep(Duration::from_millis(u64::from(pick.below(4)))).await;
                        }
                    }
                    c.shutdown(std::net::Shutdown::Write).unwrap();
                    // Open until the reader has all of it.
                    assert_eq!(c.recv().await.unwrap().len(), 0);
                }));
                tasks.push(giong::spawn(async move {
                    let mut pick = Pick(seed * 104_729);
                    let mut got = 0;
                    let check = |got: &mut usize, data: &[u8]| {
                        for &b in data {
                            assert_eq!(b, byte(*got), "seed {seed}, byte {got}");
                            *got += 1;
                        }
                        data.is_empty()
                    };
                    loop {
                        let end = match pick.below(3) {
                            0 => {
                                let room = 1 + pick.below(20_000) as usize;
                                let (res, buf) = s.recv_into(Vec::with_capacity(room)).await;
                                assert_eq!(res.unwrap(), buf.len());
                                check(&mut got, &buf)
                            }
                            1 => {
                                let short = Duration::from_micros(u64::from(pick.below(1500)));
                                match timeout(short, s.recv()).await {
                                    Ok(data) => check(&mut got, &data.unwrap()),
                                    Err(_) => false,
                                }
                            }
                            _ => check(&mut got, &s.recv().await.unwrap()),
                        };
                        if end {
                            break;
                        }
                    }
                    assert_eq!(got, TOTAL, "seed {seed}");
                }));
            }
            for task in tasks {
                timeout(LONG, task).await.expect("all received").unwrap();
            }
        })
        .unwrap();
}

#[test]
fn connections_dropped_while_they_wait_give_everything_back() {
    let waiting = Rc::new(Cell::new(0));
    let count = waiting.clone();
    runtime(64)
        .block_on(async move {
            let (l, addr) = listener();
            // The listener's accept is under way.
            drop(pair(&l, addr).await);
            sleep(Duration::from_millis(20)).await;
            let before = worker_stats();
            for round in 0..5 {
                let mut clients = Vec::new();
                let mut tasks = Vec::new();
                for _ in 0..50 {
                    let (c, s) = pair(&l, addr).await;
                    clients.push(c);
                    let count = count.clone();
                    tasks.push(giong::spawn(async move {
                        count.set(count.get() + 1);
                        let _ = s.recv().await;
                    }));
                }
                sleep(Duration::from_millis(5)).await;
                if round % 2 == 1 {
                    // Data races with the drop.
                    for c in &clients {
                        c.write_all(vec![7; 100]).await.0.unwrap();
                    }
                }
                for task in &tasks {
                    task.abort();
                }
                drop(tasks);
                drop(clients);
                sleep(Duration::from_millis(50)).await;
                let stats = worker_stats();
                assert_eq!(stats.free_recv_buffers, stats.recv_buffers, "{stats:?}");
                assert_eq!(stats.inflight, before.inflight, "round {round}: {stats:?}");
            }
        })
        .unwrap();
    assert_eq!(waiting.get(), 250);
}

#[test]
fn a_worker_ends_at_once_with_streams_that_wait() {
    let start = Instant::now();
    runtime(256)
        .block_on(async {
            let (l, addr) = listener();
            for _ in 0..200 {
                let (c, s) = pair(&l, addr).await;
                giong::spawn(async move {
                    let _keep = c;
                    let _ = s.recv().await;
                });
            }
            sleep(Duration::from_millis(5)).await;
        })
        .unwrap();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
}
