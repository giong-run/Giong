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
        }
    }
}

/// Why text could not be read as JSON: the kind, what exactly, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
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
        Error {
            kind,
            detail: detail.into(),
            offset,
            line,
            column,
        }
    }

    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The code, such as `"GIONG-E4301"`.
    pub fn code(&self) -> String {
        format!("GIONG-E{:04}", self.kind.number())
    }

    /// What exactly, such as "expected `,` or `]` after an array item".
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The byte offset in the input where it was found.
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// The line where it was found, from 1.
    pub fn line(&self) -> usize {
        self.line
    }

    /// The column where it was found, from 1, in characters.
    pub fn column(&self) -> usize {
        self.column
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.kind.number();
        write!(
            f,
            "GIONG-E{n:04}: {}: {} (line {}, column {}, byte {}). Fix: {}. See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
            self.kind.summary(),
            self.detail,
            self.line,
            self.column,
            self.offset,
            self.kind.fix()
        )
    }
}

impl std::error::Error for Error {}

impl From<Error> for std::io::Error {
    fn from(err: Error) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, err)
    }
}
