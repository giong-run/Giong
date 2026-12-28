//! Unix datagram sockets, abstract names, peer credentials, and passing
//! descriptors between processes (`SCM_RIGHTS`).
//!
//! Linux only: descriptor passing, peer credentials, abstract names and
//! `UnixDatagram` are Linux only for now.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::future::{poll_fn, Future};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::SocketAddr;
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

use giong::error::{self, Code};
use giong::net::{TcpListener, UnixDatagram, UnixListener, UnixStream, MAX_FDS};
use giong::time::sleep;

struct SocketPath(PathBuf);

impl SocketPath {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("giong-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A pipe as two blocking `File`s (`std::io::pipe` is newer than the
/// minimum Rust version).
fn os_pipe() -> std::io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: a valid pointer to two descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: two new descriptors we own.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

fn abstract_name(name: &str) -> SocketAddr {
    SocketAddr::from_abstract_name(format!("giong-test-{}-{name}", std::process::id())).unwrap()
}

/// `true` if every write end of the pipe whose read end is `reader` is
/// closed: a non-blocking read sees end of file instead of "would block".
fn all_writers_closed(reader: &mut File) -> bool {
    let fd = reader.as_raw_fd();
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return true,
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
            Err(e) => panic!("read failed: {e}"),
        }
    }
}

#[test]
fn datagrams_keep_their_boundaries_and_senders() {
    giong::block_on(async {
        let server_path = SocketPath::new("dgram-server");
        let client_path = SocketPath::new("dgram-client");
        let server = UnixDatagram::bind(&server_path.0).unwrap();
        let client = UnixDatagram::bind(&client_path.0).unwrap();
        for msg in [&b"one"[..], b"", b"three three"] {
            let (n, _) = client.send_to(msg, &server_path.0).await;
            assert_eq!(n.unwrap(), msg.len());
        }
        for msg in [&b"one"[..], b"", b"three three"] {
            let (res, buf) = server.recv_from(Vec::with_capacity(64)).await;
            let (n, from) = res.unwrap();
            assert_eq!(n, msg.len());
            assert_eq!(buf, msg);
            assert_eq!(from.as_pathname(), Some(client_path.0.as_path()));
            // Answer the sender at the address it came from.
            let (res, _) = server.send_to_addr(&b"ack"[..], &from).await;
            res.unwrap();
        }
        for _ in 0..3 {
            let (res, buf) = client.recv(Vec::with_capacity(8)).await;
            assert_eq!(res.unwrap(), 3);
            assert_eq!(buf, b"ack");
        }
        assert_eq!(
            server.local_addr().unwrap().as_pathname(),
            Some(server_path.0.as_path())
        );
    });
}

#[test]
fn a_long_datagram_is_cut_to_the_buffer() {
    giong::block_on(async {
        let (a, b) = UnixDatagram::pair().unwrap();
        a.send(vec![7u8; 1000]).await.0.unwrap();
        let (res, buf) = b.recv(Vec::with_capacity(100)).await;
        assert_eq!(res.unwrap(), 100);
        assert_eq!(buf, vec![7u8; 100]);
        // The rest is discarded, not delivered as another message.
        a.send(&b"next"[..]).await.0.unwrap();
        let (res, buf) = b.recv(Vec::with_capacity(100)).await;
        assert_eq!(res.unwrap(), 4);
        assert_eq!(buf, b"next");
    });
}

#[test]
fn unbound_senders_show_up_unnamed_and_connected_sockets_talk() {
    giong::block_on(async {
        let path = SocketPath::new("dgram-unbound");
        let server = UnixDatagram::bind(&path.0).unwrap();
        let client = UnixDatagram::unbound().unwrap();
        client.send_to(&b"hi"[..], &path.0).await.0.unwrap();
        let (res, _) = server.recv_from(Vec::with_capacity(8)).await;
        let (_, from) = res.unwrap();
        assert!(from.is_unnamed());
        assert!(server.send_to_addr(&b"x"[..], &from).await.0.is_err());

        client.connect(&path.0).unwrap();
        assert_eq!(
            client.peer_addr().unwrap().as_pathname(),
            Some(path.0.as_path())
        );
        client.send(&b"connected"[..]).await.0.unwrap();
        let (res, buf) = server.recv(Vec::with_capacity(16)).await;
        assert_eq!(res.unwrap(), 9);
        assert_eq!(buf, b"connected");
    });
}

