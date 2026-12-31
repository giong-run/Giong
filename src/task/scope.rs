use std::cell::{Cell, OnceCell, RefCell};
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use super::context::{self, DeadlineAt};
use super::deadline::{after, poll_timer};
use super::ready::{MemberWaker, Ready};
use super::Cancelled;
use crate::companion::Untaken;
use crate::error::{Code, Error};
use crate::executor::store_waker;
use crate::slab::Slab;
use crate::time::{sleep_until, Sleep};

/// Futures that run at the same time as children of one call: none
/// outlives [`run`](Self::run), the first error cancels the rest, and the
/// children may borrow local data.
///
/// ```no_run
/// use giong::task::Scope;
///
/// # async fn fetch(url: &str) -> std::io::Result<Vec<u8>> { Ok(Vec::new()) }
/// # async fn f() -> std::io::Result<()> {
/// let urls = vec!["a".to_string(), "b".to_string()];
/// let scope = Scope::new();
/// let pages = scope
///     .run(async {
///         // Children borrow `urls`: no `'static`, no `clone`.
///         let a = scope.spawn(fetch(&urls[0]));
///         let b = scope.spawn(fetch(&urls[1]));
///         Ok((a.await, b.await))
///     })
///     .await?;
/// # let _ = pages;
/// # Ok(())
/// # }
/// ```
///
/// The rules:
///
/// * [`run`](Self::run) polls its body and every child, on the current
///   task, and returns once the body has returned **and** every child has
///   finished.
/// * A child or the body that returns `Err(e)` cancels the scope: every
///   other child and the body are dropped (which cancels their I/O), and
///   `run` returns `Err(e)`. The first error wins.
/// * [`cancel`](Self::cancel) drops every child; `run` returns the body's
///   value if the body had already returned, else
///   `Err(`[`Cancelled`]`)` converted into `E`.
/// * A scope made with [`with_deadline`](Self::with_deadline) or
///   [`with_timeout`](Self::with_timeout) runs everything inside under
///   that deadline (see the [module docs](super#deadlines)), and `run`
///   returns the deadline's `Cancelled` converted into `E` when it passes.
///   A scope with a deadline and no children is how a piece of work gets a
///   deadline:
///   `Scope::with_timeout(d).run(async { .. }).await?`.
/// * A panic in a child or the body unwinds out of `run`, as one in the
///   body itself would; the other children are dropped with the scope.
/// * Children see the deadline and the task-local values in force around
///   `run`. Children only run while `run` is awaited.
/// * The body may borrow the scope; a child cannot, since it is stored in
///   the scope. A child that needs to cancel the scope keeps a
///   [`cancel_handle`](Self::cancel_handle); one that fans out further
///   opens a `Scope` of its own.
///
/// `E` is the error type of the body and every child, [`io::Error`] unless
/// said otherwise. It must convert from [`Cancelled`], as `io::Error`
/// does (`GIONG-E0024`, `GIONG-E0025`).
///
/// Everything runs on one task, so children never run in parallel with
/// each other; they run concurrently, as any futures on one giong worker
/// do. To spread work over workers, start it with
/// [`Handle::spawn_on`](crate::Handle::spawn_on) and await the handles
/// from children.
pub struct Scope<'env, E: 'env = io::Error> {
    /// Made by the first [`spawn`](Self::spawn), [`cancel`](Self::cancel)
    /// or [`cancel_handle`](Self::cancel_handle): a scope used only for its
    /// deadline allocates nothing for it.
    shared: OnceCell<Rc<Shared<E>>>,
    children: RefCell<Slab<Child<'env>>>,
    deadline: Option<Instant>,
    running: Cell<bool>,
    /// A run has ended: what `shared` says of a cancel or an error is about
    /// that run, and the next one starts without it.
    ended: Cell<bool>,
}

struct Child<'env> {
    /// `None` while it is being polled.
    fut: Option<Pin<Box<dyn Future<Output = ()> + 'env>>>,
    /// Set right after the child gets its slot, which its waker names.
    waker: Option<(Arc<MemberWaker>, Waker)>,
    /// The capability grants in force where the child was spawned. Mostly
    /// they are those of the scope's run; a scope reached from inside an
    /// inner grant (a borrow of an outer scope) is no way out of it.
    #[cfg(feature = "unstable-grants")]
    grants: Option<Arc<crate::grant::Node>>,
}

/// A child dropped before it finished: its destructors run under its
/// grants, as its polls would have.
#[cfg(feature = "unstable-grants")]
impl Drop for Child<'_> {
    fn drop(&mut self) {
        if let (Some(fut), Some(grants)) = (self.fut.take(), &self.grants) {
            let _grants = crate::grant::enter_beside(grants);
            crate::grant::contain_drop(|| drop(fut));
        }
    }
}

