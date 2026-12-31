//! `Compat` in the hands of work under a capability grant (giong's
//! `grants`; this crate has no feature for it).

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use futures_util::task::noop_waker_ref;
use giong::error::{code, Code};
use giong::grant::Grant;
use giong::net::{TcpListener, TcpStream};
use giong_compat::Compat;
use tokio::io::AsyncWrite;

/// A waker that tries to listen when the last clone of it is dropped: `Some`
/// code of the refusal, `None` if it had its way.
struct TriesOnDrop(Arc<Mutex<Vec<Option<Code>>>>);

impl Wake for TriesOnDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for TriesOnDrop {
    fn drop(&mut self) {
        let got = TcpListener::bind("127.0.0.1:0").map_err(|e| code(&e));
        self.0.lock().unwrap().push(got.err().flatten());
    }
}

/// A stream keeps the waker its send was last polled with. One of granted
/// work is code of that work, and has the grant when the stream, used
/// outside again, lets go of it.
#[test]
fn a_waker_the_stream_keeps_has_the_grant() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        // Never read from: the socket fills up, and a send waits.
        let _peer = listener.accept().await.unwrap();
        let mut stream = Compat::new(client);
        let dropped = Arc::default();
        let nothing = Grant::builder("nothing").build().unwrap();
        let work = async {
            let waker = Waker::from(Arc::new(TriesOnDrop(Arc::clone(&dropped))));
            let mut cx = Context::from_waker(&waker);
            let data = vec![0; 1 << 20];
            while let Poll::Ready(sent) = Pin::new(&mut stream).poll_write(&mut cx, &data) {
                sent?;
            }
            Ok::<_, io::Error>(())
        };
        nothing.scope(|| work).await.unwrap();
        assert_eq!(*dropped.lock().unwrap(), []);
        let mut cx = Context::from_waker(noop_waker_ref());
        // It waits, or the socket has room by now, as macOS makes it when the
        // buffers of a loopback connection grow: the waker is let go of either way.
        if let Poll::Ready(sent) = Pin::new(&mut stream).poll_flush(&mut cx) {
            sent.unwrap();
        }
        assert_eq!(*dropped.lock().unwrap(), [Some(Code::GrantDenied)]);
    });
}