#[test]
fn abstract_names_work_for_streams_and_datagrams() {
    giong::block_on(async {
        let addr = abstract_name("stream");
        let listener = UnixListener::bind_addr(&addr).unwrap();
        assert_eq!(
            listener.local_addr().unwrap().as_abstract_name(),
            addr.as_abstract_name()
        );
        let accept = giong::spawn(async move { listener.accept().await.unwrap() });
        let client = UnixStream::connect_addr(&addr).await.unwrap();
        let server = accept.await.unwrap();
        client.write_all(&b"abstract"[..]).await.0.unwrap();
        let (res, buf) = server.read(Vec::with_capacity(16)).await;
        assert_eq!(res.unwrap(), 8);
        assert_eq!(buf, b"abstract");

        let daddr = abstract_name("dgram");
        let d = UnixDatagram::bind_addr(&daddr).unwrap();
        let sender = UnixDatagram::unbound().unwrap();
        sender.send_to_addr(&b"abs"[..], &daddr).await.0.unwrap();
        let (res, buf) = d.recv(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), 3);
        assert_eq!(buf, b"abs");
    });
}

#[test]
fn peer_credentials_name_this_process() {
    giong::block_on(async {
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = a.peer_cred().unwrap();
        assert_eq!(cred.pid, std::process::id() as i32);
        // SAFETY: plain getters.
        assert_eq!(cred.uid, unsafe { libc::geteuid() });
        assert_eq!(cred.gid, unsafe { libc::getegid() });
        let (d, _e) = UnixDatagram::pair().unwrap();
        assert_eq!(d.peer_cred().unwrap().pid, std::process::id() as i32);
    });
}

#[test]
fn a_pipe_passed_over_a_stream_reaches_the_same_pipe() {
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut reader, writer) = os_pipe().unwrap();
        let (res, _) = a.send_with_fds(&b"pipe"[..], &[writer.as_fd()]).await;
        assert_eq!(res.unwrap(), 4);
        drop(writer); // ours; the peer has its own copy now

        let (res, buf) = b.recv_with_fds(Vec::with_capacity(16)).await;
        let (n, fds) = res.unwrap();
        assert_eq!(n, 4);
        assert_eq!(buf, b"pipe");
        assert_eq!(fds.len(), 1);
        // Closed on exec, as std's own descriptors are.
        // SAFETY: fcntl on a descriptor we own.
        let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);

        let mut writer = File::from(fds.into_iter().next().unwrap());
        writer.write_all(b"through").unwrap();
        drop(writer);
        let mut got = String::new();
        reader.read_to_string(&mut got).unwrap();
        assert_eq!(got, "through");
    });
}

/// A plain `read` stops before a message that carries descriptors even
/// when its buffer has room for more, so a read that comes back short on a
/// Unix stream says nothing about the socket being empty: the next read
/// gets what is behind it at once, without a new event from the kernel.
#[test]
fn a_read_that_stops_at_a_message_with_descriptors_leaves_the_rest_readable() {
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        let (_reader, writer) = os_pipe().unwrap();

        // A read that has to wait first: the socket is registered with the
        // driver, and the event for its one byte is used up.
        let waited = giong::spawn(async move {
            let (res, buf) = b.read(Vec::with_capacity(16)).await;
            assert_eq!(res.unwrap(), 1);
            assert_eq!(buf, b"x");
            b
        });
        sleep(Duration::from_millis(20)).await;
        let (res, _) = a.write(&b"x"[..]).await;
        assert_eq!(res.unwrap(), 1);
        let b = waited.await.unwrap();

        // Two messages are in the socket before the next read starts, so
        // one event at most stands for both.
        let (res, _) = a.send_with_fds(&b"aaaa"[..], &[writer.as_fd()]).await;
        assert_eq!(res.unwrap(), 4);
        let (res, _) = a.write(&b"bbbb"[..]).await;
        assert_eq!(res.unwrap(), 4);
        sleep(Duration::from_millis(20)).await;

        let (res, buf) = b.read(Vec::with_capacity(16)).await;
        assert_eq!(res.unwrap(), 4);
        assert_eq!(
            buf, b"aaaa",
            "the kernel ends a read at a message with descriptors"
        );
        let rest =
            giong::time::timeout(Duration::from_secs(2), b.read(Vec::with_capacity(16))).await;
        let (res, buf) = rest.expect("the bytes behind the short read were waited for");
        assert_eq!(res.unwrap(), 4);
        assert_eq!(buf, b"bbbb");
    });
}

