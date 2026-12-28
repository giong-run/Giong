//! Why a step or a workflow did not succeed.

use std::error::Error as StdError;
use std::fmt;

/// What a step's or a workflow's code returns when it does not succeed.
///
/// Any error converts into it with `?`. A step that returns one is tried
/// again as its [`Retry`](crate::Retry) says; when the attempts run out, or
/// at once for a [`permanent`](Failure::permanent) failure, the failure is
/// recorded and `Run::step` returns it to the workflow. A workflow that
/// returns one has finished, as failed. What a capability grant refused
/// (`GIONG-E0053`, `GIONG-E0054`) is permanent by itself.
///
/// Like `giong_web::Error`, it does not implement [`std::error::Error`]:
/// that is what lets every other error convert into it.
pub struct Failure {
    message: String,
    permanent: bool,
    source: Option<Box<dyn StdError>>,
}

/// The most bytes of a failure's text that are recorded: an error may quote
/// all it was given.
const MAX_TEXT: usize = 16 << 10;

impl Failure {
    /// A failure that says `message`.
    pub fn new(message: impl fmt::Display) -> Self {
        Failure {
            message: message.to_string(),
            permanent: false,
            source: None,
        }
    }

    /// A failure that trying again cannot fix (a declined card, an order
    /// that does not exist): the step is not tried again.
    pub fn permanent(message: impl fmt::Display) -> Self {
        Failure {
            permanent: true,
            ..Failure::new(message)
        }
    }

    /// Whether the step is not to be tried again.
    pub fn is_permanent(&self) -> bool {
        self.permanent
    }

    /// The error this failure was converted from, if it was.
    pub fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref()
    }

    /// What is recorded: the message, and those of the causes below it that
    /// it does not already contain.
    pub(crate) fn text(&self) -> String {
        let mut out = self.message.clone();
        let mut next = self.source.as_deref().and_then(StdError::source);
        while let Some(e) = next {
            let text = e.to_string();
            if !out.contains(&text) {
                out.push_str(": ");
                out.push_str(&text);
            }
            next = e.source();
        }
        if out.len() > MAX_TEXT {
            let all = out.len();
            let cut = (0..=MAX_TEXT).rev().find(|&i| out.is_char_boundary(i));
            out.truncate(cut.unwrap_or(0));
            out.push_str(&format!("... ({all} bytes in all)"));
        }
        out
    }
}

impl<E: StdError + 'static> From<E> for Failure {
    fn from(e: E) -> Self {
        // An error of this crate says how to fix it, to whoever reads it
        // last: not once for each workflow it passes through.
        let own = (&e as &dyn std::any::Any).downcast_ref::<crate::Error>();
        Failure {
            message: match own {
                Some(own) => format!("{}: {}", own.code(), own.message()),
                None => e.to_string(),
            },
            permanent: giong::grant::is_refusal(&e),
            source: Some(Box::new(e)),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error that says the first, and whose cause says the rest.
    #[derive(Debug)]
    struct Caused(&'static str, Option<Box<Caused>>);

    impl fmt::Display for Caused {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl StdError for Caused {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    #[test]
    fn a_cause_is_said_unless_the_error_said_it() {
        let reset = Caused("reset by peer", None);
        let closed = Caused("the connection is closed", Some(Box::new(reset)));
        let e = Caused("no rows: the connection is closed", Some(Box::new(closed)));
        assert_eq!(
            Failure::from(e).text(),
            "no rows: the connection is closed: reset by peer"
        );
    }

    #[test]
    fn a_text_says_every_cause_and_is_not_endless() {
        let parse = "x".parse::<u32>().unwrap_err();
        let e = std::io::Error::other(parse.clone());
        assert_eq!(Failure::from(e).text(), parse.to_string());
        for (all, kept) in [(MAX_TEXT / 2, MAX_TEXT), (MAX_TEXT, MAX_TEXT)] {
            // Two bytes each.
            let text = Failure::new("é".repeat(all)).text();
            let (long, _) = text.split_once("...").unwrap_or((&text, ""));
            assert_eq!(long.len(), kept);
            assert_eq!(text.contains("32768 bytes in all"), all == MAX_TEXT);
        }
        let odd = Failure::new(format!("a{}", "é".repeat(MAX_TEXT))).text();
        assert!(odd.starts_with("aé") && odd.len() < MAX_TEXT + 40);
    }
}
