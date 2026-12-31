//! How work comes under a capability grant (`grants`):
//! `Grant::scope`, from the call of the work to the drop of what is left of
//! it. What a grant refuses is in tests/grant.rs, and that no work gets rid
//! of one in tests/grant_escape.rs.
#![cfg(feature = "grants")]

use std::cell::RefCell;
use std::fmt::Debug;
use std::future::{poll_fn, ready, Future};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use giong::fs::File;
use giong::grant::{check, is_refusal, Access, Effect, Grant, GrantBuilder, GrantScope};
#[cfg(feature = "unstable-grants")]
use giong::grant::{live, Secret};
use giong::net::{TcpListener, TcpStream};

/// A grant that allows connecting to the `ports` of loopback.
fn ports(ports: &[u16]) -> Grant {
    let one = |grant: GrantBuilder, port| grant.connect(&format!("127.0.0.1:{port}"));
    let grant = ports.iter().fold(Grant::builder("ports"), one);
    grant.build().unwrap()
}

/// Which of the ports 1 to 3 of loopback the grants in force allow.
fn allowed() -> Vec<u16> {
    let ok = |port: &u16| check(Effect::connect(([127, 0, 0, 1], *port).into())).is_ok();
    (1..=3).filter(ok).collect()
}

/// Whether a grant refuses listening: with giong's own operation, which can
/// be made on a worker only.
fn refuses() -> bool {
    match TcpListener::bind("127.0.0.1:0") {
        Ok(_) => false,
        Err(e) if is_refusal(&e) => true,
        Err(e) => panic!("{e}"),
    }
}

/// Polls `work` once, which is not done then.
async fn poll_once(mut work: Pin<&mut impl Future>) {
    let pending = poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx).is_pending()));
    assert!(pending.await);
}

/// Says what the grants in force allow when it is dropped.
#[derive(Clone, Default)]
struct Dropped(Rc<RefCell<Vec<Vec<u16>>>>);

struct SaysOnDrop(Dropped);

impl Drop for SaysOnDrop {
    fn drop(&mut self) {
        self.0 .0.borrow_mut().push(allowed());
    }
}

impl Dropped {
    /// Work that waits for ever, and says it when it is dropped.
    fn work(&self) -> impl Future<Output = ()> {
        let says = SaysOnDrop(self.clone());
        async move {
            let _says = says;
            std::future::pending().await
        }
    }

    fn take(&self) -> Vec<Vec<u16>> {
        self.0.take()
    }
}

/// Says what the grants in force allow each time it is woken.
#[derive(Default)]
struct Woken(Mutex<Vec<Vec<u16>>>);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.lock().unwrap().push(allowed());
    }
}

/// The value of a panic, which says it when it is dropped.
struct Payload(Arc<Woken>);

impl Drop for Payload {
    fn drop(&mut self) {
        self.0.clone().wake();
    }
}

/// Work may start when it is called, before anything is polled.
#[test]
fn work_that_starts_at_the_call_is_under_the_grant() {
    let grant = ports(&[]);
    giong::block_on(async {
        assert!(!refuses());
        assert!(grant
            .scope(|| giong::spawn(async { refuses() }))
            .await
            .unwrap());
        assert!(grant
            .scope(|| giong::spawn_blocking(refuses))
            .await
            .unwrap());
        assert!(grant.scope(|| ready(refuses())).await);
        fn tool() -> impl Future<Output = bool> {
            let started = giong::spawn(async { refuses() });
            async move { started.await.unwrap() }
        }
        assert!(grant.scope(tool).await);
        // A task that was there before is not.
        let before = giong::spawn(async { refuses() });
        assert!(!grant.scope(|| before).await.unwrap());
        assert!(!refuses());
    });
}

/// What the work is given may be borrowed, and changed.
#[test]
fn work_may_borrow() {
    let name = String::from("a name");
    let mut seen = Vec::new();
    let work = ports(&[]).scope(|| async {
        giong::yield_now().await;
        seen.push((name.len(), refuses()));
    });
    giong::block_on(work);
    assert_eq!((seen, name.as_str()), (vec![(6, true)], "a name"));
}

#[test]
fn an_async_closure_is_work() {
    let name = String::from("a name");
    let work = ports(&[]).scope(async || (name.len(), refuses()));
    assert_eq!(giong::block_on(work), (6, true));
}