#[test]
fn a_listener_passed_over_a_datagram_socket_accepts_connections() {
    giong::block_on(async {
        let (a, b) = UnixDatagram::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        a.send_with_fds(&b"L"[..], &[listener.as_fd()])
            .await
            .0
            .unwrap();
        drop(listener);

        let (res, _) = b.recv_with_fds(Vec::with_capacity(4)).await;
        let (_, mut fds) = res.unwrap();
        let fd: OwnedFd = fds.pop().unwrap();
        let handed = TcpListener::from_std(std::net::TcpListener::from(fd));
        assert_eq!(handed.local_addr().unwrap(), addr);
        let client = giong::spawn(async move {
            let s = giong::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(&b"ok"[..]).await.0.unwrap();
        });
        let conn = handed.accept().await.unwrap();
        let (res, buf) = conn.read(Vec::with_capacity(4)).await;
        assert_eq!(res.unwrap(), 2);
        assert_eq!(buf, b"ok");
        client.await.unwrap();
    });
}

#[test]
fn many_descriptors_in_one_message() {
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        let pipes: Vec<_> = (0..MAX_FDS).map(|_| os_pipe().unwrap()).collect();
        let fds: Vec<_> = pipes.iter().map(|(_, w)| w.as_fd()).collect();
        let (res, _) = a.send_with_fds(&b"many"[..], &fds).await;
        res.unwrap();
        let (res, _) = b.recv_with_fds(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap().1.len(), MAX_FDS);
    });
}

#[test]
fn passing_mistakes_have_codes_and_send_nothing() {
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        let (_r, w) = os_pipe().unwrap();
        let too_many = vec![w.as_fd(); MAX_FDS + 1];
        let (res, _) = a.send_with_fds(&b"x"[..], &too_many).await;
        assert_eq!(error::code(&res.unwrap_err()), Some(Code::FdPassing));
        let (res, _) = a.send_with_fds(&b""[..], &[w.as_fd()]).await;
        assert_eq!(error::code(&res.unwrap_err()), Some(Code::FdPassing));

        // Nothing went out: the next read gets the next message.
        a.send_with_fds(&b"real"[..], &[]).await.0.unwrap();
        let (res, buf) = b.recv_with_fds(Vec::with_capacity(8)).await;
        let (n, fds) = res.unwrap();
        assert_eq!((n, fds.len()), (4, 0));
        assert_eq!(buf, b"real");
    });
}

#[test]
fn recv_and_recv_with_fds_do_not_mix() {
    giong::block_on(async {
        let (a, b) = UnixStream::pair().unwrap();
        a.write_all(&b"x"[..]).await.0.unwrap();
        b.recv().await.unwrap();
        let (res, _) = b.recv_with_fds(Vec::with_capacity(8)).await;
        assert_eq!(error::code(&res.unwrap_err()), Some(Code::MixedReads));

        let (c, d) = UnixStream::pair().unwrap();
        c.write_all(&b"y"[..]).await.0.unwrap();
        d.recv_with_fds(Vec::with_capacity(8)).await.0.unwrap();
        let err = d.recv().await.unwrap_err();
        assert_eq!(error::code(&err), Some(Code::MixedReads));
    });
}

/// A datagram that carries descriptors nobody asked for arrives like any
/// other, with `recv` and with `recv_from`: the kernel closes the
/// descriptors, and no sender can make a server's receive fail by adding
/// some.
#[test]
fn descriptors_nobody_asked_for_do_not_fail_a_receive() {
    giong::block_on(async {
        let (a, b) = UnixDatagram::pair().unwrap();
        let (mut reader, writer) = os_pipe().unwrap();
        for text in [&b"one"[..], &b"two"[..]] {
            a.send_with_fds(text, &[writer.as_fd()]).await.0.unwrap();
        }
        drop(writer);
        let (res, buf) = b.recv(Vec::with_capacity(16)).await;
        assert_eq!((res.unwrap(), &buf[..]), (3, &b"one"[..]));
        let (res, buf) = b.recv_from(Vec::with_capacity(16)).await;
        assert_eq!((res.unwrap().0, &buf[..]), (3, &b"two"[..]));
        assert!(all_writers_closed(&mut reader), "a descriptor leaked");
    });
}

