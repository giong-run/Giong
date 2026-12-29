//! `TlsStream::detach` writes the connection's keys and traffic secrets
//! into one buffer, which is zeroed when it is dropped. No other copy of
//! them may go back to the allocator with the secrets in it. In a file of
//! its own: the allocator is the whole program's.
#![cfg(all(feature = "unstable-handoff", target_os = "linux"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::net::TcpStream as StdTcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use giong::net::TcpListener;
use giong_tls::rustls::pki_types::{CertificateDer, ServerName};
use giong_tls::rustls::{self, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use giong_tls::{Certificates, TlsAcceptor};

/// Counts the blocks freed that still start as a hand-over state does.
/// Growing a block frees the old one: `GlobalAlloc::realloc`'s own body.
struct Watching;

static UNWIPED: AtomicUsize = AtomicUsize::new(0);
/// The start of a state: its magic and its version.
const START: [u8; 4] = *b"GTH\x01";

// SAFETY: every call is passed to `System` as it came.
unsafe impl GlobalAlloc for Watching {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's layout. Zeroed, so that `dealloc` can read
        // a block its owner never wrote.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` is a live block of `layout.size()` bytes, and four
        // of them are read only if it has them.
        unsafe {
            if layout.size() >= START.len() && ptr.cast::<[u8; 4]>().read() == START {
                UNWIPED.fetch_add(1, Ordering::Relaxed);
            }
            System.dealloc(ptr, layout)
        }
    }
}

#[global_allocator]
static ALLOCATOR: Watching = Watching;

#[test]
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn no_copy_of_the_secrets_is_freed_unwiped() {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let acceptor = TlsAcceptor::with_certificates(
        &Certificates::from_pem(
            key.cert.pem().as_bytes(),
            key.key_pair.serialize_pem().as_bytes(),
        )
        .unwrap(),
    )
    .unwrap();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(key.cert.der().to_vec()))
        .unwrap();
    let client =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = std::thread::spawn(move || {
        let tcp = StdTcpStream::connect(addr).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut tls = StreamOwned::new(ClientConnection::new(Arc::new(client), name).unwrap(), tcp);
        tls.write_all(b"ping").unwrap();
        tls
    });
    giong::block_on(async move {
        let listener = TcpListener::from_std(listener);
        let tls = acceptor
            .accept(listener.accept().await.unwrap())
            .await
            .unwrap();
        assert_eq!(&tls.recv().await.unwrap()[..], b"ping");
        // Sends the session tickets still owed: only an idle one moves.
        tls.write_all(&b"pong"[..]).await.0.unwrap();
        let (_fd, state) = tls.detach().await.map_err(|(_, e)| e).unwrap();
        assert_eq!(state.as_bytes()[..4], START);
        assert_eq!(UNWIPED.load(Ordering::Relaxed), 0, "while it was written");
        drop(state);
        assert_eq!(UNWIPED.load(Ordering::Relaxed), 0, "the state itself");
    });
    drop(client.join().unwrap());
}