struct Shared<E> {
    flags: Rc<Flags>,
    /// The first error, of whoever failed.
    failure: RefCell<Option<Untaken<E>>>,
}

/// The part of a scope's state that does not depend on its error type,
/// shared with its [`CancelHandle`]s.
struct Flags {
    ready: Arc<Ready>,
    cancelled: Cell<bool>,
    failed: Cell<bool>,
}

impl Flags {
    fn cancel(&self) {
        self.cancelled.set(true);
        self.ready.wake_parent();
    }

    fn stopped(&self) -> bool {
        self.cancelled.get() || self.failed.get()
    }
}

impl<E> Shared<E> {
    fn fail(&self, e: E) {
        let mut failure = self.failure.borrow_mut();
        if failure.is_none() && !self.flags.failed.get() {
            *failure = Some(Untaken::new(e));
            drop(failure);
            self.flags.failed.set(true);
            self.flags.ready.wake_parent();
        }
    }

    fn stopped(&self) -> bool {
        self.flags.stopped()
    }
}

/// The run-queue id of the body among the children.
const BODY: usize = usize::MAX;

impl<'env> Scope<'env> {
    /// A scope without a deadline of its own (one in force around
    /// [`run`](Self::run) still holds), whose body and children fail with
    /// [`io::Error`]. For another error type, see [`typed`](Self::typed).
    pub fn new() -> Self {
        Self::typed(None)
    }

    /// A scope whose [`run`](Self::run) ends at `at`, with
    /// [`io::Error`] as its error type.
    pub fn with_deadline(at: Instant) -> Self {
        Self::typed(Some(at))
    }

    /// A scope whose [`run`](Self::run) ends `duration` after this call,
    /// with [`io::Error`] as its error type.
    pub fn with_timeout(duration: Duration) -> Self {
        Self::typed(Some(after(duration)))
    }
}

impl<'env, E: 'env> Scope<'env, E> {
    /// A scope whose body and children fail with `E` rather than
    /// [`io::Error`] (which [`new`](Scope::new),
    /// [`with_deadline`](Scope::with_deadline) and
    /// [`with_timeout`](Scope::with_timeout) make), with the deadline
    /// `deadline` if it is `Some`:
    /// `Scope::<MyError>::typed(None)`. `E` must convert from
    /// [`Cancelled`].
    pub fn typed(deadline: Option<Instant>) -> Self {
        Self {
            shared: OnceCell::new(),
            children: RefCell::new(Slab::new()),
            deadline,
            running: Cell::new(false),
            ended: Cell::new(false),
        }
    }

    fn shared(&self) -> &Rc<Shared<E>> {
        self.shared.get_or_init(|| {
            Rc::new(Shared {
                flags: Rc::new(Flags {
                    ready: Arc::new(Ready::default()),
                    cancelled: Cell::new(false),
                    failed: Cell::new(false),
                }),
                failure: RefCell::new(None),
            })
        })
    }

    /// `true` once the scope was cancelled or failed.
    fn stopped(&self) -> bool {
        self.shared.get().is_some_and(|s| s.stopped())
    }

    /// Starts `fut` as a child of the scope. Its `Ok` value comes out of
    /// the returned handle; an `Err` cancels the scope (see the type docs).
    pub fn spawn<T, F>(&self, fut: F) -> ScopeHandle<T>
    where
        T: 'env,
        F: Future<Output = Result<T, E>> + 'env,
    {
        let slot = Rc::new(Slot {
            value: RefCell::new(None),
            waker: RefCell::new(None),
            done: Cell::new(false),
        });
        let child_slot = slot.clone();
        let shared = self.shared().clone();
        let fut = Box::pin(async move {
            match fut.await {
                Ok(value) => child_slot.set(value),
                Err(e) => shared.fail(e),
            }
        });
        let mut children = self.children.borrow_mut();
        let id = children.insert(Child {
            fut: Some(fut),
            waker: None,
            #[cfg(feature = "unstable-grants")]
            grants: crate::grant::current_node(),
        });
        children.get_mut(id).expect("just inserted").waker =
            Some(MemberWaker::new(id, &shared_ready(self)));
        ScopeHandle { slot }
    }

    /// Cancels the scope: every child is dropped at the next poll of
    /// [`run`](Self::run), and so is the body if it has not returned yet.
    /// Before the scope's first run, that run then starts nothing; after a
    /// run has ended, it changes nothing for the next one.
    pub fn cancel(&self) {
        self.shared().flags.cancel();
    }

    /// A handle that cancels this scope, for a child to keep: a child
    /// cannot borrow the scope it runs in (it is stored inside it).
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            flags: self.shared().flags.clone(),
        }
    }

    /// `true` once [`cancel`](Self::cancel) was called or a child or the
    /// body returned an error, during the current or last run.
    pub fn is_cancelled(&self) -> bool {
        self.stopped()
    }

    /// Runs `body` and every child until all have finished: see the type
    /// docs.
    ///
    /// # Panics
    ///
    /// With [`GIONG-E0026`](crate::error::Code::ScopeAlreadyRunning) when
    /// the scope is already being run by another `run` future.
    pub fn run<'s, T, B>(&'s self, body: B) -> Run<'s, 'env, E, T, B>
    where
        B: Future<Output = Result<T, E>>,
        E: From<Cancelled>,
    {
        Run {
            scope: self,
            body: Some(body),
            output: None,
            timer: None,
            armed: None,
            kernel: None,
            started: false,
            body_solo: false,
            woken: Vec::new(),
            body_waker: None,
        }
    }

    /// Drops every child (outside of the borrow: their destructors may use
    /// the scope).
    fn drop_children(&self) {
        if self.children.borrow().len() != 0 {
            let children = self.children.borrow_mut().take_all();
            drop(children);
        }
        if let Some(shared) = self.shared.get() {
            shared.flags.ready.clear();
        }
    }
}