/// A receive whose future is dropped after the kernel delivered descriptors
/// closes them; one dropped before leaves the message queued, and closing
/// the socket closes them. Either way nothing leaks.
#[test]
fn a_dropped_receive_never_leaks_descriptors() {
    giong::block_on(async {
        for _ in 0..20 {
            let (a, b) = UnixStream::pair().unwrap();
            let (mut reader, writer) = os_pipe().unwrap();
            {
                let mut recv = pin!(b.recv_with_fds(Vec::with_capacity(8)));
                // Start the receive, then let the send complete it without
                // polling it again.
                let started = poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx).is_pending())).await;
                assert!(started);
                a.send_with_fds(&b"f"[..], &[writer.as_fd()])
                    .await
                    .0
                    .unwrap();
                sleep(Duration::from_millis(1)).await;
            }
            drop(writer);
            drop(b); // closes anything still queued
            sleep(Duration::from_millis(5)).await;
            assert!(
                all_writers_closed(&mut reader),
                "a received descriptor leaked"
            );
        }
        sleep(Duration::from_millis(20)).await;
        let stats = giong::observe::worker_stats();
        assert_eq!(stats.tracked_ops, 0, "{stats:?}");
    });
}

/// The kernel gets a copy of the address a send names. The address itself,
/// 136 bytes, was in these futures up to three times, also where there is none.
#[test]
fn the_futures_of_sends_stay_small() {
    use std::mem::size_of_val;

    giong::block_on(async {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let datagram = UnixDatagram::unbound().unwrap();
        let addr = abstract_name("size");
        let buf = Vec::<u8>::new;
        let without = [
            size_of_val(&stream.send_with_fds(buf(), &[])),
            size_of_val(&datagram.send_with_fds(buf(), &[])),
        ];
        assert!(without.iter().all(|&size| size < 448), "{without:?}");
        let with = [
            size_of_val(&datagram.send_to(buf(), "/tmp/a.sock")),
            size_of_val(&datagram.send_to_addr(buf(), &addr)),
            size_of_val(&datagram.send_to_with_fds(buf(), &[], "/tmp/a.sock")),
        ];
        assert!(with.iter().all(|&size| size < 600), "{with:?}");
    });
}

/// The send keeps its own copy of each descriptor: closing the caller's
/// while a send waits for room cannot send another file.
#[test]
fn a_dropped_send_leaves_nothing_behind() {
    giong::block_on(async {
        let (a, b) = UnixDatagram::pair().unwrap();
        // Fill the socket until a send has to wait.
        loop {
            let res =
                giong::time::timeout(Duration::from_millis(20), a.send(vec![0u8; 4096])).await;
            if res.is_err() {
                break;
            }
        }
        let (mut reader, writer) = os_pipe().unwrap();
        let res = giong::time::timeout(
            Duration::from_millis(20),
            a.send_with_fds(&b"late"[..], &[writer.as_fd()]),
        )
        .await;
        assert!(res.is_err(), "the socket should have been full");
        drop(writer);
        drop(a);
        drop(b);
        sleep(Duration::from_millis(20)).await;
        assert!(all_writers_closed(&mut reader));
        let stats = giong::observe::worker_stats();
        assert_eq!(stats.tracked_ops, 0, "{stats:?}");
    });
}

/// The ways to send a message to a datagram socket.
#[derive(Clone, Copy, Debug)]
enum Way {
    Send,
    SendWithFds,
    SendTo,
    SendToAddr,
    SendToWithFds,
}

impl Way {
    const ALL: [Self; 5] = [
        Self::Send,
        Self::SendWithFds,
        Self::SendTo,
        Self::SendToAddr,
        Self::SendToWithFds,
    ];

    /// A socket that can send to `to` this way.
    fn sender(self, to: &SocketPath) -> Rc<UnixDatagram> {
        let socket = UnixDatagram::unbound().unwrap();
        if matches!(self, Self::Send | Self::SendWithFds) {
            socket.connect(&to.0).unwrap();
        }
        Rc::new(socket)
    }

    fn passes_fds(self) -> bool {
        matches!(self, Self::SendWithFds | Self::SendToWithFds)
    }