/// Of the grants around the call and of those around the poll, all hold: also
/// for a task that the work starts, and where one future is polled in several
/// places.
#[test]
fn the_grants_around_the_call_and_around_the_poll_hold() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let here_and_in_a_task = || async {
        giong::yield_now().await;
        let task = giong::spawn(async { allowed() });
        (allowed(), task.await.unwrap())
    };
    let both = || (vec![2], vec![2]);
    giong::block_on(async {
        // One in the other, either way.
        let work = a.scope(|| b.scope(here_and_in_a_task));
        assert_eq!(work.await, both());
        let work = b.scope(|| async { a.scope(here_and_in_a_task).await });
        assert_eq!(work.await, both());
        // Called outside and polled inside, and the other way round.
        let called = b.scope(here_and_in_a_task);
        assert_eq!(a.scope(|| called).await, both());
        let called = a.scope(|| ready(b.scope(here_and_in_a_task))).await;
        assert_eq!(called.await, both());

        // Each time those that are there then.
        let every_poll = async {
            let mut seen = Vec::new();
            for _ in 0..6 {
                seen.push(allowed());
                giong::yield_now().await;
            }
            seen
        };
        let mut work = std::pin::pin!(ports(&[1, 2, 3]).scope(|| every_poll));
        poll_once(work.as_mut()).await;
        a.scope(|| poll_once(work.as_mut())).await;
        a.scope(|| poll_once(work.as_mut())).await;
        b.scope(|| poll_once(work.as_mut())).await;
        a.scope(|| b.scope(|| poll_once(work.as_mut()))).await;
        poll_once(work.as_mut()).await;
        let all = vec![1, 2, 3];
        let (a, b) = (vec![1, 2], vec![2, 3]);
        assert_eq!(work.await, [all.clone(), a.clone(), a, b, vec![2], all]);
    });
}

/// Also where it was in force around already, and where the grants around the
/// poll are in another order: what the work sees of its grants does not depend
/// on where it is awaited.
#[cfg(feature = "unstable-grants")]
#[test]
fn the_grant_of_a_scope_is_the_innermost() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let innermost = || async { live().pop().unwrap().rules() };
    giong::block_on(async {
        let work = || a.scope(|| b.scope(|| a.scope(innermost)));
        assert_eq!(work().await, a.rules());
        let called = a.scope(|| b.scope(|| ready(a.scope(innermost)))).await;
        assert_eq!(a.scope(|| b.scope(|| called)).await, a.rules());
    });
}

/// Work whose grant is in force already where it is polled, or dropped, with
/// another inside that: there is nothing to add, and all of them hold.
#[test]
fn a_scope_of_a_grant_in_force_already_keeps_the_others() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let dropped = Dropped::default();
    giong::block_on(async {
        let called = a.scope(|| async { allowed() });
        assert_eq!(a.scope(|| b.scope(|| called)).await, [2]);
        let called = a.scope(|| dropped.work());
        a.scope(|| b.scope(|| async { drop(called) })).await;
        assert_eq!(dropped.take(), [[2]]);
    });
}

/// Wherever, and before the first poll too.
#[test]
fn what_is_left_of_the_work_is_dropped_under_the_grants() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let dropped = Dropped::default();
    giong::block_on(async {
        drop(a.scope(|| dropped.work()));
        assert_eq!(dropped.take(), [[1, 2]], "never polled");

        let mut work = Box::pin(a.scope(|| dropped.work()));
        poll_once(work.as_mut()).await;
        drop(work);
        assert_eq!(dropped.take(), [[1, 2]], "polled once");

        // Where another grant is in force, which it was not polled in.
        let mut work = Box::pin(a.scope(|| dropped.work()));
        poll_once(work.as_mut()).await;
        b.scope(|| async { drop(work) }).await;
        assert_eq!(dropped.take(), [[2]], "polled outside, dropped inside");

        let mut work = Box::pin(a.scope(|| dropped.work()));
        b.scope(|| poll_once(work.as_mut())).await;
        drop(work);
        assert_eq!(dropped.take(), [[1, 2]], "polled inside, dropped outside");

        // Work that returned keeps nothing back.
        let says = SaysOnDrop(dropped.clone());
        a.scope(|| async move { drop(says) }).await;
        assert_eq!(dropped.take(), [[1, 2]], "at its end");
    });
}

