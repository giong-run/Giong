//! TLS certificates that get and renew themselves, from Let's Encrypt or
//! any other certificate authority that speaks ACME (RFC 8555). Needs the
//! `acme` feature.
//!
//! ```no_run
//! use giong::net::TcpListener;
//! use giong_http::acme::{Acme, LETS_ENCRYPT};
//! use giong_http::{Request, Response, Server};
//! use giong_tls::TlsAcceptor;
//!
//! fn main() -> std::io::Result<()> {
//!     let runtime = giong::Builder::new().shutdown_on_signals(true).build()?;
//!     let renewer = Acme::new(LETS_ENCRYPT, "/var/lib/my-service/acme")
//!         .certificate(&["example.com", "www.example.com"])
//!         .agree_to_terms()
//!         .start(&runtime.handle())?;
//!     let acceptor = TlsAcceptor::with_certificates(renewer.certificates())?;
//!     runtime.run(move |_worker| {
//!         let acceptor = acceptor.clone();
//!         async move {
//!             let listener = TcpListener::bind("0.0.0.0:443").expect("bind");
//!             let hello = |_: Request| async { Response::text("hello") };
//!             Server::new().serve_tls(listener, acceptor, hello).await;
//!         }
//!     })
//! }
//! ```
//!
//! ## What it needs
//!
//! * **Port 443.** The authority checks each name by connecting to it on
//!   port 443 and asking for the protocol `acme-tls/1` (the TLS-ALPN-01
//!   challenge). The acceptor answers by itself, beside ordinary clients;
//!   nothing listens on port 80. A proxy or CDN that ends TLS in front of
//!   the server gets the check instead, and it fails.
//! * **A state directory that lasts** (on a container: a volume). It holds
//!   the account's key and the certificates with their private keys, in
//!   files only their owner can read. Without it every start would order
//!   new certificates, and authorities limit those: Let's Encrypt issues
//!   five for the same names in a week. A service that calls
//!   `giong::sandbox::seal` needs `FileAccess::ReadWrite` there: sealed
//!   without it, no certificate can be ordered or renewed.
//!
//! Processes that serve the same names on one machine share the directory:
//! one of them renews, the others pick the certificate up within a minute,
//! and any of them answers the authority's check.
//!
//! ## What it does
//!
//! * The first certificate is ordered at the first start. Until it is
//!   there, TLS clients are refused (`GIONG-E2044`); see
//!   [`Renewer::ready`]. Later starts use the one in the directory.
//! * A certificate is renewed when the authority says (ACME Renewal
//!   Information, RFC 9773, asked at least twice a day): at a random moment
//!   of the window it gives, or at once if it wants the certificate
//!   replaced early. Without such advice, with a third of its life left.
//!   Whatever the advice, with a sixth left.
//! * Each certificate has a new ECDSA P-384 key.
//! * When something fails, the certificate in use stays in use. The next
//!   attempt comes after 1, 10 and 100 minutes and then daily, or when the
//!   authority says. Each failure is a line on stderr with its code and
//!   what to do about it, and is in [`Renewer::status`].
//!
//! Not supported: wildcard names (they need changes to DNS records), and
//! certificates for HTTP/3, whose server takes its certificate once.

mod authority;
mod schedule;
mod store;

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use std::{fmt, io};

use giong::error::{Code, Error};
use giong::sync::watch;
use giong::time::sleep;
use giong::Handle;
use giong_tls::sibling::acme::{
    certificate_request, dns_name, from_base64url, read_certificate, AccountKey, Issued, Request,
};
use giong_tls::{Certificates, TlsConnector};

#[cfg(fuzzing)]
#[doc(hidden)]
pub use self::authority::check_answer;
use self::authority::{refused, Account, Advice, Failure, Session, Steps};
use self::schedule::{backoff, latest, lifetime, moment_in, next_check, without_advice, DAY, HOUR};
use self::store::{fingerprint, Pending, Renewal, Store};
use crate::client::Client;

/// Let's Encrypt. Its certificates are trusted by browsers and systems; its
/// limits are low, so try a new configuration with
/// [`LETS_ENCRYPT_STAGING`] first.
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Let's Encrypt's test authority: the same steps with far higher limits,
/// for certificates no client trusts.
pub const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

/// The names one certificate may have: Let's Encrypt's limit.
const MAX_NAMES: usize = 100;

/// How often the directory is looked at, for a certificate another process
/// renewed.
const LOOK: Duration = Duration::from_secs(60);

/// The same when there is something to do that another process may be
/// doing.
const LOOK_WHEN_DUE: Duration = Duration::from_secs(1);

/// The wait after an order that did not end: the process died with it.
const AFTER_CRASH: Duration = Duration::from_secs(10);

/// After a start, an attempt that failed longer ago than this is repeated
/// at once: what it needed may have been put right. Let's Encrypt allows
/// five failed checks of a name an hour.
const AFTER_START: Duration = Duration::from_secs(12 * 60);

/// Which certificates to get and from whom; [`start`](Self::start) gets
/// them and keeps them renewed.
#[derive(Clone)]
pub struct Acme {
    directory_url: String,
    state_dir: PathBuf,
    certificates: Vec<Vec<String>>,
    agreed: bool,
    contact: Option<String>,
    external: Option<(String, String)>,
    profile: Option<String>,
    tls: Option<TlsConnector>,
}