    /// Sends `message` (and `file`, if this way can) from `socket` to `to`.
    async fn send(
        self,
        socket: &UnixDatagram,
        message: Vec<u8>,
        file: &File,
        to: &SocketPath,
    ) -> std::io::Result<usize> {
        let fds = [file.as_fd()];
        match self {
            Self::Send => socket.send(message).await.0,
            Self::SendWithFds => socket.send_with_fds(message, &fds).await.0,
            Self::SendTo => socket.send_to(message, &to.0).await.0,
            Self::SendToAddr => {
                let to = SocketAddr::from_pathname(&to.0).unwrap();
                socket.send_to_addr(message, &to).await.0
            }
            Self::SendToWithFds => socket.send_to_with_fds(message, &fds, &to.0).await.0,
        }
    }
}

/// A file to pass where it does not matter which.
fn any_file() -> Rc<File> {
    Rc::new(File::open("/dev/null").unwrap())
}

/// Sends to the receiver at `to` from other sockets until its queue is full.
/// Returns the number of messages.
fn fill(to: &SocketPath) -> usize {
    let mut queued = 0;
    loop {
        // With a long queue (`net.unix.max_dgram_qlen`), the buffer of one
        // socket is used up before that: then the next one goes on.
        let other = std::os::unix::net::UnixDatagram::unbound().unwrap();
        other.set_nonblocking(true).unwrap();
        let sent = sent_before_full(|| other.send_to(b"another's", &to.0));
        if sent == 0 {
            return queued;
        }
        queued += sent;
    }
}

/// How often `send` gets through before there is no room.
fn sent_before_full(mut send: impl FnMut() -> std::io::Result<usize>) -> usize {
    let mut sent = 0;
    loop {
        match send() {
            Ok(_) => sent += 1,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return sent,
            Err(e) => panic!("{e}"),
        }
    }
}

/// A large message.
const LARGE: usize = 32 << 10;

/// Sends a large message from `socket` to the receiver at `to` without
/// waiting for room.
fn send_large(socket: &UnixDatagram, to: &SocketPath) -> std::io::Result<usize> {
    let message = vec![b'x'; LARGE];
    let path = to.0.as_os_str().as_bytes();
    // SAFETY: all-zero is a valid `sockaddr_un`.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    assert!(path.len() < addr.sun_path.len());
    for (to, from) in addr.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    // SAFETY: `message` and `addr` are valid for the lengths given.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            message.as_ptr().cast(),
            message.len(),
            libc::MSG_DONTWAIT,
            std::ptr::addr_of!(addr).cast(),
            std::mem::size_of_val(&addr) as libc::socklen_t,
        )
    };
    match sent {
        -1 => Err(std::io::Error::last_os_error()),
        sent => Ok(sent as usize),
    }
}

/// Sends "late" from `socket` to the receiver at `path`, which is full. In a
/// task of its own, so that it hears of room only from what it waits for.
async fn send_late(
    way: Way,
    socket: &Rc<UnixDatagram>,
    file: &Rc<File>,
    path: &Rc<SocketPath>,
) -> giong::JoinHandle<std::io::Result<usize>> {
    let (socket, file, path) = (socket.clone(), file.clone(), path.clone());
    let late = giong::spawn(async move { way.send(&socket, b"late".to_vec(), &file, &path).await });
    sleep(SOON).await;
    assert!(!late.is_finished(), "{way:?}: there should be no room");
    late
}

/// The result of `late`, which should come soon.
async fn at_last(late: giong::JoinHandle<std::io::Result<usize>>) -> std::io::Result<usize> {
    let sent = giong::time::timeout(AT_LAST, late).await;
    sent.expect("it waits for ever").unwrap()
}

/// Reads `queued` messages, none of them empty, and none of them `late`.
async fn read_queued(receiver: &UnixDatagram, queued: usize) {
    for _ in 0..queued {
        let (res, message) = receiver.recv(Vec::with_capacity(64)).await;
        assert!(res.unwrap() > 4, "an empty message arrived");
        assert_ne!(&message[..], b"late");
    }
}

const SOON: Duration = Duration::from_millis(20);
const AT_LAST: Duration = Duration::from_secs(30);

