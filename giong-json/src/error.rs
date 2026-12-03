//! The errors this crate raises, each with a `GIONG-E43xx` code.

use std::borrow::Cow;
use std::fmt;

/// What was wrong with the JSON.
///
/// Every kind has a code (`GIONG-E4301` and up) and a page under
/// `docs/errors/` that says what causes it and how to fix it. Match on the
/// kind, never on the message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// `GIONG-E4301`: a character that cannot be there: a missing comma,
    /// colon or quote, a trailing comma, a single-quoted string, a comment,
    /// or a word other than `true`, `false` and `null`.
    Syntax,
    /// `GIONG-E4302`: the text ends before the value does.
    Truncated,
    /// `GIONG-E4303`: a string holds a control character, an unknown
    /// escape, a lone UTF-16 surrogate or bytes that are not UTF-8.
    String,
    /// `GIONG-E4304`: a number is not written the way JSON writes them:
    /// a leading zero or `+`, no digit after `.` or `e`, `NaN`, `Infinity`.
    Number,
    /// `GIONG-E4305`: arrays and objects nest deeper than the limit.
    TooDeep,
    /// `GIONG-E4306`: an object has the same key twice.
    DuplicateKey,
    /// `GIONG-E4307`: the text is longer than the limit.
    TooLarge,
    /// `GIONG-E4308`: something other than white space follows the value.
    TrailingData,
    /// `GIONG-E4309`: the JSON is valid but does not fit the Rust type it is
    /// read into (feature `serde`): a string where a number belongs, a
    /// missing field, a number out of the type's range.
    Mismatch,
    /// `GIONG-E4310`: a Rust value cannot be written as JSON (feature
    /// `serde`): a NaN or infinite float, a map key that is not a string or
    /// a number, or an error raised by the value's own `Serialize`.
    Unwritable,
}

impl ErrorKind {
    /// Every kind, in the order of their codes.
    pub const ALL: &'static [ErrorKind] = &[
        ErrorKind::Syntax,
        ErrorKind::Truncated,
        ErrorKind::String,
        ErrorKind::Number,
        ErrorKind::TooDeep,
        ErrorKind::DuplicateKey,
        ErrorKind::TooLarge,
        ErrorKind::TrailingData,
        ErrorKind::Mismatch,
        ErrorKind::Unwritable,
    ];

    /// The number in the kind's code: 4301 for `GIONG-E4301`.
    pub fn number(self) -> u16 {
        match self {
            ErrorKind::Syntax => 4301,
            ErrorKind::Truncated => 4302,
            ErrorKind::String => 4303,
            ErrorKind::Number => 4304,
            ErrorKind::TooDeep => 4305,
            ErrorKind::DuplicateKey => 4306,
            ErrorKind::TooLarge => 4307,
            ErrorKind::TrailingData => 4308,
            ErrorKind::Mismatch => 4309,
            ErrorKind::Unwritable => 4310,
        }
    }

    /// What went wrong, in a few words: the title of the kind's page.
    pub fn summary(self) -> &'static str {
        match self {
            ErrorKind::Syntax => "the text is not valid JSON",
            ErrorKind::Truncated => "the JSON ends early",
            ErrorKind::String => "a JSON string is not valid",
            ErrorKind::Number => "a JSON number is not valid",
            ErrorKind::TooDeep => "the JSON nests deeper than the limit",
            ErrorKind::DuplicateKey => "a JSON object has the same key twice",
            ErrorKind::TooLarge => "the JSON is longer than the limit",
            ErrorKind::TrailingData => "text follows the JSON value",
            ErrorKind::Mismatch => "the JSON does not fit the Rust type",
            ErrorKind::Unwritable => "the value cannot be written as JSON",
        }
    }

    fn fix(self) -> &'static str {
        match self {
            ErrorKind::Syntax => {
                "send JSON as RFC 8259 defines it: double-quoted strings and keys, commas between \
                 items and none after the last, no comments"
            }
            ErrorKind::Truncated => {
                "send the whole document; if it was cut in transit, fetch it again"
            }
            ErrorKind::String => {
                "encode text as UTF-8, write control characters as escapes (\\n, \\u0001), and \
                 pair every UTF-16 surrogate escape"
            }
            ErrorKind::Number => {
                "write numbers as JSON does: -12, 0.5, 1e9; no leading zeros, no +, no NaN or \
                 Infinity (send those as strings or null)"
            }
            ErrorKind::TooDeep => {
                "flatten the document, or raise the limit with Options::max_depth if the depth is \
                 expected"
            }
            ErrorKind::DuplicateKey => {
                "send each key once; the meaning of a repeated key differs between parsers, so it \
                 is refused"
            }
            ErrorKind::TooLarge => {
                "send less, or raise the limit with Options::max_bytes if the size is expected"
            }
            ErrorKind::TrailingData => {
                "send exactly one value; for several, put them in an array or send one per line"
            }
            ErrorKind::Mismatch => {
                "send the fields and types the receiving type declares, or change the type (an \
                 Option for a field that may be missing or null, a wider integer, a String)"
            }
            ErrorKind::Unwritable => {
                "write NaN and the infinities as null or as strings (an Option, or a custom \
                 Serialize), and use strings or integers as map keys"
            }
        }
    }
}