impl Acme {
    /// Certificates from the authority whose ACME directory is at
    /// `directory_url` ([`LETS_ENCRYPT`], or another `https` URL), kept in
    /// `state_dir`, which is created if it does not exist.
    pub fn new(directory_url: &str, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            directory_url: directory_url.to_owned(),
            state_dir: state_dir.into(),
            certificates: Vec::new(),
            agreed: false,
            contact: None,
            external: None,
            profile: None,
            tls: None,
        }
    }

    /// One certificate for the DNS names `names`. Call it again for another
    /// certificate; a client gets the one for the name it asks for.
    pub fn certificate(mut self, names: &[&str]) -> Self {
        self.certificates
            .push(names.iter().map(|n| (*n).to_owned()).collect());
        self
    }

    /// Agrees to the authority's terms of service, which it asks of every
    /// account (Let's Encrypt's: <https://letsencrypt.org/repository/>).
    /// [`start`](Self::start) fails without it.
    pub fn agree_to_terms(mut self) -> Self {
        self.agreed = true;
        self
    }

    /// An email address the authority may write to about the account. It is
    /// sent when the account is opened. Let's Encrypt no longer keeps it.
    pub fn contact(mut self, email: &str) -> Self {
        self.contact = Some(email.to_owned());
        self
    }

    /// The customer account at the authority that this one belongs to
    /// (external account binding), for authorities that ask for it: the key
    /// id and the HMAC key as their site shows them (base64url).
    pub fn external_account(mut self, key_id: &str, hmac_key: &str) -> Self {
        self.external = Some((key_id.to_owned(), hmac_key.to_owned()));
        self
    }

    /// The kind of certificate to ask for, of those the authority lists;
    /// for Let's Encrypt `"classic"`, `"tlsserver"` or `"shortlived"`. Its
    /// default if not called.
    pub fn profile(mut self, name: &str) -> Self {
        self.profile = Some(name.to_owned());
        self
    }

    /// The TLS settings for connections to the authority, for one of your
    /// own whose certificate the system does not trust.
    pub fn tls(mut self, connector: TlsConnector) -> Self {
        self.tls = Some(connector);
        self
    }

    /// Loads the certificates in the state directory, and starts a task on
    /// a worker of `runtime` that gets the missing ones and renews all of
    /// them until the runtime shuts down. It goes on when the [`Renewer`]
    /// is dropped.
    ///
    /// Reads and writes files, so call it before [`Runtime::run`] or on the
    /// blocking lane.
    ///
    /// [`Runtime::run`]: giong::Runtime::run
    ///
    /// # Errors
    ///
    /// [`Code::AcmeConfig`] (`GIONG-E2040`) if a name cannot have a
    /// certificate from ACME, the terms were not agreed to, or the state
    /// directory cannot be used. That the authority cannot be reached is no
    /// error here: it is tried again, and [`Renewer::status`] tells.
    ///
    /// Under a capability grant (`unstable-grants`), which holds for all the
    /// certificates' later work too, [`Code::GrantDenied`] if it has no rule
    /// to write in the state directory.
    pub fn start(self, runtime: &Handle) -> io::Result<Renewer> {
        let external = match &self.external {
            None => None,
            Some((id, key)) => match from_base64url(key) {
                Some(key) if !key.is_empty() => Some((id.clone(), key)),
                _ => {
                    return Err(config(
                        "the HMAC key given to Acme::external_account is not base64url",
                        "copy it from the authority's site as it stands.",
                    ))
                }
            },
        };
        let certificates = self.checked_names()?;
        if !self.agreed {
            return Err(config(
                "the authority's terms of service have not been agreed to",
                "read them, then call Acme::agree_to_terms.",
            ));
        }
        if !self.directory_url.starts_with("https://") {
            return Err(config(
                format!(
                    "the directory URL {:?} does not start with https://",
                    self.directory_url
                ),
                "use the authority's https URL; for one of your own, trust its certificate with \
                 Acme::tls.",
            ));
        }
        let store = Store::new(self.state_dir.clone());
        let in_dir = |e: io::Error| {
            if giong::grant::is_refusal(&e) {
                return e;
            }
            config(
                format!(
                    "the state directory {} cannot be used: {e}",
                    self.state_dir.display()
                ),
                "give Acme::new a directory this process can create or write, on storage that \
                 outlives it.",
            )
        };
        drop(store.try_lock().map_err(in_dir)?);

        let names: Vec<String> = certificates.iter().flatten().cloned().collect();
        let answers = Arc::new(Answers {
            store: store.clone(),
            names,
            ours: Mutex::default(),
        });
        let kept = {
            let answers = answers.clone();
            giong_tls::sibling::acme::certificates(move |name| answers.get(name))
        };
        let directory_id = fingerprint(self.directory_url.as_bytes());
        let entries: Vec<Entry> = certificates
            .into_iter()
            .map(|names| Entry::new(&self.directory_url, self.profile.as_deref(), names))
            .collect();
        let shared = Arc::new(Shared {
            certificates: kept,
            ready: watch::channel(false).0,
            status: Mutex::default(),
        });
        let mut task = Task {
            shared: shared.clone(),
            answers,
            store,
            directory_url: self.directory_url,
            directory_id,
            profile: self.profile,
            tls: self.tls,
            account: Account {
                contact: self.contact,
                external,
            },
            entries,
            started: now(),
        };
        let found = look(&task.store, &task.ids());
        for (entry, found) in task.entries.iter_mut().zip(found) {
            entry.take(found.map_err(in_dir)?);
        }
        task.publish();
        task.tell();
        Placed::start(runtime.clone(), 0, task);
        Ok(Renewer { shared })
    }

    /// The names of each certificate in lower case, each once.
    fn checked_names(&self) -> io::Result<Vec<Vec<String>>> {
        if self.certificates.is_empty() || self.certificates.iter().any(Vec::is_empty) {
            return Err(config(
                "no name was given for a certificate",
                "call Acme::certificate with the DNS names clients connect to.",
            ));
        }
        self.certificates
            .iter()
            .map(|names| {
                let mut checked = Vec::new();
                for name in names {
                    let name = dns_name(name).ok_or_else(|| {
                        let fix = if name.starts_with("*.") {
                            "list the names one by one: a wildcard needs changes to DNS \
                             records, which this client does not make."
                        } else {
                            "give a public DNS name such as \"www.example.com\": no scheme, \
                             port or address, and other scripts in their xn-- form."
                        };
                        config(format!("{name:?} cannot have a certificate"), fix)
                    })?;
                    if !checked.contains(&name) {
                        checked.push(name);
                    }
                }
                if checked.len() > MAX_NAMES {
                    return Err(config(
                        format!("a certificate was asked for {} names", checked.len()),
                        "spread them over several certificates, of at most 100 names each.",
                    ));
                }
                Ok(checked)
            })
            .collect()
    }
}