/// Of a panic, in the function or in its future, the code around the grant
/// gets the message; what the work was given is dropped under the grant.
#[test]
fn a_panic_leaves_its_message_alone() {
    thread_local!(static CARRIED: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) });
    /// What a panic carries can be of any type that is `Send`.
    struct Carried;
    impl Drop for Carried {
        fn drop(&mut self) {
            CARRIED.set(allowed());
        }
    }
    let grant = ports(&[1]);
    let dropped = Dropped::default();
    let at_the_call = |says: SaysOnDrop| {
        let work = move || -> std::future::Ready<()> {
            let _says = &says;
            std::panic::panic_any(Carried)
        };
        drop(grant.scope(work));
    };
    let at_a_poll = |says: SaysOnDrop| {
        let work = async move {
            let _says = says;
            std::panic::panic_any(Carried)
        };
        giong::block_on(grant.scope(|| work))
    };
    for panics in [&at_the_call as &dyn Fn(_), &at_a_poll] {
        let says = SaysOnDrop(dropped.clone());
        let work = std::panic::AssertUnwindSafe(|| panics(says));
        let payload = std::panic::catch_unwind(work).unwrap_err();
        assert!(payload.is::<&'static str>(), "a value left the grant");
        assert_eq!((dropped.take(), CARRIED.take()), (vec![vec![1]], vec![1]));
        assert_eq!(allowed(), [1, 2, 3], "no grant is left in force");
    }
}

/// What a panic carries is a value of the work under both grants: the code
/// under the outer one alone, which catches it or awaits the task, drops the
/// message and not that.
#[test]
fn a_panic_leaves_its_message_alone_to_the_grant_around() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let dropped = Arc::new(Woken::default());
    let take = || std::mem::take(&mut *dropped.0.lock().unwrap());
    giong::block_on(a.scope(|| async {
        let payload = Payload(dropped.clone());
        let mut work = Box::pin(b.scope(|| async move { std::panic::panic_any(payload) }));
        let caught = poll_fn(|cx| {
            let poll = std::panic::AssertUnwindSafe(|| work.as_mut().poll(cx));
            Poll::Ready(std::panic::catch_unwind(poll).unwrap_err())
        });
        drop::<Box<dyn std::any::Any + Send>>(caught.await);
        assert_eq!(take(), [[2]], "of a scope");

        let payload = Payload(dropped.clone());
        let panics = async move { std::panic::panic_any(payload) };
        let task = b.scope(|| ready(giong::spawn(panics))).await;
        drop(task.await.unwrap_err());
        assert_eq!(take(), [[2]], "of a task");
    }));
}

/// Something giong made keeps the waker of who waits for it, under the grants
/// of that poll. The next poll may come with the same waker under others.
#[test]
fn a_waker_that_is_kept_has_the_grants_of_the_last_poll() {
    let (a, b) = (ports(&[1, 2]), ports(&[2, 3]));
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let notify = giong::sync::Notify::new();
    giong::block_on(async {
        let mut wait = std::pin::pin!(notify.notified());
        for grant in [&a, &b] {
            let poll = || ready(wait.as_mut().poll(&mut Context::from_waker(&waker)));
            assert!(grant.scope(poll).await.is_pending());
        }
        notify.notify_one();
    });
    assert_eq!(*woken.0.lock().unwrap(), [[2, 3]]);
}

/// Work under a grant wakes the code around it, which is under the grants
/// that it polled the work under, the last time, and under none if it was
/// under none.
#[test]
fn the_waker_around_a_scope_has_the_grants_of_the_last_poll() {
    let (a, b, c) = (ports(&[1, 2]), ports(&[2, 3]), ports(&[]));
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    giong::block_on(async {
        let wakes = || {
            poll_fn(|cx| {
                cx.waker().wake_by_ref();
                Poll::<()>::Pending
            })
        };
        let mut work = std::pin::pin!(c.scope(wakes));
        let mut poll = || work.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(poll().is_pending());
        assert!(a.scope(|| ready(poll())).await.is_pending());
        assert!(b.scope(|| ready(poll())).await.is_pending());
    });
    let (none, a, b) = (vec![1, 2, 3], vec![1, 2], vec![2, 3]);
    assert_eq!(*woken.0.lock().unwrap(), [none, a, b]);
}

