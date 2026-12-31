//! The state directory: the account's key, the certificates, what is known
//! about renewing them, and the answers to checks in progress. Every
//! process of the machine that serves the same names shares it, and one of
//! them at a time talks to the authority (the lock).
//!
//! Everything here blocks; it runs on the blocking lane, except the answer
//! to a check another process ordered.
//!
//! Under capability grants the directory is judged by those of the code that
//! started the client, whoever asks (a handshake is some connection's): what
//! is written, by [`EntryAt`], and what is read, by [`read`].

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong::companion::{Create, EntryAt, Opening};
use giong_json::{json, Value};
use giong_tls::sibling::acme::sha256;

/// The files of one state directory.
#[derive(Clone)]
pub(super) struct Store {
    dir: PathBuf,
    grants: giong::companion::MadeUnder,
}

/// Held by the process that talks to the authority; released when dropped,
/// and by the system when the process dies.
#[derive(Debug)]
pub(super) struct Lock {
    _file: File,
}

/// What is known about renewing a certificate.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Renewal {
    /// Which certificate the times below are about (see [`fingerprint`]).
    pub certificate: String,
    /// When to renew it.
    pub renew_at: Option<SystemTime>,
    /// The authority's window that `renew_at` was drawn from.
    pub window: Option<(SystemTime, SystemTime)>,
    /// When to ask the authority for its window again.
    pub check_at: Option<SystemTime>,
    /// Failures in a row.
    pub failures: u32,
    /// Certificates in a row that were ordered soon after the one before.
    pub hasty: u32,
    /// When a certificate was last ordered.
    pub last_attempt: Option<SystemTime>,
    /// No order before this time.
    pub next_attempt: Option<SystemTime>,
    /// The error of the last failure.
    pub last_error: Option<String>,
}

/// An order whose certificate may exist already: kept so that a process
/// that dies between asking for it and saving it does not cost another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pending {
    /// The order's URL.
    pub url: String,
    /// The new certificate's private key.
    pub key_pem: String,
    /// The certificate the order replaces.
    pub replaces: String,
}

/// A short name for a file's content or a certificate's names.
pub(super) fn fingerprint(content: &[u8]) -> String {
    let digest = sha256(content);
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn time(value: &Value) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_secs(value.as_u64()?))
}

/// The file's content, or `None` if there is no such file.
fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match giong::companion::read_granted(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(path, "read", e)),
    }
}

/// That `path` cannot be `done`, because of `e`: a refusal by a capability
/// grant says so itself.
fn failed(path: &Path, done: &str, e: io::Error) -> io::Error {
    if giong::grant::is_refusal(&e) {
        return e;
    }
    io::Error::new(
        e.kind(),
        format!("{} cannot be {done}: {e}", path.display()),
    )
}

impl Store {
    pub(super) fn new(dir: PathBuf) -> Self {
        let grants = giong::companion::MadeUnder::new();
        Self { dir, grants }
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, kind: &str, id: &str, extension: &str) -> PathBuf {
        self.dir.join(format!("{kind}-{id}.{extension}"))
    }

