//! [`Grant::scope`]: how work comes under a grant.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::chain::{beside, current_node, here, only, Grant, Node, Under};

impl Grant {
    /// Calls `work` at once, under this grant and every grant in force, and
    /// runs the future it returns under them. **It limits the work and does not
    /// end it**: tasks that the work started go on after this has returned,
    /// under the same grants. An effect needs a rule in each. Where the future
    /// is polled inside a further grant, that one holds as well.
    ///
    /// Tasks and threads that the work starts through giong inherit all of
    /// them and keep them until they end: use a
    /// [`task::Scope`](crate::task::Scope) inside to end them with the work.
    /// What was opened outside may be used inside. A task that was started
    /// outside stays outside, also when its handle is awaited inside.
    ///
    /// `std` calls, a C library and threads of `std::thread` are not seen. A
    /// grant cannot be taken back from work that runs.
    ///
    /// ```no_run
    /// use giong::grant::{Access, Grant};
    ///
    /// async fn count_words(path: &str) -> std::io::Result<usize> {
    ///     let text = giong::fs::read(path).await?;
    ///     Ok(String::from_utf8_lossy(&text).split_whitespace().count())
    /// }
    ///
    /// # async fn f() -> std::io::Result<()> {
    /// let docs = Grant::builder("plugin:docs")
    ///     .files("/srv/docs", Access::ReadOnly)
    ///     .build()?;
    /// let words = docs.scope(|| count_words("/srv/docs/a.txt")).await?;
    /// # let _ = words;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// `work` is a function and not a future since work may start when it is
    /// called: of `grant.scope(|| giong::spawn(job()))` the task is under the
    /// grant, which it would not be if [`spawn`](crate::spawn) were called
    /// first. For the same reason a helper of your own has to be a plain
    /// function that returns the [`GrantScope`]: an `async` one calls `scope`
    /// only when it is polled.
    ///
    /// Of several grants all have to allow an effect. To run work under two,
    /// put one inside the other: `ours.scope(|| theirs.scope(|| work()))`.
    ///
    /// Of a panic of the work only the message leaves the grant: a value of
    /// another type is dropped under it.
    ///
    /// Build a grant once, and use it for every scope. A grant that is in
    /// force already is not put around the work again, but one built anew,
    /// with the same rules, is another grant: a job that builds its own on
    /// each run, and starts the next run from inside, would run under one
    /// more each time, and keep open the directories of each.
    ///
    /// Cancel safe if the future of the work is: dropping this one drops that
    /// one, under the same grants.
    pub fn scope<F: Future>(&self, work: impl FnOnce() -> F) -> GrantScope<F> {
        let around = current_node();
        let own = Node::push_on(around.clone(), self.clone());
        let work = only(Some(&own), work);
        GrantScope {
            work: Under::new(Some(own.clone()), work),
            own,
            around,
        }
    }
}

/// Work under a [`Grant`]: the future that [`Grant::scope`] returns.
///
/// It is `Send`, `Sync` and `Unpin` if the future of the work is, and does
/// not borrow the grant. The work was called already; what is left of it runs
/// when this is awaited, and is dropped under its grants, whether it was
/// polled or not.
#[must_use = "the future of the work does nothing unless awaited"]
pub struct GrantScope<F> {
    /// The grants around the call, with the grant innermost.
    own: Arc<Node>,
    /// Under `own`, and under what is in `around` beside that.
    work: Under<F>,
    /// The chain in force around the last poll, and around the call before the
    /// first.
    around: Option<Arc<Node>>,
}

impl<F> GrantScope<F> {
    /// Has the work run under the grants around the call and those in force
    /// now: mostly they are the ones that were in force the last time.
    fn settle(&mut self) {
        let last = self.around.as_ref().map_or(std::ptr::null(), Arc::as_ptr);
        if here() == last {
            return;
        }
        self.around = current_node();
        self.work.node = match &self.around {
            Some(now) if !self.own.has_all_of(now) => beside(&self.own).or_else(current_node),
            _ => Some(self.own.clone()),
        };
    }
}

impl<F: Future> Future for GrantScope<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `work` is structurally pinned and never moved: `settle` and
        // the destructor assign its `node`, which is not. Nothing else here
        // is pinned.
        let this = unsafe { self.get_unchecked_mut() };
        this.settle();
        // SAFETY: as above.
        unsafe { Pin::new_unchecked(&mut this.work) }.poll(cx)
    }
}

impl<F> Drop for GrantScope<F> {
    /// `work` drops the future, under the grants it is given here.
    fn drop(&mut self) {
        self.settle();
    }
}

impl<F> fmt::Debug for GrantScope<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrantScope").finish_non_exhaustive()
    }
}
