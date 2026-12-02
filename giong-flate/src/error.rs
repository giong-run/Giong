//! The errors this crate raises, each with a `GIONG-E42xx` code.

use std::fmt;

/// What went wrong while decompressing.
///
/// Every kind has a code (`GIONG-E4201` and up) and a page under
/// `docs/errors/` that says what causes it and how to fix it. Match on the
/// kind, never on the message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// `GIONG-E4201`: the deflate data is damaged: a block of the
    /// reserved type, a Huffman code that cannot be, a code not in its
    /// table, or a match that reaches back before the start of the data.
    Damaged,
    /// `GIONG-E4202`: the data ends before the compressed stream does.
    Truncated,
    /// `GIONG-E4203`: the data decompresses to more than the limit given.
    TooLarge,
    /// `GIONG-E4204`: the gzip CRC-32 or length, or the zlib Adler-32,
    /// does not match the data.
    Checksum,
    /// `GIONG-E4205`: the gzip or zlib header is not one: wrong magic
    /// bytes, a method other than deflate, reserved flags.
    Header,
    /// `GIONG-E4206`: bytes follow the end of the compressed stream.
    TrailingData,
}

impl ErrorKind {
    /// Every kind, in the order of their codes.
    pub const ALL: &'static [ErrorKind] = &[
        ErrorKind::Damaged,
        ErrorKind::Truncated,
        ErrorKind::TooLarge,
        ErrorKind::Checksum,
        ErrorKind::Header,
        ErrorKind::TrailingData,
    ];

    /// The number in the kind's code: 4201 for `GIONG-E4201`.
    pub fn number(self) -> u16 {
        match self {
            ErrorKind::Damaged => 4201,
            ErrorKind::Truncated => 4202,
            ErrorKind::TooLarge => 4203,
            ErrorKind::Checksum => 4204,
            ErrorKind::Header => 4205,
            ErrorKind::TrailingData => 4206,
        }
    }

    /// What went wrong, in a few words: the title of the kind's page.
    pub fn summary(self) -> &'static str {
        match self {
            ErrorKind::Damaged => "the compressed data is damaged",
            ErrorKind::Truncated => "the compressed data ends early",
            ErrorKind::TooLarge => "the data decompresses past the limit",
            ErrorKind::Checksum => "the checksum does not match the data",
            ErrorKind::Header => "the gzip or zlib header is not valid",
            ErrorKind::TrailingData => "bytes follow the end of the compressed data",
        }
    }

    fn fix(self) -> &'static str {
        match self {
            ErrorKind::Damaged => {
                "check that the data is deflate (or gzip, or zlib, as decoded) and arrived whole; \
                 if a peer sent it, refuse the message"
            }
            ErrorKind::Truncated => {
                "pass all of the data; if it was cut in transit, fetch it again"
            }
            ErrorKind::TooLarge => {
                "raise the limit if the size is expected; otherwise refuse the data (it may be a \
                 decompression bomb)"
            }
            ErrorKind::Checksum => "the data was changed after it was compressed: fetch it again",
            ErrorKind::Header => {
                "check the encoding: the data may be raw deflate, zlib or not compressed"
            }
            ErrorKind::TrailingData => "send or read only the compressed bytes",
        }
    }
}

/// Why data could not be decompressed: the kind, what exactly, and the
/// offset in the input where it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    detail: &'static str,
    offset: u64,
}

impl Error {
    #[cold]
    #[inline(never)]
    pub(crate) fn new(kind: ErrorKind, detail: &'static str, offset: usize) -> Error {
        Error {
            kind,
            detail,
            offset: offset as u64,
        }
    }

    pub(crate) fn shifted(mut self, by: usize) -> Error {
        self.offset += by as u64;
        self
    }

    /// What went wrong.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The code, such as `"GIONG-E4201"`.
    pub fn code(&self) -> String {
        format!("GIONG-E{:04}", self.kind.number())
    }

    /// What exactly, such as "a block has the reserved type 3".
    pub fn detail(&self) -> &'static str {
        self.detail
    }

    /// About where in the input it was found (in the bytes given to the
    /// call that failed).
    pub fn offset(&self) -> u64 {
        self.offset
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.kind.number();
        write!(
            f,
            "GIONG-E{n:04}: {}: {} (at byte {}). Fix: {}. See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
            self.kind.summary(),
            self.detail,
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
