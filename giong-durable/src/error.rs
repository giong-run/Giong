//! Errors. Every error carries one of giong's codes in the range claimed
//! for this crate, `GIONG-E0700` to `GIONG-E0719` (the `Durable*` variants of
//! [`giong::error::Code`]), with what happened and how to fix it.

use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::sync::Arc;

use giong::companion::KeptRefusal;
pub use giong::error::Code;

/// An error from a durable workflow.
#[derive(Clone)]
pub struct Error {
    code: Code,
    message: Arc<str>,
    fix: &'static str,
    /// The refusal of a capability grant that this comes from, for
    /// [`giong::grant::is_refusal`].
    refusal: KeptRefusal,
}

impl Error {
    pub(crate) fn new(code: Code, message: impl fmt::Display, fix: &'static str) -> Self {
        Error {
            code,
            message: message.to_string().into(),
            fix,
            refusal: KeptRefusal::NONE,
        }
    }

    pub(crate) fn journal(e: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        let e = e.into();
        let failed = Error::new(
            Code::DurableJournal,
            format!("the journal could not be written or read: {e}"),
            "check that the journal's database is reachable and was migrated, or that its file \
             can be written, and that the disk has space. The engine goes on with the workflows \
             it runs once the journal answers again; what was asked for from outside may or may \
             not have been recorded, so ask again with the same id.",
        );
        failed.by(e)
    }

    /// The same error, which came of `e`.
    fn by(mut self, e: Box<dyn StdError + Send + Sync>) -> Self {
        self.refusal = KeptRefusal::of(e);
        self
    }

    /// The error for a journal's file that is not opened at all.
    pub(crate) fn opening(e: io::Error) -> Self {
        let refusal = e.get_ref().and_then(|e| e.downcast_ref());
        let refusal = refusal.filter(|_| giong::grant::is_refusal(&e));
        match refusal.map(giong::error::Error::message) {
            Some(why) => Error::new(
                Code::GrantDenied,
                why,
                "open the journal outside the grant, or give the grant the directory the file is \
                 in: .files(directory, Access::ReadWrite). What the journal writes later is \
                 judged by the grants it was opened under.",
            )
            .by(e.into()),
            None => Error::journal(e),
        }
    }

    pub(crate) fn config(what: impl fmt::Display) -> Self {
        Error::new(
            Code::DurableConfig,
            what,
            "names and ids are part of a database key: a name is not empty and has no '/', an \
             id is not empty, neither has a NUL byte, and they have at most 511 bytes \
             together; a message's topic has at most 512. Register each name once.",
        )
    }

    /// The journal already holds a start for the key.
    pub(crate) fn already_started(key: &str) -> Self {
        Error::new(
            Code::DurableAlreadyStarted,
            format!("workflow {key} was already started, with another input"),
            "a workflow id names one piece of work: starting it again with the same input is \
             answered by the first start, and other work needs an id of its own.",
        )
    }

    /// The journal already holds a record at that place.
    pub(crate) fn conflict(key: &str, seq: u32) -> Self {
        Error::new(
            Code::DurableConflict,
            format!(
                "another execution of workflow {key} recorded its step {seq} first, or has the \
                 workflow now"
            ),
            "nothing to do: this execution stops, and the workflow goes on from the journal \
             with its owner. If it happens often, workers lose their lease while they still \
             run: give the engine a longer lease.",
        )
    }

    pub(crate) fn diverged(key: &str, what: impl fmt::Display) -> Self {
        Error::new(
            Code::DurableDivergence,
            format!("workflow {key} {what}"),
            "the workflow's code took a different path than when it was recorded: make the \
             choice of steps depend only on the input and on step values, and use Run::version \
             where the code changed. An older release cannot go on with what a newer one \
             recorded: finish the deploy. It is tried again when the process starts next.",
        )
    }

    /// A step was dropped before it ended.
    pub(crate) fn dropped(key: &str, seq: u32, name: &str) -> Self {
        Error::new(
            Code::DurableDivergence,
            format!("workflow {key} dropped its step {seq} {name:?} before the step ended"),
            "await each step where it is made, not in a select or under a timeout: nobody can \
             say whether a dropped step happened. Limit the time inside the step's body, and \
             use the timeouts of Run::recv and Run::join. The workflow is tried again when the \
             process starts next.",
        )
    }

    /// The input for workflow `key` is of another type than its code takes,
    /// which `e` says.
    pub(crate) fn wrong_input(key: &str, e: &Error) -> Self {
        Error::new(
            Code::DurableDecode,
            format!("the input given for workflow {key} is {}", e.message),
            "nothing was started. Give it a value of the type that the workflow's function \
             takes: a number needs its suffix, `&1042i64` for an i64.",
        )
    }

