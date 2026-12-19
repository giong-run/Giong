//! A short secret read from a file into the calling thread's key vault, for
//! giong's other crates (giong-gateway's upstream API keys): see
//! [`crate::sibling::VaultedSecret`].

use std::fs::File;
use std::io;

use crate::pq::wipe;
use crate::vault::{scrub_stack, use_vault, Gate, Slot};

/// The most bytes a vaulted secret holds.
pub(crate) const MAX: usize = 494;

/// A secret's bytes and their number, as kept in a vault slot of 512 bytes.
#[repr(C, align(16))]
struct Bytes {
    len: usize,
    bytes: [u8; MAX + 2],
}

/// A secret of at most 494 bytes in a slot of the calling thread's key
/// vault: out of the kernel's direct map where `memfd_secret` is allowed,
/// behind the thread's memory protection key where the CPU has PKU. Not
/// `Send`: the slot is in its thread's arena.
pub struct VaultedSecret {
    slot: Slot<Bytes>,
}

impl VaultedSecret {
    /// Reads the whole of `file`, from its start, into a slot of this
    /// thread's vault, without the white space around it (a trailing
    /// newline). Reads by position (`pread`), so the file can be shared by
    /// threads and read after a sandbox forbids opening files.
    ///
    /// # Errors
    ///
    /// `InvalidData` when the file is empty or longer than 494 bytes;
    /// `OutOfMemory` when the thread's vault has no memory (no arena could
    /// be made); the read's own error otherwise.
    pub fn read(file: &File) -> io::Result<VaultedSecret> {
        let secret = Self::read_inner(file);
        scrub_stack();
        secret
    }

    #[inline(never)]
    fn read_inner(file: &File) -> io::Result<VaultedSecret> {
        let mut value = Bytes {
            len: 0,
            bytes: [0; MAX + 2],
        };
        let read = read_whole(file, &mut value.bytes);
        let result = match read {
            Ok(n) if n > MAX => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("is longer than {MAX} bytes"),
            )),
            Ok(n) => {
                let text = &value.bytes[..n];
                let start = text
                    .iter()
                    .position(|b| !b.is_ascii_whitespace())
                    .unwrap_or(n);
                let end = text
                    .iter()
                    .rposition(|b| !b.is_ascii_whitespace())
                    .map_or(start, |e| e + 1);
                if start == end {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "is empty"))
                } else {
                    value.bytes.copy_within(start..end, 0);
                    wipe(&mut value.bytes[end - start..]);
                    value.len = end - start;
                    Ok(())
                }
            }
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            wipe(&mut value.bytes);
            return Err(e);
        }
        if !use_vault() {
            wipe(&mut value.bytes);
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "this thread has no key vault",
            ));
        }
        let gate = Gate::open(true);
        match Slot::new(&gate, value) {
            Ok(slot) => Ok(VaultedSecret { slot }),
            Err(mut value) => {
                wipe(&mut value.bytes);
                Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "no memory could be mapped for the key vault",
                ))
            }
        }
    }

    /// Calls `f` with the secret's bytes, the vault open on this thread
    /// for the time of the call only.
    pub fn with<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let gate = Gate::open(true);
        let v = self.slot.get(&gate);
        f(&v.bytes[..v.len])
    }
}

impl std::fmt::Debug for VaultedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultedSecret(..)")
    }
}

/// Reads `file` from its start into `buf` until the end or `buf` is full,
/// by position. Returns the bytes read: `buf.len()` means there may be
/// more.
fn read_whole(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let got = read_at(file, &mut buf[n..], n as u64)?;
        if got == 0 {
            break;
        }
        n += got;
    }
    Ok(n)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, at)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file_with(name: &str, bytes: &[u8]) -> File {
        let dir =
            std::env::temp_dir().join(format!("giong-tls-vaulted-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        let f = File::open(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        f
    }

    #[test]
    fn a_secret_is_read_whole_without_its_newline() {
        let f = file_with("ok", b"  sk-upstream-123\n");
        let s = VaultedSecret::read(&f).unwrap();
        s.with(|b| assert_eq!(b, b"sk-upstream-123"));
        // Read again, by position: the same.
        let again = VaultedSecret::read(&f).unwrap();
        again.with(|b| assert_eq!(b, b"sk-upstream-123"));
        assert_eq!(format!("{s:?}"), "VaultedSecret(..)");
    }

    #[test]
    fn empty_and_long_files_are_refused() {
        let e = VaultedSecret::read(&file_with("empty", b" \n")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("empty"), "{e}");
        let long = vec![b'k'; MAX + 1];
        let e = VaultedSecret::read(&file_with("long", &long)).unwrap_err();
        assert!(e.to_string().contains("longer than 494"), "{e}");
        let fits = vec![b'k'; MAX];
        let s = VaultedSecret::read(&file_with("fits", &fits)).unwrap();
        s.with(|b| assert_eq!(b.len(), MAX));
    }
}