// The HMAC key stays out of logs.
impl fmt::Debug for Acme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Acme")
            .field("directory_url", &self.directory_url)
            .field("state_dir", &self.state_dir)
            .field("certificates", &self.certificates)
            .finish_non_exhaustive()
    }
}

fn config(
    message: impl Into<std::borrow::Cow<'static, str>>,
    fix: impl Into<std::borrow::Cow<'static, str>>,
) -> io::Error {
    Error::new(Code::AcmeConfig, message, fix).into()
}

/// The certificates that [`Acme::start`] keeps renewed. Cheap to clone;
/// clones are the same. Dropping it stops nothing.
#[derive(Clone)]
pub struct Renewer {
    shared: Arc<Shared>,
}

impl Renewer {
    /// The set for [`TlsAcceptor::with_certificates`]. Renewed certificates
    /// go into it by themselves; do not add or replace any.
    ///
    /// [`TlsAcceptor::with_certificates`]: giong_tls::TlsAcceptor::with_certificates
    pub fn certificates(&self) -> &Certificates {
        &self.shared.certificates
    }

    /// Waits until every certificate is served, and saved unless saving failed:
    /// at once when the state directory had them, for ever while the authority
    /// refuses them. [`status`](Self::status) has the reason for both. The
    /// server has to accept connections meanwhile, or the authority cannot
    /// check its names.
    ///
    /// Cancel safe.
    pub async fn ready(&self) {
        let mut ready = self.shared.ready.subscribe();
        while !*ready.borrow_and_update() {
            // The sender lives in `self`.
            let _ = ready.changed().await;
        }
    }

    /// How each certificate stands, in the order of the calls to
    /// [`Acme::certificate`].
    pub fn status(&self) -> Vec<CertificateStatus> {
        lock(&self.shared.status).clone()
    }
}

impl fmt::Debug for Renewer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Renewer").field(&self.status()).finish()
    }
}

/// How one certificate stands: part of [`Renewer::status`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CertificateStatus {
    /// The names it is for.
    pub names: Vec<String>,
    /// When the one in use expires; `None` before the first is issued.
    pub expires: Option<SystemTime>,
    /// When the next one will be ordered. The authority's advice may still
    /// move it.
    pub next_attempt: SystemTime,
    /// Orders that failed since the last that did not.
    pub failures: u32,
    /// Why the last of them failed, with its `GIONG-E` code.
    pub last_error: Option<String>,
}

/// What the [`Renewer`]s and the task share.
struct Shared {
    certificates: Certificates,
    ready: watch::Sender<bool>,
    status: Mutex<Vec<CertificateStatus>>,
}

