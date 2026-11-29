//! Errors. Every error carries a code in the range claimed for this crate,
//! `GIONG-E0700` to `GIONG-E0719`, with what happened and how to fix it.
//!
//! Prototype: the codes are not in `giong::error::Code` yet; they move there
//! if the crate is accepted.

use std::fmt;
use std::rc::Rc;

/// The codes this crate returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// The journal could not be read or written.
    Journal = 700,
    /// On replay, the workflow asked for a different step than the one it
    /// recorded at this position.
    Divergence = 701,
    /// A recorded value could not be decoded as the type the step asks for.
    Decode = 702,
    /// A transactional step's own statements failed; nothing was recorded.
    Step = 703,
    /// The workflow already finished: its journal holds its output.
    Finished = 704,
}

/// An error from a durable workflow.
#[derive(Clone)]
pub struct Error {
    code: Code,
    message: Rc<str>,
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
            Code::Journal,
            format!("the journal could not be written or read: {e}"),
            "check that the journal's database is reachable and has space; the step's effects \
             may have happened, so run the workflow again from the journal (recover) rather \
             than from the start.",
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
            "GIONG-E{:04}: {} (fix: {})",
            self.code as u16, self.message, self.fix
        )
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Error {}