/// io_uring tried a send that found no room again with a message whose bytes
/// the kernel had taken out: an empty one arrived, and the send said `Ok(0)`.
#[test]
fn a_datagram_that_waited_for_room_arrives_whole() {
    giong::block_on(async {
        for way in Way::ALL {
            for own in [false, true] {
                let path = Rc::new(SocketPath::new("dgram-waits"));
                let receiver = UnixDatagram::bind(&path.0).unwrap();
                let sender = way.sender(&path);
                let (mut reader, writer) = os_pipe().unwrap();
                let writer = Rc::new(writer);
                // The sender's own messages, large ones, use up its buffer
                // before the queue is full.
                let queued = if own {
                    sent_before_full(|| send_large(&sender, &path))
                } else {
                    fill(&path)
                };
                let late = send_late(way, &sender, &writer, &path).await;
                read_queued(&receiver, queued).await;
                assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
                let (res, message) = receiver.recv_with_fds(Vec::with_capacity(64)).await;
                let (_, fds) = res.unwrap();
                assert_eq!(&message[..], b"late", "{way:?}, the sender's own: {own}");
                assert_eq!(fds.len(), usize::from(way.passes_fds()), "{way:?}");
                for fd in fds {
                    File::from(fd).write_all(b"through").unwrap();
                    let mut said = [0; 7];
                    reader.read_exact(&mut said).unwrap();
                    assert_eq!(&said, b"through", "{way:?}");
                }
            }
        }
        let stats = giong::observe::worker_stats();
        assert_eq!(stats.tracked_ops, 0, "{stats:?}");
    });
}

/// The CPU time that this thread has used.
fn cpu_time() -> Duration {
    // SAFETY: all-zero is a valid `timespec`, and the clock writes one.
    let now = unsafe {
        let mut now: libc::timespec = std::mem::zeroed();
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now),
            0
        );
        now
    };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// On epoll a send to a full receiver that the socket was not connected to
/// was tried again without a pause. On io_uring a try that finds no room wakes
/// all that wait on the same socket, the messages of another owner too.
#[test]
fn sends_that_wait_for_room_use_no_cpu_time() {
    giong::block_on(async {
        for (way, each) in Way::ALL.into_iter().flat_map(|way| [(way, 1), (way, 4)]) {
            let path = Rc::new(SocketPath::new("dgram-idle"));
            let _receiver = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let copy = sender.as_fd().try_clone_to_owned().unwrap();
            let owners = [sender, Rc::new(UnixDatagram::from_std(copy.into()))];
            let file = any_file();
            fill(&path);
            let mut waiting = Vec::new();
            for _ in 0..each {
                for sender in &owners {
                    // One after the other: those that are in step rest.
                    waiting.push(send_late(way, sender, &file, &path).await);
                }
            }
            let used = cpu_time_of(Duration::from_millis(200)).await;
            assert!(
                used < Duration::from_millis(100),
                "{way:?}, {each} each: {used:?} of CPU time in a wait of 200 ms"
            );
            for late in waiting {
                assert!(!late.is_finished(), "{way:?}: there should be no room");
                late.abort();
            }
        }
    });
}

/// The CPU time that this thread uses in a sleep of `time`.
async fn cpu_time_of(time: Duration) -> Duration {
    let before = cpu_time();
    sleep(time).await;
    cpu_time() - before
}

/// A task that waits with many sends is polled for each of them: the others
/// go on waiting, and one that finds room gets through.
#[test]
fn sends_that_wait_in_one_task_do_not_wake_each_other() {
    giong::block_on(async {
        for way in Way::ALL {
            let full = Rc::new(SocketPath::new("dgram-one-task"));
            let receiver = UnixDatagram::bind(&full.0).unwrap();
            let queued = fill(&full);
            let free = Rc::new(SocketPath::new("dgram-one-task-free"));
            let other = UnixDatagram::bind(&free.0).unwrap();
            let file = any_file();
            let sends = [&full; 100].into_iter().chain([&free]).map(|to| {
                let (to, file) = (to.clone(), file.clone());
                Box::pin(async move {
                    let sender = way.sender(&to);
                    way.send(&sender, b"late".to_vec(), &file, &to).await
                })
            });
            let mut sends: Vec<_> = sends.map(Some).collect();
            let all = giong::spawn(poll_fn(move |cx| {
                for send in &mut sends {
                    if let Some(Poll::Ready(sent)) = send.as_mut().map(|s| s.as_mut().poll(cx)) {
                        assert_eq!(sent.unwrap(), 4, "{way:?}");
                        *send = None;
                    }
                }
                match sends.iter().any(Option::is_some) {
                    true => Poll::Pending,
                    false => Poll::Ready(()),
                }
            }));
            let there = giong::time::timeout(AT_LAST, other.recv(Vec::with_capacity(64)));
            assert_eq!(&there.await.expect("it is not sent").1[..], b"late");
            sleep(SOON).await;
            let used = cpu_time_of(Duration::from_millis(200)).await;
            assert!(
                used < Duration::from_millis(100),
                "{way:?}: {used:?} of CPU time in a wait of 200 ms"
            );
            read_queued(&receiver, queued).await;
            for _ in 0..100 {
                let next = receiver.recv(Vec::with_capacity(64));
                let next = giong::time::timeout(AT_LAST, next).await;
                assert_eq!(&next.expect("it waits for ever").1[..], b"late", "{way:?}");
            }
            all.await.unwrap();
        }
    });
}