/// The time in whole seconds, as the store keeps it.
fn now() -> SystemTime {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    SystemTime::UNIX_EPOCH + Duration::from_secs(since.unwrap_or_default().as_secs())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The answers to the authority's checks in progress.
struct Answers {
    store: Store,
    names: Vec<String>,
    /// Those this process ordered; the others are in the store.
    ours: Mutex<HashMap<String, [u8; 32]>>,
}

impl Answers {
    /// Called by a handshake. Reads a file of 32 bytes only for a client
    /// that offers `acme-tls/1` for a name of ours.
    fn get(&self, name: &str) -> Option<[u8; 32]> {
        if !self.names.iter().any(|n| n == name) {
            return None;
        }
        let ours = lock(&self.ours).get(name).copied();
        ours.or_else(|| self.store.answer(name))
    }
}

/// One certificate: what is in the store about it, as last read.
struct Entry {
    names: Vec<String>,
    id: String,
    pem: Option<Vec<u8>>,
    issued: Option<Issued>,
    renewal: Renewal,
    /// Serves until the first certificate of `id` is there: one for some of
    /// the same names, ordered before the configuration changed.
    stand_in: Option<Vec<u8>>,
    /// `true` if `pem` is not in the store: it could not be written, or the
    /// file has been lost since. It is served and written again.
    unsaved: bool,
    /// Failures in a row and no order before this time, as in `renewal`,
    /// for a directory that cannot be written any more.
    failures: u32,
    not_before: Option<SystemTime>,
    /// The same for the next question about renewal.
    no_check_before: Option<SystemTime>,
}

/// What the store has about a certificate.
struct Found {
    pem: Option<Vec<u8>>,
    renewal: Renewal,
    others: Vec<Vec<u8>>,
}

fn look(store: &Store, ids: &[String]) -> Vec<io::Result<Found>> {
    ids.iter()
        .map(|id| {
            let pem = store.certificate(id)?;
            let renewal = store.renewal(id)?;
            let others = match pem {
                Some(_) => Vec::new(),
                None => store.all_certificates(),
            };
            Ok(Found {
                pem,
                renewal,
                others,
            })
        })
        .collect()
}

/// What there is to do for a certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    Order,
    Check,
    Save,
}

impl Entry {
    fn new(directory_url: &str, profile: Option<&str>, names: Vec<String>) -> Self {
        let mut sorted = names.clone();
        sorted.sort();
        let what = format!(
            "{directory_url}\n{}\n{}",
            profile.unwrap_or_default(),
            sorted.join("\n")
        );
        Self {
            names,
            id: fingerprint(what.as_bytes()),
            pem: None,
            issued: None,
            renewal: Renewal::default(),
            stand_in: None,
            unsaved: false,
            failures: 0,
            not_before: None,
            no_check_before: None,
        }
    }

    /// Takes what the store has. `true` if the certificate changed.
    fn take(&mut self, found: Found) -> bool {
        if !self.unsaved && self.pem.is_some() && found.pem == self.pem {
            if found.renewal.certificate == self.renewal.certificate {
                self.renewal = found.renewal;
            }
            return false;
        }
        // A file that holds no usable certificate counts as none.
        let issued = found.pem.as_deref().and_then(usable);
        let ours_is_better = match (&self.issued, &issued) {
            (Some(ours), Some(theirs)) => self.unsaved && ours.not_before >= theirs.not_before,
            (ours, None) => ours.is_some(),
            (None, _) => false,
        };
        if ours_is_better {
            self.unsaved = true;
            return false;
        }
        self.unsaved = false;
        if issued.is_some() {
            // Another process has succeeded where this one may have failed.
            (self.failures, self.not_before, self.no_check_before) = (0, None, None);
        }
        self.renewal = found.renewal;
        let before = (self.pem.take(), self.stand_in.take());
        self.pem = found.pem.filter(|_| issued.is_some());
        self.issued = issued;
        if self.pem.is_none() {
            self.stand_in = found
                .others
                .into_iter()
                .filter_map(|pem| Some((usable(&pem)?, pem)))
                .filter(|(issued, _)| issued.names.iter().any(|n| self.names.contains(n)))
                .max_by_key(|(issued, _)| issued.not_after)
                .map(|(_, pem)| pem);
        }
        // Times about another certificate: one was replaced by hand, or by
        // a process that died before it wrote them.
        let certificate = self.pem.as_deref().map(fingerprint).unwrap_or_default();
        if self.renewal.certificate != certificate {
            self.renewal = Renewal {
                certificate,
                last_attempt: self.renewal.last_attempt,
                ..Renewal::default()
            };
        }
        before != (self.pem.clone(), self.stand_in.clone())
    }

    fn life(&self) -> Duration {
        self.issued
            .as_ref()
            .map_or(90 * DAY, |i| lifetime(i.not_before, i.not_after))
    }

    /// When the next certificate is to be ordered.
    fn order_at(&self, started: SystemTime) -> SystemTime {
        let wanted = match &self.issued {
            None => SystemTime::UNIX_EPOCH,
            Some(i) => self
                .renewal
                .renew_at
                .unwrap_or_else(|| without_advice(i.not_before, i.not_after))
                .min(latest(i.not_before, i.not_after)),
        };
        let mut allowed = self.renewal.next_attempt;
        if let Some(last) = self.renewal.last_attempt.filter(|last| *last < started) {
            allowed = allowed.map(|at| at.min(last + AFTER_START));
        }
        [allowed, self.not_before]
            .into_iter()
            .flatten()
            .fold(wanted, SystemTime::max)
    }

    /// The next thing to do, and when.
    fn next(&self, started: SystemTime) -> (SystemTime, Due) {
        if self.unsaved {
            let at = self.not_before.unwrap_or(SystemTime::UNIX_EPOCH);
            return (at, Due::Save);
        }
        let order = (self.order_at(started), Due::Order);
        let has_advice = |i: &&Issued| i.renewal_id.is_some();
        if self.issued.as_ref().filter(has_advice).is_none() {
            return order;
        }
        let check = self.renewal.check_at.max(self.no_check_before);
        let check = check.unwrap_or(SystemTime::UNIX_EPOCH);
        if check < order.0 {
            (check, Due::Check)
        } else {
            order
        }
    }