/// What was opened outside is in the hands of the work, which uses it whatever
/// its grant says.
#[test]
fn what_was_opened_outside_is_used_inside() {
    let path = std::env::temp_dir().join(format!("giong-grant-scope-{}", std::process::id()));
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap());
        let client = client.await.unwrap();
        let file = File::create(&path).await.unwrap();
        let work = || async {
            assert!(refuses());
            assert!(is_refusal(&File::open(&path).await.err().unwrap()));
            let server = listener.accept().await?;
            client.write_all("from outside").await.0?;
            let (read, bytes) = server.read(vec![0; 64]).await;
            let bytes = bytes[..read?].to_vec();
            file.write_all_at(bytes, 0).await.0
        };
        let nothing = Grant::builder("nothing").build().unwrap();
        nothing.scope(work).await.unwrap();
    });
    assert_eq!(std::fs::read(&path).unwrap(), b"from outside");
    std::fs::remove_file(&path).unwrap();
}

/// What the types can do is part of the API: a type that can be sent today
/// stays so. `Effect` is in `tests/grant_check.rs`.
#[test]
fn the_types_can_do_what_they_are_said_to() {
    fn grant<T: Clone + Debug + Send + Sync + Unpin + UnwindSafe + RefUnwindSafe + 'static>() {}
    fn builder<T: Debug + Send + Sync + Unpin + UnwindSafe + RefUnwindSafe + 'static>() {}
    fn access<T: Copy + Debug + Eq + Send + Sync + Unpin + 'static>() {}
    fn scope<T: Debug + Send + Sync + Unpin + 'static>() {}
    grant::<Grant>();
    builder::<GrantBuilder>();
    access::<Access>();
    scope::<GrantScope<std::future::Ready<()>>>();

    // A builder shows its rules, and of a secret the name.
    let builder = Grant::builder("x")
        .connect("example.com:443")
        .rules("listen 127.0.0.1:80\nnonsense here");
    let shown = "GrantBuilder { label: \"x\", audit: false, rules: [\"connect example.com:443\", \
                 \"listen 127.0.0.1:80\", \"nonsense here\"";
    assert_eq!(format!("{builder:?}"), format!("{shown}], .. }}"));
    #[cfg(feature = "unstable-grants")]
    {
        let key = Secret::new("KEY", "never shown");
        let builder = builder.secret(&key, "example.com:443");
        let secret = "\"secret KEY to example.com:443\"";
        assert_eq!(format!("{builder:?}"), format!("{shown}, {secret}], .. }}"));
    }
}

/// Whether the future can be sent and moved is decided by that of the work
/// alone, and it can be named.
#[test]
fn the_future_is_what_that_of_the_work_is() {
    fn all<T: Send + Sync + Unpin + 'static>(work: T) -> T {
        work
    }
    fn sent<T: Send + 'static>(work: T) -> T {
        work
    }
    type Work = Pin<Box<dyn Future<Output = usize> + Send + Sync>>;
    struct Tool {
        running: GrantScope<Work>,
    }
    let kept = Rc::new(6);
    // The function has an `Rc`, and its future only what was in that.
    let running = ports(&[]).scope(|| -> Work {
        let len = *kept;
        Box::pin(async move { len })
    });
    let tool = Tool {
        running: all(running),
    };
    assert_eq!(giong::block_on(tool.running), 6);
    // One that cannot be moved.
    let len = *kept;
    let work = ports(&[]).scope(|| async move {
        let len = &len;
        ready(()).await;
        *len
    });
    let other = std::thread::spawn(move || giong::block_on(sent(work)));
    assert_eq!(other.join().unwrap(), 6);
}

/// A grant is used as often as somebody likes, and is not needed any more
/// once the work was called.
#[test]
fn the_future_does_not_borrow_the_grant() {
    let grant = ports(&[1]);
    let work = [(); 2].map(|()| grant.scope(|| async { allowed() }));
    drop(grant);
    for work in work {
        assert_eq!(giong::block_on(work), [1]);
    }
}