/// Many senders that wait for the same receiver each get their turn, and
/// nothing is lost, doubled or out of order.
#[test]
fn senders_that_wait_for_one_receiver_all_get_through() {
    const SENDERS: usize = 10;
    const EACH: usize = 100;
    giong::block_on(async {
        let path = Rc::new(SocketPath::new("dgram-many"));
        let receiver = UnixDatagram::bind(&path.0).unwrap();
        let queued = fill(&path);
        for sender in 0..SENDERS {
            let path = path.clone();
            giong::spawn(async move {
                let way = Way::ALL[sender % Way::ALL.len()];
                let socket = way.sender(&path);
                let file = any_file();
                for i in 0..EACH {
                    let message = format!("{sender} {i}").into_bytes();
                    let len = message.len();
                    let sent = way.send(&socket, message, &file, &path).await;
                    assert_eq!(sent.unwrap(), len, "{way:?}");
                }
            });
        }
        giong::yield_now().await;
        read_queued(&receiver, queued).await;
        let mut next = [0; SENDERS];
        for n in 0..SENDERS * EACH {
            if n % 50 == 0 {
                sleep(Duration::from_millis(1)).await;
            }
            let recv = giong::time::timeout(AT_LAST, receiver.recv(Vec::with_capacity(64))).await;
            let (res, message) = recv.unwrap_or_else(|_| panic!("got stuck after {next:?}"));
            res.unwrap();
            let message = String::from_utf8(message).unwrap();
            let (sender, i) = message.split_once(' ').expect("a whole message");
            let next = &mut next[sender.parse::<usize>().unwrap()];
            assert_eq!(i, next.to_string(), "sender {sender}");
            *next += 1;
        }
        assert_eq!(next, [EACH; SENDERS]);
    });
}

/// A sender that waits for a receiver hears of its end: the message goes to
/// the one that has the name by then, or the send fails.
#[test]
fn a_send_that_waits_outlives_its_receiver() {
    giong::block_on(async {
        for way in Way::ALL {
            let path = Rc::new(SocketPath::new("dgram-replaced"));
            let first = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let file = any_file();
            fill(&path);
            let late = send_late(way, &sender, &file, &path).await;
            // The next one is full as well when the first ends.
            std::fs::remove_file(&path.0).unwrap();
            let second = UnixDatagram::bind(&path.0).unwrap();
            let queued = fill(&path);
            drop(first);
            if matches!(way, Way::Send | Way::SendWithFds) {
                let res = at_last(late).await;
                assert_eq!(res.unwrap_err().kind(), ErrorKind::ConnectionRefused);
                continue;
            }
            sleep(SOON).await;
            assert!(!late.is_finished());
            read_queued(&second, queued).await;
            assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
            assert_eq!(&second.recv(Vec::with_capacity(64)).await.1[..], b"late");
        }
    });
}

/// The same while the first receiver stays open and reads nothing, for a
/// message that waited for it, and for a later one that waits for its
/// successor.
#[test]
fn a_send_that_waits_finds_whoever_takes_the_address() {
    giong::block_on(async {
        for way in [Way::SendTo, Way::SendToAddr, Way::SendToWithFds] {
            let path = Rc::new(SocketPath::new("dgram-taken-over"));
            let _first = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let file = any_file();
            fill(&path);
            let late = send_late(way, &sender, &file, &path).await;
            std::fs::remove_file(&path.0).unwrap();
            let second = UnixDatagram::bind(&path.0).unwrap();
            assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
            assert_eq!(&second.recv(Vec::with_capacity(64)).await.1[..], b"late");

            fill(&path);
            std::fs::remove_file(&path.0).unwrap();
            let third = UnixDatagram::bind(&path.0).unwrap();
            let queued = fill(&path);
            let late = send_late(way, &sender, &file, &path).await;
            read_queued(&third, queued).await;
            assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
            assert_eq!(&third.recv(Vec::with_capacity(64)).await.1[..], b"late");
        }
    });
}

