//! # giong-flate
//!
//! deflate (RFC 1951), zlib (RFC 1950) and gzip (RFC 1952) for giong:
//! compression and decompression in safe Rust, with no dependencies (the
//! checksums' vector code and the call into the decoder's BMI2 copy, both
//! chosen at run time on x86-64, are the exceptions).
//!
//! - [`inflate`], [`deflate`]: a whole raw deflate stream at once.
//! - [`Inflate`], [`Deflate`]: in steps, the input and the output in
//!   pieces of any size, one reusable state per stream.
//! - [`gzip`] and [`zlib`]: the same with their headers and checksums.
//! - [`Crc32`], [`Adler32`]: the checksums on their own.
//!
//! Every way to decompress takes a limit on the output, so a small input
//! that expands to gigabytes (a decompression bomb) is refused with
//! [`ErrorKind::TooLarge`] instead of filling memory. Errors carry a code
//! (`GIONG-E4201` and up), what exactly is wrong and where.
//!
//! ```
//! let body = b"{\"items\": [1, 2, 3], \"items2\": [1, 2, 3]}".repeat(20);
//! let gz = giong_flate::gzip::compress(&body, 6);
//! assert!(gz.len() < body.len() / 5);
//! assert_eq!(giong_flate::gzip::decompress(&gz, 1 << 20).unwrap(), body);
//! ```
//!
//! Levels are zlib's: 0 stores, 1 is the fastest, 6 the usual balance, 9
//! the smallest.

// Only the checksums' vector copies (`checksum/simd.rs`) and the call into
// the decoder's fast loop compiled for BMI2 (`Inflate::fast`) use `unsafe`.
#![deny(unsafe_code)]
#![warn(missing_docs)]

mod checksum;
mod deflate;
mod error;
pub mod gzip;
mod inflate;
pub mod zlib;

pub use checksum::{crc32, Adler32, Crc32};
pub use deflate::{deflate, deflate_into, Deflate};
pub use error::{Error, ErrorKind};
pub use inflate::{inflate, Inflate, Step};

/// Entry points for the fuzz targets in `giong-flate/fuzz`, built only for
/// them (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the
/// API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