impl<'env, E: 'env> Default for Scope<'env, E> {
    fn default() -> Self {
        Self::typed(None)
    }
}

impl<'env, E: 'env> fmt::Debug for Scope<'env, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scope")
            .field("children", &self.children.borrow().len())
            .field("deadline", &self.deadline)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// Cancels the [`Scope`] it came from, like [`Scope::cancel`]: see
/// [`Scope::cancel_handle`].
#[derive(Clone)]
pub struct CancelHandle {
    flags: Rc<Flags>,
}

impl CancelHandle {
    /// Cancels the scope.
    pub fn cancel(&self) {
        self.flags.cancel();
    }

    /// `true` once the scope was cancelled or failed.
    pub fn is_cancelled(&self) -> bool {
        self.flags.stopped()
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelHandle")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// What a child shares with its [`ScopeHandle`].
struct Slot<T> {
    /// Until the handle takes it. Of the child: when nobody does, it is
    /// dropped as that would have dropped it.
    value: RefCell<Option<Untaken<T>>>,
    waker: RefCell<Option<Waker>>,
    done: Cell<bool>,
}

impl<T> Slot<T> {
    fn set(&self, value: T) {
        *self.value.borrow_mut() = Some(Untaken::new(value));
        self.done.set(true);
        let waker = self.waker.borrow_mut().take();
        if let Some(waker) = waker {
            crate::executor::wake(waker);
        }
    }
}

/// The handle of a child started with [`Scope::spawn`]. Awaiting it gives
/// the child's `Ok` value. (An `Err` cancels the scope, the body with it,
/// so the body never sees one.)
#[must_use = "a child runs whether or not its handle is awaited; drop the handle if its value is not needed"]
pub struct ScopeHandle<T> {
    slot: Rc<Slot<T>>,
}

impl<T> ScopeHandle<T> {
    /// `true` once the child has returned its value.
    pub fn is_finished(&self) -> bool {
        self.slot.done.get()
    }
}

impl<T> Future for ScopeHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        if let Some(value) = self.slot.value.borrow_mut().take() {
            return Poll::Ready(value.into_inner());
        }
        assert!(
            !self.slot.done.get(),
            "ScopeHandle polled after it returned its value"
        );
        let old = store_waker(&mut self.slot.waker.borrow_mut(), cx.waker());
        // After the borrow.
        drop(old);
        Poll::Pending
    }
}

impl<T> fmt::Debug for ScopeHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopeHandle")
            .field("finished", &self.is_finished())
            .finish()
    }
}

/// Future returned by [`Scope::run`].
#[must_use = "futures do nothing unless awaited"]
pub struct Run<'s, 'env, E: 'env, T, B> {
    scope: &'s Scope<'env, E>,
    /// Pinned with the `Run`; `None` once it has returned or was dropped.
    body: Option<B>,
    /// The body's value, until every child has finished.
    output: Option<T>,
    timer: Option<Sleep>,
    armed: Option<Waker>,
    kernel: Option<DeadlineAt>,
    started: bool,
    /// The body was last polled with the run's own waker, as it is while
    /// the scope has no children: it is then polled at every poll of the
    /// run, which is woken by whatever wakes the body.
    body_solo: bool,
    woken: Vec<usize>,
    /// The body's waker while the scope has children: it marks the body as
    /// woken, like a child's. Made when first needed.
    body_waker: Option<(Arc<MemberWaker>, Waker)>,
}