/// The successor may be full as well. The message then waits for room at that
/// one, not at the first, and hears of it at once: not only when the pause
/// between two tries is over, which has grown to half a second by then.
#[test]
fn a_send_that_waits_listens_to_whoever_takes_the_address() {
    const WAITS: Duration = Duration::from_millis(600);
    const AT_ONCE: Duration = Duration::from_millis(200);
    giong::block_on(async {
        for closed in [true, false] {
            let mut took = Vec::new();
            // A busy machine may be late once, but not each time.
            while took.len() < 3 && !took.iter().any(|&took| took < AT_ONCE) {
                let way = Way::SendTo;
                let path = Rc::new(SocketPath::new("dgram-successor"));
                let mut first = Some(UnixDatagram::bind(&path.0).unwrap());
                let sender = way.sender(&path);
                fill(&path);
                let late = send_late(way, &sender, &any_file(), &path).await;
                std::fs::remove_file(&path.0).unwrap();
                let second = UnixDatagram::bind(&path.0).unwrap();
                let queued = fill(&path);
                if closed {
                    first = None;
                }
                sleep(WAITS).await;
                assert!(!late.is_finished(), "there should be no room");
                let room = Instant::now();
                read_queued(&second, queued).await;
                assert_eq!(at_last(late).await.unwrap(), 4);
                took.push(room.elapsed());
                assert_eq!(&second.recv(Vec::with_capacity(64)).await.1[..], b"late");
                drop(first);
            }
            assert!(
                took.iter().any(|&took| took < AT_ONCE),
                "the first one closed: {closed}, the message took {took:?}"
            );
        }
    });
}

/// The unread messages of a receiver that is stuck keep the sender's socket
/// from being "writable", but no other receiver from getting its messages.
#[test]
fn a_receiver_that_is_stuck_holds_up_no_other() {
    giong::block_on(async {
        for way in Way::ALL {
            let stuck = SocketPath::new("dgram-stuck");
            let _stuck = UnixDatagram::bind(&stuck.0).unwrap();
            let path = Rc::new(SocketPath::new("dgram-reads"));
            let receiver = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let file = any_file();
            // More than a quarter of the buffer, and less than all of it.
            for _ in 0..3 {
                send_large(&sender, &stuck).unwrap();
            }
            let queued = fill(&path);
            let late = send_late(way, &sender, &file, &path).await;
            read_queued(&receiver, queued).await;
            assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
            assert_eq!(&receiver.recv(Vec::with_capacity(64)).await.1[..], b"late");
        }
    });
}

/// A send that waits for a receiver that never reads ends when its socket is
/// shut down.
#[test]
fn a_send_that_waits_ends_when_its_socket_is_shut_down() {
    giong::block_on(async {
        for way in Way::ALL {
            let path = Rc::new(SocketPath::new("dgram-shut"));
            let _receiver = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let file = any_file();
            fill(&path);
            let late = send_late(way, &sender, &file, &path).await;
            sender.shutdown(std::net::Shutdown::Write).unwrap();
            let res = at_last(late).await;
            assert_eq!(res.unwrap_err().kind(), ErrorKind::BrokenPipe, "{way:?}");
        }
    });
}

/// The messages of one socket that wait for the same receiver stand in line.
/// One that is not polled any more does not hold up those behind it.
#[test]
fn a_waiting_send_that_nobody_polls_holds_up_no_other() {
    giong::block_on(async {
        for way in Way::ALL {
            let path = Rc::new(SocketPath::new("dgram-line"));
            let receiver = UnixDatagram::bind(&path.0).unwrap();
            let sender = way.sender(&path);
            let file = any_file();
            let queued = fill(&path);
            let mut first = pin!(way.send(&sender, b"first".to_vec(), &file, &path));
            assert!(giong::time::timeout(SOON, first.as_mut()).await.is_err());
            let late = [0; 3].map(|_| send_late(way, &sender, &file, &path));
            let mut tasks = Vec::new();
            for late in late {
                tasks.push(late.await);
            }
            read_queued(&receiver, queued).await;
            for late in tasks {
                assert_eq!(at_last(late).await.unwrap(), 4, "{way:?}");
                assert_eq!(&receiver.recv(Vec::with_capacity(64)).await.1[..], b"late");
            }
            assert_eq!(first.await.unwrap(), 5, "{way:?}");
            assert_eq!(&receiver.recv(Vec::with_capacity(64)).await.1[..], b"first");
        }
    });
}