/// Why text could not be read as JSON, or a value written as JSON: the
/// kind, what exactly, and where in the text.
///
/// One pointer wide, so that a `Result` carrying it costs little where no
/// error happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(Box<Inner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Inner {
    kind: ErrorKind,
    detail: Cow<'static, str>,
    offset: usize,
    line: usize,
    column: usize,
}

impl Error {
    /// An error at `offset` in `input`, its line and column worked out.
    #[cold]
    #[inline(never)]
    pub(crate) fn at(
        kind: ErrorKind,
        detail: impl Into<Cow<'static, str>>,
        input: &[u8],
        offset: usize,
    ) -> Error {
        let offset = offset.min(input.len());
        let before = &input[..offset];
        let line = 1 + before.iter().filter(|&&b| b == b'\n').count();
        let start = before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        // Columns count characters, not bytes.
        let column = 1 + before[start..]
            .iter()
            .filter(|&&b| b & 0xc0 != 0x80)
            .count();
        Error(Box::new(Inner {
            kind,
            detail: detail.into(),
            offset,
            line,
            column,
        }))
    }

    /// An error with no place yet: one raised by a `Deserialize` impl,
    /// placed where reading stopped by [`Error::place`]; or one from
    /// writing, which has no place.
    #[cfg(feature = "serde")]
    #[cold]
    pub(crate) fn unplaced(kind: ErrorKind, detail: impl Into<Cow<'static, str>>) -> Error {
        Error(Box::new(Inner {
            kind,
            detail: detail.into(),
            offset: usize::MAX,
            line: 0,
            column: 0,
        }))
    }

    /// The error placed at `offset` in `input`, unless it has a place.
    #[cfg(feature = "serde")]
    #[cold]
    pub(crate) fn place(self, input: &[u8], offset: usize) -> Error {
        if self.0.offset != usize::MAX {
            return self;
        }
        let Inner { kind, detail, .. } = *self.0;
        Error::at(kind, detail, input, offset)
    }

    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// The code, such as `"GIONG-E4301"`.
    pub fn code(&self) -> String {
        format!("GIONG-E{:04}", self.0.kind.number())
    }

    /// What exactly, such as "expected `,` or `]` after an array item".
    pub fn detail(&self) -> &str {
        &self.0.detail
    }

    /// The byte offset in the input where it was found; 0 for an error
    /// from writing, which has no input.
    pub fn offset(&self) -> usize {
        if self.0.offset == usize::MAX {
            0
        } else {
            self.0.offset
        }
    }

    /// The line where it was found, from 1; 0 for an error from writing.
    pub fn line(&self) -> usize {
        self.0.line
    }

    /// The column where it was found, from 1, in characters; 0 for an
    /// error from writing.
    pub fn column(&self) -> usize {
        self.0.column
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let e = &self.0;
        let n = e.kind.number();
        write!(f, "GIONG-E{n:04}: {}: {}", e.kind.summary(), e.detail)?;
        if e.line != 0 {
            write!(
                f,
                " (line {}, column {}, byte {})",
                e.line, e.column, e.offset
            )?;
        }
        write!(
            f,
            ". Fix: {}. See https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
            e.kind.fix()
        )
    }
}

impl std::error::Error for Error {}

impl From<Error> for std::io::Error {
    fn from(err: Error) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, err)
    }
}