impl<'s, 'env, E: 'env, T, B> Run<'s, 'env, E, T, B> {
    /// Drops the body and every child, and ends the run.
    fn finish(self: Pin<&mut Self>) {
        // SAFETY: `body` is structurally pinned; it is dropped in place by
        // `Pin::set` and never moved. The other fields are not pinned.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: as above.
        unsafe { Pin::new_unchecked(&mut this.body) }.set(None);
        this.scope.drop_children();
        if this.started {
            this.started = false;
            this.scope.running.set(false);
            this.scope.ended.set(true);
        }
    }
}

impl<'s, 'env, E, T, B> Future for Run<'s, 'env, E, T, B>
where
    E: From<Cancelled> + 'env,
    B: Future<Output = Result<T, E>>,
{
    type Output = Result<T, E>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<T, E>> {
        // No field is read through `self` here: that would borrow the whole
        // `Run`, and with it a body that may hold a borrow of itself.
        // SAFETY: `body` is not touched, and the other fields are not pinned.
        let this = unsafe { self.as_mut().get_unchecked_mut() };
        let scope = this.scope;
        if !this.started {
            if scope.running.replace(true) {
                already_running();
            }
            this.started = true;
            // The body has not been polled yet.
            this.body_solo = true;
            if let Some(shared) = scope.shared.get() {
                if scope.ended.get() {
                    shared.failure.borrow_mut().take();
                    shared.flags.cancelled.set(false);
                    shared.flags.failed.set(false);
                } else if shared.flags.cancelled.get() {
                    // Cancelled before its first run started.
                    self.as_mut().finish();
                    return Poll::Ready(Err(E::from(Cancelled::requested())));
                }
            }
        }
        if let Some(at) = scope.deadline {
            if crate::record::now() >= at {
                self.as_mut().finish();
                return Poll::Ready(Err(E::from(Cancelled::deadline())));
            }
        }
        {
            // SAFETY: `body` is structurally pinned (see `finish`); the other
            // fields are not.
            let this = unsafe { self.as_mut().get_unchecked_mut() };
            this.poll_members(cx);
        }
        if let Some(shared) = scope.shared.get() {
            let failure = shared.failure.borrow_mut().take();
            if let Some(e) = failure {
                self.as_mut().finish();
                return Poll::Ready(Err(e.into_inner()));
            }
            if shared.flags.cancelled.get() {
                // SAFETY: `output` is not pinned.
                let output = unsafe { self.as_mut().get_unchecked_mut() }.output.take();
                self.as_mut().finish();
                return Poll::Ready(output.ok_or_else(|| E::from(Cancelled::requested())));
            }
        }
        // SAFETY: `body` is not moved; `output` and `timer` are not pinned.
        let this = unsafe { self.as_mut().get_unchecked_mut() };
        // This looks only at whether there is a body: `is_none`, which clippy
        // would have here, borrows it (see above).
        #[allow(clippy::redundant_pattern_matching)]
        let ended = matches!(this.body, None);
        if ended && scope.children.borrow().len() == 0 {
            let output = this.output.take();
            self.as_mut().finish();
            if let Some(output) = output {
                return Poll::Ready(Ok(output));
            }
            // Only a run that was already finished gets here.
            panic!("Scope::run polled after it returned");
        }
        if let Some(at) = scope.deadline {
            let timer = this.timer.get_or_insert_with(|| sleep_until(at));
            if poll_timer(timer, &mut this.armed, cx).is_ready() {
                self.as_mut().finish();
                return Poll::Ready(Err(E::from(Cancelled::deadline())));
            }
        }
        Poll::Pending
    }
}