    /// Draws the moment to renew from the authority's window, once for each
    /// window.
    fn advise(&mut self, advice: Option<Advice>, now: SystemTime) {
        let wait = advice.as_ref().and_then(|a| a.retry_after);
        self.renewal.check_at = Some(now + next_check(wait));
        if let Some(Advice { start, end, .. }) = advice {
            if self.renewal.window != Some((start, end)) {
                self.renewal.window = Some((start, end));
                self.renewal.renew_at = Some(moment_in(&(start..=end)));
            }
        }
    }

    fn status(&self, started: SystemTime) -> CertificateStatus {
        CertificateStatus {
            names: self.names.clone(),
            expires: self.issued.as_ref().map(|i| i.not_after),
            next_attempt: self.order_at(started),
            failures: self.renewal.failures,
            last_error: self.renewal.last_error.clone(),
        }
    }
}

/// What is in `pem`, a private key and its certificate, if a server can use
/// it.
fn usable(pem: &[u8]) -> Option<Issued> {
    Certificates::from_pem(pem, pem).ok()?;
    read_certificate(pem).ok()
}

/// A [`Task`] on a worker of the runtime. A worker whose main future has
/// returned ends while the others go on serving, so the task moves on when
/// this is dropped: by a worker that had ended before it came, by one that
/// ends with the task unfinished, or when [`Task::run`] saw the end coming.
/// A worker that has ended does not come back, so the way is only up.
struct Placed {
    runtime: Handle,
    worker: usize,
    task: Option<Task>,
}

impl Placed {
    fn start(runtime: Handle, worker: usize, task: Task) {
        let mut placed = Self {
            runtime: runtime.clone(),
            worker,
            task: Some(task),
        };
        drop(runtime.spawn_on(worker, move || async move {
            if let Some(task) = &mut placed.task {
                task.run().await;
            }
        }));
    }
}

impl Drop for Placed {
    fn drop(&mut self) {
        let next = self.worker + 1;
        if self.runtime.is_shutdown() || next >= self.runtime.workers() {
            return;
        }
        if let Some(task) = self.task.take() {
            Self::start(self.runtime.clone(), next, task);
        }
    }
}

/// The task that renews.
struct Task {
    shared: Arc<Shared>,
    answers: Arc<Answers>,
    store: Store,
    directory_url: String,
    directory_id: String,
    profile: Option<String>,
    tls: Option<TlsConnector>,
    account: Account,
    entries: Vec<Entry>,
    started: SystemTime,
}

/// Runs `work` on the blocking lane.
async fn blocking<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Store) -> io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    let store = store.clone();
    let done = giong::spawn_blocking(move || {
        work(&store).map_err(|e| {
            Failure::from(Error::new(
                Code::AcmeConfig,
                format!(
                    "the state directory {} cannot be used: {e}",
                    store.dir().display()
                ),
                "make it writable for this process, with room on its disk.",
            ))
        })
    });
    match done.await {
        Ok(result) => result,
        Err(e) => Err(refused(format!("work on the state directory ended: {e}"))),
    }
}

