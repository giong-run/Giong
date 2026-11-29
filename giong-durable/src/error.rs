//! Errors. Every error carries one of giong's codes in the range claimed
//! for this crate, `GIONG-E0700` to `GIONG-E0719` (the `Durable*` variants of
//! [`giong::error::Code`]), with what happened and how to fix it.

use std::fmt;
use std::io;
use std::sync::Arc;

pub use giong::error::Code;

/// An error from a durable workflow.
#[derive(Clone)]
pub struct Error {
    code: Code,
    message: Arc<str>,
    fix: &'static str,
}

impl Error {
    pub(crate) fn new(code: Code, message: impl fmt::Display, fix: &'static str) -> Self {
        Error {
            code,
            message: message.to_string().into(),
            fix,
        }
    }

    pub(crate) fn journal(e: impl fmt::Display) -> Self {
        Error::new(
            Code::DurableJournal,
            format!("the journal could not be written or read: {e}"),
            "check that the journal's database is reachable and has space; the step's effects \
             may have happened, so run the workflow again from the journal (recover) rather \
             than from the start.",
        )
    }

    /// The error for an entry the journal already held.
    pub(crate) fn duplicate(e: &crate::Entry) -> Self {
        if e.kind == crate::Kind::Start {
            Error::new(
                Code::DurableAlreadyStarted,
                format!("workflow {} was already started", e.workflow),
                "workflow ids are unique: pick a new id, or, to continue the workflow that \
                 has it, run it from Durable::recover.",
            )
        } else {
            Error::new(
                Code::DurableConflict,
                format!(
                    "another execution of workflow {} recorded its step {} first",
                    e.workflow, e.seq
                ),
                "the same workflow runs twice at once (recovered by two processes, or \
                 started twice): stop this execution; the other one owns the workflow.",
            )
        }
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

impl std::error::Error for Error {}

impl From<Error> for io::Error {
    /// Carries the error inside an [`io::Error`], where
    /// [`giong::error::code`] finds its code again.
    fn from(e: Error) -> Self {
        let code = e.code;
        io::Error::new(code.kind(), giong::error::Error::wrap(code, e))
    }
}