    /// The same error with whose value it is before it, if a value is what
    /// it is about.
    pub(crate) fn of(mut self, whose: impl fmt::Display) -> Self {
        if self.code == Code::DurableDecode {
            self.message = format!("{whose} {}", self.message).into();
        }
        self
    }

    pub(crate) fn step_failed(key: &str, seq: u32, name: &str, message: &str) -> Self {
        Error::new(
            Code::DurableStep,
            format!("step {seq} {name:?} of workflow {key} failed: {message}"),
            "the failure is recorded: the workflow decides what to do about it. For more \
             attempts, run the step with Run::step_with.",
        )
    }

    pub(crate) fn workflow_failed(key: &str, message: &str) -> Self {
        Error::new(
            Code::DurableWorkflowFailed,
            format!("workflow {key} failed: {message}"),
            "the workflow has finished, and its id stands for this outcome until it is \
             forgotten; to do the work again, start it with another id.",
        )
    }

    pub(crate) fn panicked(key: &str, message: &str) -> Self {
        Error::new(
            Code::DurablePanicked,
            format!("workflow {key} panicked: {message}"),
            "nothing was recorded for the step that panicked. Fix the code: the workflow is \
             tried again when the process starts next.",
        )
    }

    pub(crate) fn not_running(key: &str) -> Self {
        Error::new(
            Code::DurableNotRunning,
            format!("workflow {key} is not running: it was never started, or has finished"),
            "send messages after the start is acknowledged and before the workflow ends; a \
             message for a finished workflow would never be read.",
        )
    }

    pub(crate) fn unknown(name: &str) -> Self {
        Error::new(
            Code::DurableUnknownWorkflow,
            format!("no workflow is registered as {name:?}"),
            "register it with Builder::workflow before Builder::open, in every process that \
             starts it.",
        )
    }

    pub(crate) fn closed() -> Self {
        Error::new(
            Code::DurableClosed,
            "the durable engine was shut down",
            "start and call workflows before Durable::shutdown; the unfinished ones go on in \
             the other processes that share the journal, or when this one starts next.",
        )
    }

    /// The workflow finished, and its outcome was deleted, while a call
    /// waited for it.
    pub(crate) fn forgotten(key: &str) -> Self {
        Error::new(
            Code::DurableNotRunning,
            format!("workflow {key} finished and was forgotten before a call read its output"),
            "keep finished workflows for longer than a call may wait: give Durable::forget, or \
             Builder::forget_after, a longer time.",
        )
    }

    /// What the journal keeps of the error of a stuck workflow.
    pub(crate) fn stored(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }

    /// The error that another worker [`stored`](Self::stored).
    pub(crate) fn stuck_elsewhere(text: &str) -> Self {
        let codes = [
            Code::DurableDivergence,
            Code::DurableDecode,
            Code::DurableUnknownWorkflow,
            Code::DurablePanicked,
        ];
        let of = |code: &Code| text.strip_prefix(&format!("{code}: "));
        let known = codes.iter().find_map(|c| of(c).map(|text| (*c, text)));
        let (code, message) = known.unwrap_or((Code::DurablePanicked, text));
        Error::new(
            code,
            message,
            "another worker has this workflow and cannot go on with it: fix what the message \
             says. It is tried again when that worker's process starts next, or when another \
             one takes it over.",
        )
    }

    /// The error's code.
    pub fn code(&self) -> Code {
        self.code
    }

    /// What happened.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// How to fix it.
    pub fn fix(&self) -> &str {
        self.fix
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}. Fix: {} See {}",
            self.code,
            self.message,
            self.fix,
            self.code.url()
        )
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.refusal.source()
    }
}

impl From<Error> for io::Error {
    /// Carries the error inside an [`io::Error`], where
    /// [`giong::error::code`] finds its code again.
    fn from(e: Error) -> Self {
        let code = e.code;
        io::Error::new(code.kind(), giong::error::Error::wrap(code, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Part of the API, whatever an error holds.
    #[test]
    fn an_error_goes_anywhere() {
        use std::panic::{RefUnwindSafe, UnwindSafe};
        fn is<T: Clone + Send + Sync + Unpin + UnwindSafe + RefUnwindSafe>() {}
        is::<Error>();
    }

    /// Without giong's `unstable-grants` nothing is refused, and an error is
    /// no larger for it.
    #[test]
    fn an_error_has_room_for_a_refusal_only_where_there_are_grants() {
        type Rest = (Code, Arc<str>, &'static str);
        let refusal = size_of::<KeptRefusal>();
        assert_eq!(size_of::<Error>(), size_of::<Rest>() + refusal);
    }
}