impl<'s, 'env, E, T, B> Run<'s, 'env, E, T, B>
where
    E: 'env,
    B: Future<Output = Result<T, E>>,
{
    /// Polls the body and the children that were woken, and what they wake.
    ///
    /// Only reached through the pinned `Run`, as [`poll_body`](Self::poll_body).
    fn poll_members(&mut self, cx: &mut Context<'_>) {
        let scope = self.scope;
        let _deadline = scope.deadline.map(|at| {
            context::enter_deadline(*self.kernel.get_or_insert_with(|| DeadlineAt::new(at)))
        });
        let had_shared = scope.shared.get().is_some();
        if let Some(shared) = scope.shared.get() {
            shared.flags.ready.set_parent(cx.waker());
            shared.flags.ready.take(&mut self.woken);
            // Oldest first; members woken while these run wait for the
            // next poll, so a child that keeps waking itself cannot hold
            // the others back.
            self.woken.reverse();
        }
        if self.body_solo {
            self.poll_body(cx);
        }
        while let Some(id) = self.woken.pop() {
            if scope.stopped() {
                break;
            }
            if id == BODY {
                self.poll_body(cx);
                continue;
            }
            let taken = {
                let mut children = scope.children.borrow_mut();
                children.get_mut(id).and_then(|child| {
                    let (state, waker) = child.waker.as_ref()?;
                    let fut = child.fut.take()?;
                    state.clear();
                    Some((
                        fut,
                        waker.clone(),
                        #[cfg(feature = "unstable-grants")]
                        child.grants.clone(),
                    ))
                })
            };
            #[cfg(not(feature = "unstable-grants"))]
            let Some((mut fut, waker)) = taken
            else {
                continue;
            };
            #[cfg(feature = "unstable-grants")]
            let Some((mut fut, waker, grants)) = taken
            else {
                continue;
            };
            let mut child = || {
                let mut cx = Context::from_waker(&waker);
                fut.as_mut().poll(&mut cx).is_ready()
            };
            #[cfg(not(feature = "unstable-grants"))]
            let done = child();
            // Kept until the child's future is dropped, below.
            #[cfg(feature = "unstable-grants")]
            let grants = grants.as_ref().map(crate::grant::enter_beside);
            #[cfg(feature = "unstable-grants")]
            let done = match &grants {
                Some(beside) if beside.adds() => crate::grant::contain(child),
                _ => child(),
            };
            let mut children = scope.children.borrow_mut();
            if done {
                children.remove(id);
                drop(children);
                drop(fut);
            } else if let Some(child) = children.get_mut(id) {
                child.fut = Some(fut);
            }
        }
        self.woken.clear();
        if !had_shared {
            if let Some(shared) = scope.shared.get() {
                // The body spawned the first children (or cancelled)
                // during this poll: they are polled at the next one.
                shared.flags.ready.set_parent(cx.waker());
                cx.waker().wake_by_ref();
            }
        }
    }

    /// Polls the body, if it has not returned: with the run's own waker
    /// while the scope has no children, so that a scope used only for its
    /// deadline costs no waker of its own; with the body's member waker
    /// otherwise.
    ///
    /// Only reached through the pinned `Run` in `poll`: `body` is
    /// structurally pinned there.
    fn poll_body(&mut self, cx: &mut Context<'_>) {
        // SAFETY: `self` is the pinned `Run` (see above); `body` is never
        // moved out of it.
        let mut body = unsafe { Pin::new_unchecked(&mut self.body) };
        let Some(fut) = body.as_mut().as_pin_mut() else {
            self.body_solo = false;
            return;
        };
        let scope = self.scope;
        let solo = scope.children.borrow().len() == 0;
        let polled = if solo {
            fut.poll(cx)
        } else {
            let ready = shared_ready(scope);
            let (state, waker) = self
                .body_waker
                .get_or_insert_with(|| MemberWaker::idle(BODY, &ready));
            state.clear();
            fut.poll(&mut Context::from_waker(waker))
        };
        self.body_solo = solo;
        match polled {
            Poll::Ready(Ok(value)) => {
                self.output = Some(value);
                body.set(None);
                self.body_solo = false;
            }
            Poll::Ready(Err(e)) => {
                body.set(None);
                self.body_solo = false;
                scope.shared().fail(e);
            }
            Poll::Pending => {}
        }
    }
}

/// The ready list of `scope`'s members.
fn shared_ready<E>(scope: &Scope<'_, E>) -> Arc<Ready> {
    scope.shared().flags.ready.clone()
}

impl<'s, 'env, E: 'env, T, B> Drop for Run<'s, 'env, E, T, B> {
    fn drop(&mut self) {
        if self.started {
            // SAFETY: `drop` is the last use of `self`, which is pinned for
            // its whole life: `finish` drops the body in place.
            unsafe { Pin::new_unchecked(self) }.finish();
        }
    }
}

impl<'s, 'env, E: 'env, T, B> fmt::Debug for Run<'s, 'env, E, T, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Run")
            .field("scope", self.scope)
            .finish_non_exhaustive()
    }
}

#[cold]
#[track_caller]
fn already_running() -> ! {
    panic!(
        "{}",
        Error::new(
            Code::ScopeAlreadyRunning,
            "Scope::run was polled while another run of the same scope is still going",
            "await one run of a scope at a time. To run more work in it, call scope.spawn from \
             the body or a child; for independent groups of work, make a Scope for each.",
        )
    )
}