    /// The lock's file, in the directory, which is created for its owner
    /// alone if it is not there.
    fn lock_file(&self) -> io::Result<EntryAt> {
        let path = self.dir.join("lock");
        let lock = EntryAt::new(&path, "open for writing");
        match &lock {
            Ok(lock) if !lock.held() => {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder.recursive(true).create(&self.dir)?;
            }
            // Beneath a granted directory, one after the other.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let create = |dir: &Path| {
                    let dir = EntryAt::new(dir, "create the directory")?;
                    match dir.make_dir(0o700) {
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                        created => created,
                    }
                };
                let mut missing = Vec::new();
                for dir in self.dir.ancestors() {
                    match create(dir) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push(dir),
                        created => {
                            created?;
                            break;
                        }
                    }
                }
                missing.into_iter().rev().try_for_each(create)?;
                return EntryAt::new(&path, "open for writing");
            }
            _ => {}
        }
        lock
    }

    /// Takes the lock; `None` while another process has it. Creates the
    /// directory again if it was lost.
    pub(super) fn try_lock(&self) -> io::Result<Option<Lock>> {
        self.grants.call(|| self.try_lock_here())
    }

    fn try_lock_here(&self) -> io::Result<Option<Lock>> {
        let lock = self.lock_file()?;
        let how = Opening {
            create: Create::IfMissing,
            mode: PRIVATE,
            alone: true,
            ..Opening::WRITE
        };
        let file = match lock.open(how) {
            Ok(file) => file,
            // ERROR_SHARING_VIOLATION
            #[cfg(windows)]
            Err(e) if e.raw_os_error() == Some(32) => return Ok(None),
            Err(e) => return Err(e),
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: `flock` on a descriptor this function owns.
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::WouldBlock => return Ok(None),
                    io::ErrorKind::Interrupted => {}
                    _ => return Err(e),
                }
            }
        }
        Ok(Some(Lock { _file: file }))
    }

    /// Writes a file whole or not at all, readable by its owner alone:
    /// another process, or this one after a crash, sees the old content or
    /// the new.
    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        let written = || {
            let entry = EntryAt::new(path, "open for writing")?;
            let mut temporary = path.as_os_str().to_owned();
            temporary.push(".new");
            let temporary = entry.beside(Path::new(&temporary));
            // One left by a crash may have another owner's mode.
            match temporary.remove() {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let mut file = temporary.open(Opening {
                create: Create::New,
                mode: PRIVATE,
                ..Opening::WRITE
            })?;
            file.write_all(content)?;
            file.sync_all()?;
            drop(file);
            temporary.rename(&entry)?;
            // The rename lasts through a power cut once the directory is
            // on the disk; Windows has no such call.
            entry.sync_dir()
        };
        self.grants
            .call(written)
            .map_err(|e| failed(path, "written", e))
    }

    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        self.grants.call(|| read(path))
    }

    fn remove(&self, path: &Path) {
        let remove = || EntryAt::new(path, "remove")?.remove();
        let _ = self.grants.call(remove);
    }

    pub(super) fn account(&self, id: &str) -> io::Result<Option<Vec<u8>>> {
        self.read(&self.path("account", id, "pem"))
    }

    pub(super) fn save_account(&self, id: &str, key_pem: &str) -> io::Result<()> {
        self.write(&self.path("account", id, "pem"), key_pem.as_bytes())
    }

    /// The certificate's private key and chain, in one PEM file so that
    /// they always belong together.
    pub(super) fn certificate(&self, id: &str) -> io::Result<Option<Vec<u8>>> {
        self.read(&self.path("cert", id, "pem"))
    }

    pub(super) fn save_certificate(&self, id: &str, pem: &[u8]) -> io::Result<()> {
        self.write(&self.path("cert", id, "pem"), pem)
    }

    /// Every certificate in the directory, for a server whose own is not
    /// there yet.
    pub(super) fn all_certificates(&self) -> Vec<Vec<u8>> {
        let list = || EntryAt::new(&self.dir.join("cert"), "list")?.names();
        let Ok(names) = self.grants.call(list) else {
            return Vec::new();
        };
        let is_ours = |name: &str| name.starts_with("cert-") && name.ends_with(".pem");
        names
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .filter(|name| is_ours(name))
            .filter_map(|name| self.read(&self.dir.join(name)).ok()?)
            .collect()
    }

    /// Nothing is known if the file is missing or damaged: a certificate is
    /// then renewed by its own dates.
    pub(super) fn renewal(&self, id: &str) -> io::Result<Renewal> {
        let content = self
            .read(&self.path("cert", id, "json"))?
            .unwrap_or_default();
        let v = giong_json::parse_bytes(&content).unwrap_or(Value::Null);
        let text = |key: &str| v[key].as_str().map(str::to_owned);
        let number = |key: &str| v[key].as_u64().unwrap_or(0).min(1000) as u32;
        Ok(Renewal {
            certificate: text("certificate").unwrap_or_default(),
            renew_at: time(&v["renew_at"]),
            window: time(&v["window"][0]).zip(time(&v["window"][1])),
            check_at: time(&v["check_at"]),
            failures: number("failures"),
            hasty: number("hasty"),
            last_attempt: time(&v["last_attempt"]),
            next_attempt: time(&v["next_attempt"]),
            last_error: text("last_error"),
        })
    }

    pub(super) fn save_renewal(&self, id: &str, names: &[String], r: &Renewal) -> io::Result<()> {
        let window = r.window.map(|(start, end)| vec![secs(start), secs(end)]);
        let v = json!({
            "names": names,
            "certificate": r.certificate,
            "renew_at": r.renew_at.map(secs),
            "window": window,
            "check_at": r.check_at.map(secs),
            "failures": r.failures,
            "hasty": r.hasty,
            "last_attempt": r.last_attempt.map(secs),
            "next_attempt": r.next_attempt.map(secs),
            "last_error": r.last_error,
        });
        let mut text = giong_json::to_string_pretty(&v);
        text.push('\n');
        self.write(&self.path("cert", id, "json"), text.as_bytes())
    }

    /// The order in progress, if a process died with one.
    pub(super) fn pending(&self, id: &str) -> io::Result<Option<Pending>> {
        let content = self
            .read(&self.path("order", id, "json"))?
            .unwrap_or_default();
        let Ok(v) = giong_json::parse_bytes(&content) else {
            return Ok(None);
        };
        let text = |key: &str| v[key].as_str().map(str::to_owned);
        Ok((|| {
            Some(Pending {
                url: text("url")?,
                key_pem: text("key")?,
                replaces: text("replaces")?,
            })
        })())
    }

    pub(super) fn save_pending(&self, id: &str, p: &Pending) -> io::Result<()> {
        let v = json!({"url": p.url, "key": p.key_pem, "replaces": p.replaces});
        self.write(&self.path("order", id, "json"), &giong_json::to_vec(&v))
    }

    pub(super) fn forget_pending(&self, id: &str) {
        self.remove(&self.path("order", id, "json"));
    }

    fn answer_path(&self, name: &str) -> PathBuf {
        self.path("challenge", &fingerprint(name.as_bytes()), "sha256")
    }

    /// The answer to the check of `name`, for whichever process of the
    /// machine the authority reaches.
    pub(super) fn save_answer(&self, name: &str, digest: &[u8; 32]) -> io::Result<()> {
        self.write(&self.answer_path(name), digest)
    }

    pub(super) fn answer(&self, name: &str) -> Option<[u8; 32]> {
        self.read(&self.answer_path(name)).ok()??.try_into().ok()
    }

    pub(super) fn forget_answer(&self, name: &str) {
        self.remove(&self.answer_path(name));
    }
}

/// The mode of a new file: readable and writable by its owner alone. (On
/// Windows it has the rights of its directory.)
const PRIVATE: u32 = 0o600;