impl Task {
    fn ids(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.id.clone()).collect()
    }

    /// Hands the certificates to the acceptors.
    fn publish(&self) {
        let pems = self.entries.iter().filter_map(|e| {
            let pem = e.pem.as_deref().or(e.stand_in.as_deref())?;
            Some((pem, pem))
        });
        let pems: Vec<_> = pems.collect();
        if !pems.is_empty() {
            // Each was tried when it was read.
            let _ = self.shared.certificates.replace_pem(&pems);
        }
    }

    /// Tells the [`Renewer`]s how the certificates stand.
    fn tell(&self) {
        let status = self.entries.iter().map(|e| e.status(self.started));
        *lock(&self.shared.status) = status.collect();
        let ready = self.entries.iter().all(|e| e.pem.is_some());
        if ready && !*self.shared.ready.borrow() {
            self.shared.ready.send(true);
        }
    }

    fn client(&self) -> Client {
        let client = Client::builder()
            .redirects(0)
            .http2(false)
            .max_response_size(1024 * 1024);
        match &self.tls {
            Some(tls) => client.tls(tls.clone()),
            None => client,
        }
        .build()
    }

    /// Renews until the worker it runs on ends.
    async fn run(&mut self) {
        let client = self.client();
        // Dropped wherever it stands: the lock is released, and an order
        // whose certificate was asked for is taken up again.
        giong::until_shutdown(self.keep(&client)).await;
    }

    async fn keep(&mut self, client: &Client) -> std::convert::Infallible {
        loop {
            for i in 0..self.entries.len() {
                if self.is_due(i) {
                    self.act(i, client).await;
                }
            }
            let now = now();
            let next = self.entries.iter().map(|e| e.next(self.started).0).min();
            let next = next.and_then(|at| at.duration_since(now).ok());
            // At least a second: while another process has the lock, and
            // whatever goes wrong, this never spins.
            sleep(next.unwrap_or_default().clamp(LOOK_WHEN_DUE, LOOK)).await;
            self.reload().await;
        }
    }

    fn is_due(&self, i: usize) -> bool {
        self.entries[i].next(self.started).0 <= now()
    }

    /// Takes over what other processes wrote. What cannot be read stays as
    /// it was.
    async fn reload(&mut self) {
        let ids = self.ids();
        let Ok(found) = blocking(&self.store, move |store| Ok(look(store, &ids))).await else {
            return;
        };
        let mut changed = false;
        for (entry, found) in self.entries.iter_mut().zip(found) {
            if let Ok(found) = found {
                changed |= entry.take(found);
            }
        }
        if changed {
            self.publish();
        }
        self.tell();
    }

    /// Does what is due for a certificate, unless another process has the
    /// lock.
    async fn act(&mut self, i: usize, client: &Client) {
        let held = match blocking(&self.store, Store::try_lock).await {
            Ok(Some(held)) => held,
            Ok(None) => return,
            Err(failure) => return self.failed(i, failure).await,
        };
        // Another process may have done it just before.
        self.reload().await;
        self.forget_finished_order(i).await;
        if self.is_due(i) {
            match self.entries[i].next(self.started).1 {
                Due::Check => self.check(i, client).await,
                Due::Save => {
                    if let Err(failure) = self.save_certificate(i).await {
                        self.failed(i, failure).await;
                    }
                }
                Due::Order => match self.order(i, client).await {
                    Ok(()) => {}
                    Err(failure) => self.failed(i, failure).await,
                },
            }
            self.tell();
        }
        drop(held);
    }

    /// Removes an order whose certificate is in place already, with its copy
    /// of the key: left by a process that died before it did so itself.
    async fn forget_finished_order(&self, i: usize) {
        let entry = &self.entries[i];
        if entry.pem.is_none() || entry.unsaved {
            return;
        }
        let (id, certificate) = (entry.id.clone(), entry.renewal.certificate.clone());
        let _ = blocking(&self.store, move |store| {
            // One that replaces the certificate in use goes on.
            if store
                .pending(&id)?
                .is_some_and(|p| p.replaces != certificate)
            {
                store.forget_pending(&id);
            }
            Ok(())
        })
        .await;
    }

    async fn save(&self, i: usize) -> Result<(), Failure> {
        let entry = &self.entries[i];
        let (id, names, renewal) = (entry.id.clone(), entry.names.clone(), entry.renewal.clone());
        blocking(&self.store, move |store| {
            store.save_renewal(&id, &names, &renewal)
        })
        .await
    }

    /// Asks when the authority wants the certificate renewed.
    async fn check(&mut self, i: usize, client: &Client) {
        let id = self.entries[i].issued.as_ref();
        let id = id.and_then(|i| i.renewal_id.clone()).unwrap_or_default();
        let advice = async {
            let session = Session::open(client, &self.directory_url).await?;
            session.advice(&id).await
        }
        .await;
        let now = now();
        // Without an answer the certificate is renewed by its dates. That
        // is worth no line on stderr, and is asked again.
        let entry = &mut self.entries[i];
        match advice {
            Ok(advice) => entry.advise(advice, now),
            Err(failure) => {
                let wait = failure.retry_after.unwrap_or(HOUR);
                entry.renewal.check_at = Some(now + next_check(Some(wait)));
            }
        }
        entry.no_check_before = entry.renewal.check_at;
        // If it cannot be saved, `no_check_before` still holds.
        let _ = self.save(i).await;
    }

    /// Orders a certificate and puts it in place.
    async fn order(&mut self, i: usize, client: &Client) -> Result<(), Failure> {
        let now = now();
        let entry = &mut self.entries[i];
        // Of the certificate in use, if there is one.
        let last = entry.renewal.last_attempt.filter(|_| entry.pem.is_some());
        entry.renewal.last_attempt = Some(now);
        // In case this process dies on the way.
        entry.renewal.next_attempt = Some(now + AFTER_CRASH);
        self.save(i).await?;

        let entry = &self.entries[i];
        let (id, names) = (entry.id.clone(), entry.names.clone());
        let replaces = entry.renewal.certificate.clone();
        let renewal_id = entry.issued.as_ref().and_then(|i| i.renewal_id.clone());

        let key = self.account_key().await?;
        let mut session = Session::open(client, &self.directory_url).await?;
        session.log_in(&key, &self.account).await?;

        let pending = blocking(&self.store, {
            let id = id.clone();
            move |store| store.pending(&id)
        });
        let mut done = None;
        if let Some(pending) = pending.await?.filter(|p| p.replaces == replaces) {
            let chain = session.resume(&key, &pending.url).await?;
            done = chain.map(|chain| (pending.key_pem, chain));
        }
        let (key_pem, chain) = match done {
            Some(done) => done,
            None => {
                let request = certificate_request(&names).map_err(no_key)?;
                let steps = Order {
                    task: self,
                    id: &id,
                    replaces: &replaces,
                    request: &request,
                };
                let chain = session
                    .order(
                        &key,
                        &names,
                        self.profile.as_deref(),
                        renewal_id.as_deref(),
                        &request.csr,
                        &steps,
                    )
                    .await;
                self.forget_answers(&names).await;
                (request.key_pem, chain?)
            }
        };

        let mut pem = key_pem.into_bytes();
        pem.extend_from_slice(&chain);
        let issued = usable(&pem)
            .filter(|issued| names.iter().all(|n| issued.names.contains(n)))
            .filter(|issued| issued.not_after > now);
        if issued.is_none() {
            blocking(&self.store, move |store| {
                store.forget_pending(&id);
                Ok(())
            })
            .await?;
            return Err(refused(
                "the certificate the authority sent cannot be used: it is damaged, expired, or \
                 not for the key and the names that were asked for"
                    .into(),
            ));
        }
        // Served from here on, even if it cannot be saved.
        let entry = &mut self.entries[i];
        // An authority whose advice is always to renew at once, or whose
        // certificates are nearly over when they come, does not get an
        // order a second: each soon after the last waits longer.
        let hasty = match last {
            Some(last) if now < last + entry.life() / 10 => entry.renewal.hasty + 1,
            _ => 0,
        };
        let wait = (hasty > 0).then(|| now + backoff(hasty, entry.life(), None));
        entry.issued = issued;
        entry.renewal = Renewal {
            certificate: fingerprint(&pem),
            last_attempt: Some(now),
            next_attempt: wait,
            hasty,
            ..Renewal::default()
        };
        entry.pem = Some(pem);
        entry.stand_in = None;
        entry.unsaved = true;
        entry.not_before = None;
        entry.no_check_before = None;
        self.publish();
        self.save_certificate(i).await
    }

    /// Writes the certificate in use to the store.
    async fn save_certificate(&mut self, i: usize) -> Result<(), Failure> {
        let entry = &mut self.entries[i];
        entry.renewal.failures = 0;
        entry.renewal.last_error = None;
        let (id, names) = (entry.id.clone(), entry.names.clone());
        let (pem, renewal) = (entry.pem.clone().unwrap_or_default(), entry.renewal.clone());
        blocking(&self.store, move |store| {
            store.save_certificate(&id, &pem)?;
            store.forget_pending(&id);
            store.save_renewal(&id, &names, &renewal)
        })
        .await?;
        let entry = &mut self.entries[i];
        entry.unsaved = false;
        entry.failures = 0;
        entry.not_before = None;
        Ok(())
    }

    /// The account's key, made the first time.
    async fn account_key(&self) -> Result<AccountKey, Failure> {
        let id = self.directory_id.clone();
        blocking(&self.store, move |store| {
            if let Some(pem) = store.account(&id)? {
                // One that cannot be read is replaced: an account holds
                // nothing that a new one lacks.
                if let Ok(key) = AccountKey::from_pem(&pem) {
                    return Ok(key);
                }
            }
            let key = AccountKey::generate()?;
            store.save_account(&id, &key.to_pem())?;
            Ok(key)
        })
        .await
    }

    async fn forget_answers(&self, names: &[String]) {
        lock(&self.answers.ours).retain(|name, _| !names.contains(name));
        let names = names.to_vec();
        let _ = blocking(&self.store, move |store| {
            names.iter().for_each(|name| store.forget_answer(name));
            Ok(())
        })
        .await;
    }

    /// Notes a failed order and says so on stderr.
    async fn failed(&mut self, i: usize, failure: Failure) {
        let now = now();
        let entry = &mut self.entries[i];
        let failures = entry.renewal.failures.max(entry.failures).saturating_add(1);
        let next = now + backoff(failures, entry.life(), failure.retry_after);
        let mut error = failure.error.to_string();
        let names = entry.names.join(", ");
        if let Some(issued) = &entry.issued {
            if now >= latest(issued.not_before, issued.not_after) {
                let left = match issued.not_after.duration_since(now) {
                    Ok(left) => format!("expires in {} hours", left.as_secs() / 3600),
                    Err(_) => "has expired".to_owned(),
                };
                error = Error::new(
                    Code::AcmeExpiring,
                    format!(
                        "the certificate for {names} {left}, and {failures} attempts to renew it \
                         failed; the last one: {error}"
                    ),
                    "put right what the last error says. Clients refuse the server once the \
                     certificate has expired.",
                )
                .to_string();
            }
        }
        let _ = writeln!(
            std::io::stderr(),
            "giong-http: no new certificate for {names}: {error}"
        );
        entry.failures = failures;
        entry.renewal.failures = failures;
        entry.renewal.last_attempt = Some(now);
        entry.renewal.next_attempt = Some(next);
        entry.renewal.last_error = Some(error);
        entry.not_before = Some(next);
        // If it cannot be saved, `not_before` still holds in this process.
        let _ = self.save(i).await;
    }
}

