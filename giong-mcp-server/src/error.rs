//! The error a handler returns.

use std::fmt;

use giong_json::Value;

/// Why a handler failed, and who is told.
///
/// [`Error::new`] is for the model: it reads the code and the detail, and
/// can call again with other arguments. Say what is wrong and what would
/// work.
///
/// Any other error becomes an `Error` through `?`, and is for whoever runs
/// the server: the client reads only that the call failed (`GIONG-E4502`),
/// and the cause goes to standard error as a JSON line, since it may name
/// hosts, files or queries that are nobody's business outside.
///
/// ```
/// use giong_mcp_server::{Call, Error, Output};
///
/// async fn read(_: Call<()>, _: ()) -> Result<Output, Error> {
///     let text = std::fs::read_to_string("/etc/hostname")?; // to the log
///     if text.is_empty() {
///         return Err(Error::new("no_name", "this machine has no name")); // to the model
///     }
///     Ok(Output::text(text))
/// }
/// ```
///
/// `Error` does not implement [`std::error::Error`]: that is what lets every
/// other error convert into it.
#[derive(Debug)]
pub struct Error(pub(crate) Kind);

#[derive(Debug)]
pub(crate) enum Kind {
    /// The model reads it.
    Shown { code: String, detail: String },
    /// There is no such thing.
    NotFound(String),
    /// Only the log has it.
    Hidden(String),
    /// No failure: the result that asks the client for an answer
    /// ([`Call::ask`](crate::Call::ask)).
    Asks(Question),
    /// The client cannot be asked.
    NoForms,
}

pub(crate) struct Question(pub(crate) Value);

impl fmt::Debug for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // It holds the answers so far, and a handler may log its errors.
        f.write_str("..")
    }
}

impl Error {
    /// An error the model reads as `code: detail`.
    ///
    /// `code` is a short, stable name, such as `"unknown_city"`; `detail`
    /// says what was wrong and what to do about it.
    pub fn new(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self(Kind::Shown {
            code: code.into(),
            detail: detail.into(),
        })
    }

    /// What was asked for does not exist: `what` says so to the client.
    ///
    /// For a resource it is the error MCP has for one that is not there. A
    /// tool's model reads it as `not_found: what`.
    pub fn not_found(what: impl Into<String>) -> Self {
        Self(Kind::NotFound(what.into()))
    }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(error: E) -> Self {
        let mut why = error.to_string();
        let mut next = error.source();
        while let Some(cause) = next {
            let cause_says = cause.to_string();
            // Many errors repeat their cause in their own message.
            if !why.contains(&cause_says) {
                why = format!("{why}: {cause_says}");
            }
            next = cause.source();
        }
        Self(Kind::Hidden(why))
    }
}

/// What a panic said.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let said = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    match said {
        Some(said) => format!("it panicked: {said}"),
        None => "it panicked".to_owned(),
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Shown { code, detail } => write!(f, "{code}: {detail}"),
            Kind::NotFound(what) => write!(f, "not_found: {what}"),
            Kind::Hidden(why) => f.write_str(why),
            Kind::Asks(_) => f.write_str("the user has to answer first"),
            Kind::NoForms => f.write_str("the client cannot ask its user"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_in_a_log_has_no_answers() {
        let error = Error(Kind::Asks(Question("the state".into())));
        assert_eq!(format!("{error:?}"), "Error(Asks(..))");
    }

    #[test]
    fn the_whole_chain_of_causes_once() {
        #[derive(Debug)]
        struct Outer(std::io::Error, &'static str);
        impl fmt::Display for Outer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.1)
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let disk = || std::io::Error::other("disk on fire");
        for (says, all) in [
            ("no report", "no report: disk on fire"),
            ("no report (disk on fire)", "no report (disk on fire)"),
        ] {
            let error = Error::from(Outer(disk(), says));
            assert_eq!(error.0.to_string(), all);
        }
    }
}
