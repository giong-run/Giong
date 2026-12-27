//! The key an engine asks for ([`Backend::api_key`](crate::Backend::api_key)
//! or [`Backend::api_key_file`](crate::Backend::api_key_file)): in the
//! configuration, or read from a file into each worker's key vault.

use std::cell::RefCell;
use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use giong_tls::sibling::VaultedSecret;

use crate::error::{Error, ErrorKind};

/// The most bytes a key file's key may have.
const MAX: usize = 494;

/// An engine's key.
#[derive(Clone)]
pub(crate) enum UpstreamKey {
    /// Given in the configuration: it is on the heap anyway.
    Inline(Arc<str>),
    /// Read from a file the gateway keeps open, by each worker into its
    /// thread's key vault on first use.
    File(Arc<KeyFile>),
}

pub(crate) struct KeyFile {
    file: File,
    /// Tells this file's keys from others' in a worker's list.
    id: u64,
}

/// What a worker holds of a key file's key.
enum Held {
    Vault(VaultedSecret),
    /// The worker's vault had no memory: kept on the heap.
    Heap(String),
    /// The file could not be read again: said once on stderr, and sent as
    /// no key (the engine answers 401).
    Missing,
}

thread_local! {
    /// This worker's keys, by [`KeyFile::id`]: a few, one per backend.
    static HELD: RefCell<Vec<(u64, Held)>> = const { RefCell::new(Vec::new()) };
}

impl UpstreamKey {
    /// The key of `path`: the file is opened and checked now, and kept
    /// open.
    pub(crate) fn open(path: &Path) -> Result<UpstreamKey, Error> {
        let bad = |why: String| {
            Error::new(
                ErrorKind::Config,
                format!("the key file {} {why}", path.display()),
            )
        };
        let file = File::open(path).map_err(|e| bad(format!("cannot be opened: {e}")))?;
        check(&file).map_err(bad)?;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Ok(UpstreamKey::File(Arc::new(KeyFile {
            file,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        })))
    }

    /// Calls `f` with the key.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        match self {
            UpstreamKey::Inline(key) => f(key),
            UpstreamKey::File(kf) => HELD.with(|held| {
                let mut held = held.borrow_mut();
                let i = match held.iter().position(|(id, _)| *id == kf.id) {
                    Some(i) => i,
                    None => {
                        held.push((kf.id, kf.read()));
                        held.len() - 1
                    }
                };
                match &held[i].1 {
                    Held::Vault(secret) => {
                        secret.with(|bytes| f(std::str::from_utf8(bytes).unwrap_or("")))
                    }
                    Held::Heap(key) => f(key),
                    Held::Missing => f(""),
                }
            }),
        }
    }
}

impl UpstreamKey {
    /// Forgets this worker's copy of a key file's key, so that the next
    /// request reads the file again: after the engine refused the key, the
    /// file may hold a new one.
    pub(crate) fn forget(&self) {
        if let UpstreamKey::File(kf) = self {
            HELD.with(|held| held.borrow_mut().retain(|(id, _)| *id != kf.id));
        }
    }
}

impl KeyFile {
    /// The key for this thread: into its vault, or on the heap when the
    /// vault has no memory.
    fn read(&self) -> Held {
        match VaultedSecret::read(&self.file) {
            // Checked again: the file may have changed since it was opened.
            Ok(secret) if secret.with(fits_a_header) => Held::Vault(secret),
            Ok(_) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "giong-gateway: an engine's key file now holds a character a header \
                     cannot carry: requests to it go without a key"
                );
                Held::Missing
            }
            Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => {
                let mut buf = [0u8; MAX + 2];
                let key = read_trimmed(&self.file, &mut buf)
                    .ok()
                    .filter(|k| fits_a_header(k))
                    .and_then(|k| std::str::from_utf8(k).ok().map(str::to_owned));
                wipe(&mut buf);
                key.map_or(Held::Missing, Held::Heap)
            }
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "giong-gateway: an engine's key file cannot be read again ({e}): requests \
                     to it go without a key"
                );
                Held::Missing
            }
        }
    }
}

impl std::fmt::Debug for UpstreamKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamKey::Inline(_) => f.write_str("UpstreamKey::Inline(..)"),
            UpstreamKey::File(_) => f.write_str("UpstreamKey::File(..)"),
        }
    }
}

/// Whether `file` holds a key a header can carry, without keeping it.
fn check(file: &File) -> Result<(), String> {
    let mut buf = [0u8; MAX + 2];
    let result = match read_trimmed(file, &mut buf) {
        Err(why) => Err(why),
        Ok(key) if fits_a_header(key) => Ok(()),
        Ok(_) => Err(
            "holds a character a header cannot carry (a space or a control \
             character inside the key, or one outside ASCII)"
                .into(),
        ),
    };
    wipe(&mut buf);
    result
}

/// Whether every byte of `key` is a visible ASCII character.
fn fits_a_header(key: &[u8]) -> bool {
    key.iter().all(|b| (0x21..0x7f).contains(b))
}

/// The file's bytes without the white space around them, read into `buf`
/// by position.
fn read_trimmed<'a>(file: &File, buf: &'a mut [u8; MAX + 2]) -> Result<&'a [u8], String> {
    let mut n = 0;
    while n < buf.len() {
        match read_at(file, &mut buf[n..], n as u64) {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) => return Err(format!("cannot be read: {e}")),
        }
    }
    if n > MAX {
        return Err(format!("is longer than {MAX} bytes"));
    }
    let text = &buf[..n];
    let start = text
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(n);
    let end = text
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    if start == end {
        return Err("is empty".into());
    }
    Ok(&buf[start..end])
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, at)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, at)
}

/// Zeroes `buf` with writes the compiler keeps.
fn wipe(buf: &mut [u8]) {
    giong_tls::sibling::wipe(buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("giong-gateway-key-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_key_file_is_read_into_each_thread() {
        let path = key_file("ok", b"sk-local-42\n");
        let key = UpstreamKey::open(&path).unwrap();
        // The file can go: the gateway reads the one it has open.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(key.with(str::to_owned), "sk-local-42");
        assert_eq!(key.with(str::to_owned), "sk-local-42");
        let other = key.clone();
        std::thread::spawn(move || assert_eq!(other.with(str::to_owned), "sk-local-42"))
            .join()
            .unwrap();
        assert_eq!(format!("{key:?}"), "UpstreamKey::File(..)");
        let inline = UpstreamKey::Inline("k".into());
        assert_eq!(inline.with(str::to_owned), "k");
        assert_eq!(format!("{inline:?}"), "UpstreamKey::Inline(..)");
    }

    #[test]
    fn bad_key_files_are_refused_by_name() {
        let long = vec![b'k'; MAX + 1];
        for (name, bytes, why) in [
            ("empty", &b"\n"[..], "is empty"),
            ("space", &b"sk one"[..], "a header cannot carry"),
            ("ctl", &b"sk\x01"[..], "a header cannot carry"),
            ("long", &long[..], "longer than 494"),
        ] {
            let e = UpstreamKey::open(&key_file(name, bytes)).unwrap_err();
            assert!(e.to_string().contains(why), "{name}: {e}");
            assert!(e.to_string().contains("GIONG-E4400"), "{name}: {e}");
        }
        let e = UpstreamKey::open(Path::new("/nonexistent/giong-key")).unwrap_err();
        assert!(e.to_string().contains("cannot be opened"), "{e}");
    }
}