fn no_key(e: io::Error) -> Failure {
    refused(format!("a new key could not be made: {e}"))
}

/// One order, as it touches the state directory.
struct Order<'a> {
    task: &'a Task,
    id: &'a str,
    replaces: &'a str,
    request: &'a Request,
}

impl Steps for Order<'_> {
    async fn answer(&self, name: &str, digest: [u8; 32]) -> Result<(), Failure> {
        lock(&self.task.answers.ours).insert(name.to_owned(), digest);
        let name = name.to_owned();
        blocking(&self.task.store, move |store| {
            store.save_answer(&name, &digest)
        })
        .await
    }

    async fn about_to_finish(&self, url: &str) -> Result<(), Failure> {
        let id = self.id.to_owned();
        let pending = Pending {
            url: url.to_owned(),
            key_pem: self.request.key_pem.clone(),
            replaces: self.replaces.to_owned(),
        };
        blocking(&self.task.store, move |store| {
            store.save_pending(&id, &pending)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key and a certificate for `name`, issued `age` ago for 90 days.
    fn certificate(name: &str, age: Duration) -> Vec<u8> {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.use_authority_key_identifier_extension = true;
        // One reading of the clock: two can fall into different seconds, and
        // the life is a second longer then.
        let issued = now() - age;
        params.not_before = issued.into();
        params.not_after = (issued + 90 * DAY).into();
        let certificate = params.self_signed(&key).unwrap();
        (key.serialize_pem() + &certificate.pem()).into_bytes()
    }

    fn entry() -> Entry {
        Entry::new("https://localhost/dir", None, vec!["example.com".into()])
    }

    fn found(pem: Option<&[u8]>) -> Found {
        Found {
            pem: pem.map(<[u8]>::to_vec),
            renewal: Renewal::default(),
            others: Vec::new(),
        }
    }

    #[test]
    fn a_certificate_lost_from_the_store_is_kept_and_written_again() {
        let mut entry = entry();
        let started = now();
        assert_eq!(entry.next(started).1, Due::Order);
        let first = certificate("example.com", DAY);
        assert!(entry.take(found(Some(&first))));
        // No order for the next 59 days.
        assert!(entry.order_at(started) > started + 58 * DAY);
        // Gone, then damaged: served on, and written at the next chance.
        for lost in [None, Some(&first[..first.len() / 2])] {
            assert!(!entry.take(found(lost)));
            assert_eq!(entry.pem.as_deref(), Some(&first[..]));
            assert_eq!(entry.next(started), (SystemTime::UNIX_EPOCH, Due::Save));
        }
        // An older one put there does not win, a newer one does.
        let older = certificate("example.com", 2 * DAY);
        assert!(!entry.take(found(Some(&older))));
        let newer = certificate("example.com", Duration::ZERO);
        assert!(entry.take(found(Some(&newer))));
        assert_eq!(entry.pem, Some(newer));
        assert_eq!(entry.next(started).1, Due::Check);
        // Saved and then replaced by hand: what is there counts.
        assert!(entry.take(found(Some(&older))));
    }

    #[test]
    fn a_stand_in_has_a_name_in_common() {
        let mut entry = entry();
        let mut found = found(None);
        let good = certificate("EXAMPLE.com", DAY);
        found.others = vec![
            certificate("other.org", Duration::ZERO),
            certificate("example.com", 9 * DAY),
            good.clone(),
            b"nonsense".to_vec(),
        ];
        assert!(entry.take(found));
        assert_eq!(entry.stand_in, Some(good));
        assert_eq!(entry.status(now()).expires, None);
    }

    #[test]
    fn failures_wait_and_a_restart_shortens_only_old_ones() {
        let mut entry = entry();
        let at = now();
        entry.renewal.last_attempt = Some(at);
        entry.renewal.next_attempt = Some(at + DAY);
        // In the process that failed.
        assert_eq!(entry.order_at(at), at + DAY);
        // In one started later.
        assert_eq!(entry.order_at(at + HOUR), at + AFTER_START);
        // What this process knows holds when the store cannot be written.
        entry.not_before = Some(at + 2 * DAY);
        assert_eq!(entry.order_at(at + HOUR), at + 2 * DAY);
    }

    #[test]
    fn advice_is_drawn_once_and_never_beyond_a_sixth_of_the_life() {
        let mut entry = entry();
        entry.take(found(Some(&certificate("example.com", Duration::ZERO))));
        let at = now();
        let advice = |from: Duration, to: Duration| {
            Some(Advice {
                start: at + from,
                end: at + to,
                retry_after: Some(2 * HOUR),
            })
        };
        entry.advise(advice(20 * DAY, 30 * DAY), at);
        let drawn = entry.order_at(at);
        assert!((at + 20 * DAY..=at + 30 * DAY).contains(&drawn));
        assert_eq!(entry.renewal.check_at, Some(at + 2 * HOUR));
        entry.advise(advice(20 * DAY, 30 * DAY), at);
        assert_eq!(entry.order_at(at), drawn);
        // After the certificate's end: a sixth before it at the latest.
        entry.advise(advice(200 * DAY, 201 * DAY), at);
        let expires = entry.issued.as_ref().unwrap().not_after;
        assert_eq!(entry.order_at(at), expires - 15 * DAY);
        // What this process knows holds when the store cannot be written.
        entry.renewal.check_at = None;
        entry.no_check_before = Some(at + HOUR);
        assert_eq!(entry.next(at), (at + HOUR, Due::Check));
        // No advice changes nothing.
        entry.advise(None, at);
        assert_eq!(entry.order_at(at), expires - 15 * DAY);
    }
}
