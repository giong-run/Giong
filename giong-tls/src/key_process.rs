//! Private keys held by a separate process: the key process.
//!
//! [`Certificates::from_pem_isolated`](crate::Certificates::from_pem_isolated)
//! and its siblings never read the private key into the server. They start a
//! small child process, the key process, which reads the key file itself,
//! locks itself down, and from then on only answers "sign these bytes with
//! this scheme". The server hands rustls a [`SigningKey`] whose signatures
//! come from that process. A bug that lets an attacker read the server's
//! memory, or even run code in it, can ask for signatures while it lasts, but
//! cannot take the key away: once the hole is closed, the key is still only
//! the service's.
//!
//! # How the child is made
//!
//! The child is the running program itself (`/proc/self/exe`, so a binary
//! replaced on disk by a deploy does not matter), started with the
//! environment variable `GIONG_TLS_KEY_PROCESS` and a `SOCK_SEQPACKET`
//! socket as its standard input. A function of this crate in `.init_array`
//! runs before `main` in every program that links giong-tls; it sees the
//! variable and the socket, serves as the key process, and never returns to
//! the program's `main`. Without both it returns at once.
//!
//! Since that function runs whoever starts the program, it serves only a
//! caller that has the program's own rights: it exits, without reading
//! anything, in a program started with more rights than its caller
//! (set-user-ID, set-group-ID, file capabilities or a security module's
//! transition: the kernel's `AT_SECURE`), and when the socket was made by
//! a process of another user or group. Such a program would otherwise
//! read, and sign with, a key file its caller names and cannot read. So a
//! server that is given its rights by the file it is run from (`setcap`,
//! a set-user-ID bit) cannot start a key process; one given them by its
//! service manager (systemd's `AmbientCapabilities=`, a socket passed in)
//! can.
//!
//! The parent sends the key file's path and one socket per channel (as many
//! channels as the machine has threads, so workers rarely wait for each
//! other) over the control socket. (A key loaded by work under a capability
//! grant, giong's `unstable-grants`: the parent opens the file, unread, and
//! sends its descriptor too.) The child then:
//!
//! 1. closes every descriptor it inherited but standard input, output and
//!    error, makes itself non-dumpable (`PR_SET_DUMPABLE` 0: another process
//!    of the same user, the server included, cannot ptrace it or read
//!    `/proc/<pid>/mem`) and turns core dumps off;
//! 2. reads and parses the key with the same provider the server would use,
//!    and wipes the file's bytes;
//! 3. finds the signature schemes the key supports, in rustls' order of
//!    preference, and its public key;
//! 4. starts one thread per channel;
//! 5. seals itself with a seccomp filter (all threads, `TSYNC`) that kills
//!    the process on any system call but the few signing needs: send and
//!    receive on the sockets it has, memory, random numbers, the clock,
//!    futexes and exit. No file can be opened, no socket made, no program
//!    run, no executable memory mapped;
//! 6. reports the algorithm, schemes and public key, and waits for the
//!    control socket to close.
//!
//! A signature is one request and one reply on a channel: the scheme and the
//! bytes to sign, then the signature. Closing the server's ends (dropping
//! the key, or the server exiting for any reason) makes every receive in the
//! child return end-of-file, and the child exits.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rustls::sign::SigningKey;

/// What a signing error's text starts with, so the handshake error can carry
/// [`Code::KeyProcessLost`](giong::error::Code::KeyProcessLost).
pub(crate) const MARK: &str = "key process: ";

/// Starts a key process for the private key in `key_file` and returns the
/// key rustls signs with. `open`: the file, where the key process is to read
/// that one, and not the one the path leads to when it looks.
pub(crate) fn spawn(key_file: &Path, open: Option<File>) -> io::Result<Arc<dyn SigningKey>> {
    #[cfg(target_os = "linux")]
    {
        linux::spawn(key_file, open)
    }
    #[cfg(not(target_os = "linux"))]
    {
        drop(open);
        Err(start_failed(
            format!(
                "a key process for {} cannot run on this system: it needs Linux (socketpair \
                 SOCK_SEQPACKET, seccomp, PR_SET_DUMPABLE)",
                key_file.display()
            ),
            "load the key into the server with Certificates::from_pem on this system; keep \
             from_pem_isolated for Linux deployments.",
        ))
    }
}

fn start_failed(
    message: impl Into<std::borrow::Cow<'static, str>>,
    fix: &'static str,
) -> io::Error {
    giong::error::Error::new(giong::error::Code::KeyProcessStart, message, fix).into()
}

/// The error a handshake fails with when the key process did not sign.
pub(crate) fn lost(detail: &str) -> io::Error {
    giong::error::Error::new(
        giong::error::Code::KeyProcessLost,
        format!("the key process did not sign for this handshake: {detail}"),
        "check the server's log and the system log for the key process \
         (giong-tls-key-process): it was killed, ran out of memory, or was stopped. Load the \
         certificates again (Certificates::replace_pem_isolated) to start a new one.",
    )
    .into()
}

#[cfg(target_os = "linux")]
pub(crate) use linux::callers_own;

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsStr;
    use std::fmt;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer};
    use rustls::sign::{Signer, SigningKey};
    use rustls::{SignatureAlgorithm, SignatureScheme};

    use super::{start_failed, MARK};

    /// Set on the child; with a `SOCK_SEQPACKET` socket as standard input it
    /// makes the program a key process.
    const ENV: &str = "GIONG_TLS_KEY_PROCESS";
    /// The child's `argv[0]`, what `ps` and the OOM killer's log show.
    const NAME: &str = "giong-tls-key-process";
    /// First bytes of the setup message.
    const MAGIC: &[u8; 8] = b"GIONGKP1";
    /// The same, of one whose last descriptor is the key file.
    const MAGIC_OPEN: &[u8; 8] = b"GIONGKF1";
    /// The longest message rustls asks to sign. A TLS 1.3 signature covers
    /// 64 spaces, a context string and a hash (under 200 bytes); TLS 1.2
    /// covers two randoms and the key exchange parameters.
    const MAX_MESSAGE: usize = 16 * 1024;
    /// The longest signature: RSA-16384 is 2 KiB, ML-DSA-87 4,627 bytes.
    const MAX_SIGNATURE: usize = 16 * 1024;
    /// The longest setup reply: the schemes and the public key.
    const MAX_SETUP_REPLY: usize = 64 * 1024;
    /// Channels at most, whatever the machine.
    const MAX_CHANNELS: usize = 64;
    /// How long a signature may take before the handshake fails. RSA-4096
    /// takes about 5 ms on a slow core.
    const SIGN_TIMEOUT: Duration = Duration::from_secs(2);
    /// How long the child may take to read and check the key.
    const START_TIMEOUT: Duration = Duration::from_secs(10);
    /// The child's threads only sign.
    const THREAD_STACK: usize = 256 * 1024;

    /// Every scheme the child is asked about, to learn which its key signs.
    const SCHEMES: &[SignatureScheme] = &[
        SignatureScheme::ED25519,
        SignatureScheme::ED448,
        SignatureScheme::ECDSA_NISTP256_SHA256,
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::ECDSA_NISTP521_SHA512,
        SignatureScheme::RSA_PSS_SHA512,
        SignatureScheme::RSA_PSS_SHA384,
        SignatureScheme::RSA_PSS_SHA256,
        SignatureScheme::RSA_PKCS1_SHA512,
        SignatureScheme::RSA_PKCS1_SHA384,
        SignatureScheme::RSA_PKCS1_SHA256,
        SignatureScheme::ML_DSA_44,
        SignatureScheme::ML_DSA_65,
        SignatureScheme::ML_DSA_87,
    ];

    // ------------------------------------------------------------ parent

    pub(super) fn spawn(key_file: &Path, open: Option<File>) -> io::Result<Arc<dyn SigningKey>> {
        // The child only serves if the entry point is linked in: naming it
        // here keeps the linker from leaving its object file out.
        std::hint::black_box(&ENTRY);
        let n = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(2, MAX_CHANNELS);
        let (control, control_child) = seqpacket_pair().map_err(|e| {
            start_failed(
                format!("cannot make the key process's control socket: {e}"),
                "check the process's limit on open files (ulimit -n).",
            )
        })?;
        let mut ours = Vec::with_capacity(n);
        let mut theirs = Vec::with_capacity(n);
        for _ in 0..n {
            let (a, b) = seqpacket_pair().map_err(|e| {
                start_failed(
                    format!("cannot make the key process's sockets: {e}"),
                    "check the process's limit on open files (ulimit -n).",
                )
            })?;
            ours.push(a);
            theirs.push(b);
        }
        let child = Command::new("/proc/self/exe")
            .arg0(NAME)
            .env(ENV, "1")
            .stdin(Stdio::from(control_child))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                start_failed(
                    format!("cannot start the key process from /proc/self/exe: {e}"),
                    "the process must be allowed to run its own program again (fork and exec \
                     of /proc/self/exe): start the key process before a sandbox that forbids \
                     exec, and check that /proc is mounted.",
                )
            })?;
        let mut child = Reaped(Some(child));

        let mut setup = Vec::with_capacity(MAGIC.len() + key_file.as_os_str().len());
        setup.extend_from_slice(if open.is_some() { MAGIC_OPEN } else { MAGIC });
        setup.extend_from_slice(key_file.as_os_str().as_bytes());
        let mut fds: Vec<RawFd> = theirs.iter().map(AsRawFd::as_raw_fd).collect();
        fds.extend(open.as_ref().map(AsRawFd::as_raw_fd));
        send_with_fds(control.as_raw_fd(), &setup, &fds).map_err(|e| {
            start_failed(
                format!("cannot hand the key file's path to the key process: {e}"),
                "the key process exited at once; its error is on the server's standard error.",
            )
        })?;
        drop((theirs, open));

        let deadline = Instant::now() + START_TIMEOUT;
        let mut reply = Vec::with_capacity(MAX_SETUP_REPLY);
        let got = wait_readable(control.as_raw_fd(), deadline)
            .and_then(|ready| {
                if ready {
                    recv_into(control.as_raw_fd(), &mut reply)
                } else {
                    Err(io::Error::from(io::ErrorKind::TimedOut))
                }
            })
            .map_err(|e| {
                start_failed(
                    format!("the key process did not report on the key in {START_TIMEOUT:?}: {e}"),
                    "check the server's standard error for the key process's own message.",
                )
            })?;
        if got == 0 {
            return Err(start_failed(
                "the key process exited before it reported on the key",
                "check the server's standard error for its message; a kernel without seccomp \
                 filters (CONFIG_SECCOMP_FILTER) cannot run it.",
            ));
        }
        let parsed = Setup::parse(&reply).map_err(|e| {
            start_failed(
                format!(
                    "the key process cannot use the private key in {}: {e}",
                    key_file.display()
                ),
                "check that the file exists, that this process's user may read it, and that it \
                 is a PEM private key (\"-----BEGIN PRIVATE KEY-----\", or the RSA or EC \
                 forms) of a supported type (RSA, ECDSA, Ed25519).",
            )
        })?;
        let child = child.0.take();
        Ok(Arc::new(IsolatedKey {
            shared: Arc::new(Shared {
                pool: Mutex::new(Pool {
                    open: ours.len(),
                    idle: ours,
                }),
                ready: Condvar::new(),
                child: Mutex::new(child),
                _control: control,
            }),
            algorithm: parsed.algorithm,
            schemes: parsed.schemes,
            spki: parsed.spki,
        }))
    }

    /// A child killed and waited for unless taken first.
    struct Reaped(Option<Child>);

    impl Drop for Reaped {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// The setup reply: `0`, the algorithm, the number of schemes, the
    /// schemes (two bytes each, big-endian), the public key; or `1` and the
    /// error's text.
    struct Setup {
        algorithm: SignatureAlgorithm,
        schemes: Vec<SignatureScheme>,
        spki: Vec<u8>,
    }

    impl Setup {
        fn parse(reply: &[u8]) -> Result<Self, String> {
            match reply {
                [0, algorithm, count, rest @ ..] => {
                    let count = usize::from(*count);
                    if count == 0 || rest.len() < 2 * count {
                        return Err("the key signs with no scheme TLS knows".into());
                    }
                    let (schemes, spki) = rest.split_at(2 * count);
                    Ok(Self {
                        algorithm: SignatureAlgorithm::from(*algorithm),
                        schemes: schemes
                            .chunks_exact(2)
                            .map(|s| SignatureScheme::from(u16::from_be_bytes([s[0], s[1]])))
                            .collect(),
                        spki: spki.to_vec(),
                    })
                }
                [1, text @ ..] => Err(String::from_utf8_lossy(text).into_owned()),
                _ => Err("the key process sent a reply this version does not know".into()),
            }
        }
    }

    /// The key rustls signs with: the schemes and public key the child
    /// reported, and the channels to it.
    struct IsolatedKey {
        shared: Arc<Shared>,
        algorithm: SignatureAlgorithm,
        /// In the key's order of preference.
        schemes: Vec<SignatureScheme>,
        spki: Vec<u8>,
    }

    impl fmt::Debug for IsolatedKey {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("IsolatedKey")
                .field("algorithm", &self.algorithm)
                .field("pid", &self.shared.pid())
                .finish_non_exhaustive()
        }
    }

    impl SigningKey for IsolatedKey {
        fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
            let scheme = *self.schemes.iter().find(|s| offered.contains(s))?;
            Some(Box::new(IsolatedSigner {
                shared: self.shared.clone(),
                scheme,
            }))
        }

        fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
            (!self.spki.is_empty()).then(|| SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
        }

        fn algorithm(&self) -> SignatureAlgorithm {
            self.algorithm
        }
    }

    struct IsolatedSigner {
        shared: Arc<Shared>,
        scheme: SignatureScheme,
    }

    impl fmt::Debug for IsolatedSigner {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("IsolatedSigner")
                .field("scheme", &self.scheme)
                .finish_non_exhaustive()
        }
    }

    impl Signer for IsolatedSigner {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
            self.shared
                .sign(self.scheme, message)
                .map_err(|e| rustls::Error::General(format!("{MARK}{e}")))
        }

        fn scheme(&self) -> SignatureScheme {
            self.scheme
        }
    }

    /// The channels to one child, and the child.
    struct Shared {
        pool: Mutex<Pool>,
        /// Signalled when a channel goes back into the pool or is lost.
        ready: Condvar,
        child: Mutex<Option<Child>>,
        /// Kept open: the child exits when it closes.
        _control: OwnedFd,
    }

    struct Pool {
        idle: Vec<OwnedFd>,
        /// Channels idle or in use; those lost to an error are not counted.
        open: usize,
    }

    impl Shared {
        fn pid(&self) -> Option<u32> {
            lock(&self.child).as_ref().map(Child::id)
        }

        /// One signature: a channel from the pool, the request, the reply.
        /// The worker thread waits for it, as it would for a signature
        /// computed in the process.
        fn sign(&self, scheme: SignatureScheme, message: &[u8]) -> Result<Vec<u8>, String> {
            if message.len() > MAX_MESSAGE {
                return Err(format!(
                    "a message of {} bytes to sign, more than the {MAX_MESSAGE} a key process \
                     takes",
                    message.len()
                ));
            }
            let deadline = Instant::now() + SIGN_TIMEOUT;
            let channel = self.take(deadline)?;
            match exchange(channel.as_raw_fd(), scheme, message, deadline) {
                Ok(Answer::Signed(signature)) => {
                    self.give_back(channel);
                    Ok(signature)
                }
                Ok(Answer::Refused(text)) => {
                    self.give_back(channel);
                    Err(format!("it refused: {text}"))
                }
                Err(e) => {
                    // A late reply would answer the next request: the
                    // channel is closed, and its thread in the child exits.
                    drop(channel);
                    let mut pool = lock(&self.pool);
                    pool.open -= 1;
                    drop(pool);
                    self.ready.notify_all();
                    Err(e)
                }
            }
        }

        fn take(&self, deadline: Instant) -> Result<OwnedFd, String> {
            let mut pool = lock(&self.pool);
            loop {
                if let Some(channel) = pool.idle.pop() {
                    return Ok(channel);
                }
                if pool.open == 0 {
                    return Err("every channel to it failed earlier; it has exited or hangs".into());
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(format!("no channel to it became free in {SIGN_TIMEOUT:?}"));
                }
                pool = self
                    .ready
                    .wait_timeout(pool, deadline - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }

        fn give_back(&self, channel: OwnedFd) {
            lock(&self.pool).idle.push(channel);
            self.ready.notify_one();
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            // Closing the channels and the control socket is enough for the
            // child to exit; killing it as well means no wait can hang.
            self.pool
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .idle
                .clear();
            if let Some(mut child) = self
                .child
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|e| e.into_inner())
    }

    enum Answer {
        Signed(Vec<u8>),
        Refused(String),
    }

    /// A request (`scheme`, big-endian, then the message) and its reply (`0`
    /// and the signature, or `1` and the reason).
    fn exchange(
        fd: RawFd,
        scheme: SignatureScheme,
        message: &[u8],
        deadline: Instant,
    ) -> Result<Answer, String> {
        let mut request = Vec::with_capacity(2 + message.len());
        request.extend_from_slice(&u16::from(scheme).to_be_bytes());
        request.extend_from_slice(message);
        send(fd, &request).map_err(|e| format!("cannot send it the request: {e}"))?;
        match wait_readable(fd, deadline) {
            Ok(true) => {}
            Ok(false) => return Err(format!("no answer in {SIGN_TIMEOUT:?}")),
            Err(e) => return Err(format!("cannot wait for its answer: {e}")),
        }
        let mut reply = Vec::with_capacity(MAX_SIGNATURE + 1);
        match recv_into(fd, &mut reply) {
            Ok(0) => Err("it has exited".into()),
            Ok(_) => match reply.split_first() {
                Some((0, signature)) if !signature.is_empty() => {
                    reply.remove(0);
                    Ok(Answer::Signed(reply))
                }
                Some((1, text)) => Ok(Answer::Refused(String::from_utf8_lossy(text).into_owned())),
                _ => Err("it sent a reply this version does not know".into()),
            },
            Err(e) => Err(format!("cannot read its answer: {e}")),
        }
    }

    // ------------------------------------------------------------- child

    /// Runs before `main` in every program linking giong-tls (see the module
    /// documentation). Returns at once unless this process is a key process.
    #[used]
    #[link_section = ".init_array"]
    static ENTRY: extern "C" fn() = entry;

    extern "C" fn entry() {
        if std::env::var_os(ENV).is_none() || !is_seqpacket(0) {
            return;
        }
        // Whoever started this program chose that variable and that
        // socket. Not `main` either: a server that starts key processes
        // would start one more, and that one the next.
        if let Err(why) = callers_own(0) {
            let _ = writeln!(std::io::stderr(), "{NAME}: {why}");
            // SAFETY: as below.
            unsafe { libc::_exit(1) }
        }
        close_inherited();
        let code = match serve() {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "{NAME}: {e}");
                1
            }
        };
        // SAFETY: ends the process without running the program's `main`,
        // its destructors or atexit handlers, none of which belong to the
        // key process.
        unsafe { libc::_exit(code) }
    }

    /// Closes every descriptor but standard input, output and error: the key
    /// process keeps nothing the server left open without close-on-exec (a
    /// listening socket from systemd, say). Its channels arrive afterwards.
    fn close_inherited() {
        // SAFETY: closes descriptors this process does not use; nothing in
        // the key process holds one (it has not started), and the program's
        // `main`, whose descriptors these might have been, never runs.
        unsafe {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) != 0 {
                // Before Linux 5.9.
                for fd in 3..libc::sysconf(libc::_SC_OPEN_MAX).clamp(3, 65_536) as RawFd {
                    libc::close(fd);
                }
            }
        }
    }

    /// Whether this process may serve whoever gave it the socket `fd`, as a
    /// key process or as giong-gateway's launch helper: the functions that
    /// make a program one run in every program that links giong-tls, and it
    /// is the caller that sets the variable and hands over the socket.
    ///
    /// It may when it has no more rights than that caller: the program was
    /// not started with rights of its own (the kernel's `AT_SECURE`: a
    /// set-user-ID or set-group-ID program, file capabilities, a security
    /// module's transition), and the socket's other end was made by a
    /// process of this one's user and group. Then what it does for the
    /// caller (read a key file, run a command) the caller could do itself.
    ///
    /// Returns the credentials of the process that made the socket, or why
    /// this process must not serve.
    pub(crate) fn callers_own(fd: RawFd) -> Result<libc::ucred, &'static str> {
        // SAFETY: getauxval and the get*id calls only read this process's
        // own state; getsockopt writes a ucred of the length given, and a
        // closed or non-socket `fd` only makes it fail.
        unsafe {
            if libc::getauxval(libc::AT_SECURE) != 0
                || libc::getuid() != libc::geteuid()
                || libc::getgid() != libc::getegid()
            {
                return Err(
                    "this program was started with more rights than its caller has (it is \
                     set-user-ID or set-group-ID, has file capabilities, or changed its \
                     security domain), so it serves no caller as a helper process. Give the \
                     program its rights from the service manager instead of from its file \
                     (systemd's AmbientCapabilities= or a socket passed in, not setcap), or \
                     do without the helper (Certificates::from_pem; engines started outside \
                     a sealed gateway)",
                );
            }
            let mut peer: libc::ucred = std::mem::zeroed();
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            let r = libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                std::ptr::addr_of_mut!(peer).cast(),
                &mut len,
            );
            if r != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
                return Err("the socket given as standard input does not say who made it");
            }
            if peer.uid != libc::geteuid() || peer.gid != libc::getegid() {
                return Err(
                    "the socket given as standard input was made by a process of another \
                     user or group",
                );
            }
            Ok(peer)
        }
    }

    /// `true` if `fd` is a `SOCK_SEQPACKET` socket.
    fn is_seqpacket(fd: RawFd) -> bool {
        let mut kind: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `kind` and `len` are valid for writing; a closed or
        // non-socket `fd` only makes the call fail.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut kind as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        r == 0 && kind == libc::SOCK_SEQPACKET
    }

    /// The key process: steps 1-6 of the module documentation.
    fn serve() -> io::Result<()> {
        // SAFETY: plain prctl/setrlimit calls on this process; the name is
        // a NUL-terminated string of at most 16 bytes.
        unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
            libc::prctl(libc::PR_SET_NAME, c"giong-tls-key".as_ptr(), 0, 0, 0);
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
        }
        let mut setup = Vec::with_capacity(MAGIC.len() + 4096 + 1);
        // The channels, and the key file if it was opened for this process.
        let mut channels = recv_with_fds(0, &mut setup, MAX_CHANNELS + 1)?;
        let not_ours = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the setup message is not from this version of giong-tls",
            )
        };
        let file = if let Some(path) = setup.strip_prefix(MAGIC.as_slice()) {
            File::open(Path::new(OsStr::from_bytes(path)))
        } else if setup.starts_with(MAGIC_OPEN) {
            Ok(channels.pop().ok_or_else(not_ours)?.into())
        } else {
            return Err(not_ours());
        };
        let signers = match load(file) {
            Ok(signers) => Arc::new(signers),
            Err(text) => {
                let mut reply = vec![1];
                reply.extend_from_slice(text.as_bytes());
                return send(0, &reply);
            }
        };
        let mut reply = vec![0, u8::from(signers.algorithm), signers.schemes.len() as u8];
        for (scheme, _) in &signers.schemes {
            reply.extend_from_slice(&u16::from(*scheme).to_be_bytes());
        }
        reply.extend_from_slice(&signers.spki);

        // Each thread signs once before the seal, so whatever the
        // cryptography sets up on first use (random number generator state,
        // per-thread caches, CPU feature checks) is set up while it still
        // may: aws-lc-rs (the `post-quantum` feature) calls fstat on its
        // first signature in a thread.
        let warmed = Arc::new(std::sync::Barrier::new(channels.len() + 1));
        for channel in channels {
            let signers = signers.clone();
            let warmed = warmed.clone();
            std::thread::Builder::new()
                .name("key".into())
                .stack_size(THREAD_STACK)
                .spawn(move || {
                    warm_up(&signers);
                    warmed.wait();
                    drop(warmed);
                    answer(channel, &signers)
                })?;
        }
        warm_up(&signers);
        warmed.wait();
        if let Err(e) = seal() {
            let mut reply = vec![1];
            reply.extend_from_slice(format!("cannot seal the key process: {e}").as_bytes());
            return send(0, &reply);
        }
        send(0, &reply)?;
        // The server closes the control socket when the key is dropped or
        // the server exits: then this process goes too.
        let mut byte = Vec::with_capacity(1);
        while matches!(recv_into(0, &mut byte), Ok(n) if n > 0) {}
        Ok(())
    }

    struct Signers {
        algorithm: SignatureAlgorithm,
        /// In the key's order of preference.
        schemes: Vec<(SignatureScheme, Box<dyn Signer>)>,
        spki: Vec<u8>,
    }

    /// Reads and parses the key, and asks it for every scheme.
    fn load(file: io::Result<File>) -> Result<Signers, String> {
        let mut pem = Vec::new();
        file.and_then(|mut file| file.read_to_end(&mut pem))
            .map_err(|e| format!("cannot read the private key file: {e}"))?;
        let parsed = PrivateKeyDer::from_pem_slice(&pem);
        wipe(&mut pem);
        let der = parsed.map_err(|e| format!("cannot read the private key: {e}"))?;
        let key = crate::provider()
            .key_provider
            .load_private_key(der)
            .map_err(|e| format!("cannot use the private key: {e}"))?;
        let mut remaining = SCHEMES.to_vec();
        let mut schemes = Vec::new();
        while let Some(signer) = key.choose_scheme(&remaining) {
            let scheme = signer.scheme();
            remaining.retain(|s| *s != scheme);
            schemes.push((scheme, signer));
        }
        if schemes.is_empty() {
            return Err("the key signs with no scheme TLS knows".into());
        }
        Ok(Signers {
            algorithm: key.algorithm(),
            schemes,
            spki: key.public_key().map(|k| k.to_vec()).unwrap_or_default(),
        })
    }

    /// Overwrites `bytes` in a way the compiler keeps.
    fn wipe(bytes: &mut [u8]) {
        for b in bytes.iter_mut() {
            // SAFETY: `b` is a valid, aligned reference.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }

    /// Signs a throwaway message with every scheme.
    fn warm_up(signers: &Signers) {
        for (_, signer) in &signers.schemes {
            let _ = signer.sign(b"giong-tls key process warm-up");
        }
    }

    /// One channel's thread: requests in, signatures out, until the server
    /// closes its end.
    fn answer(channel: OwnedFd, signers: &Signers) {
        let fd = channel.as_raw_fd();
        let mut request = Vec::with_capacity(2 + MAX_MESSAGE + 1);
        loop {
            match recv_into(fd, &mut request) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let reply = match sign_one(&request, signers) {
                Ok(mut signature) => {
                    signature.insert(0, 0);
                    signature
                }
                Err(text) => {
                    let mut reply = vec![1];
                    reply.extend_from_slice(text.as_bytes());
                    reply
                }
            };
            if send(fd, &reply).is_err() {
                return;
            }
        }
    }

    fn sign_one(request: &[u8], signers: &Signers) -> Result<Vec<u8>, String> {
        let [a, b, message @ ..] = request else {
            return Err("a request without a scheme".into());
        };
        if message.len() > MAX_MESSAGE {
            return Err("a message longer than a key process takes".into());
        }
        let scheme = SignatureScheme::from(u16::from_be_bytes([*a, *b]));
        let (_, signer) = signers
            .schemes
            .iter()
            .find(|(s, _)| *s == scheme)
            .ok_or_else(|| format!("the key does not sign with {scheme:?}"))?;
        let signature = signer.sign(message).map_err(|e| e.to_string())?;
        if signature.len() > MAX_SIGNATURE {
            return Err("a signature longer than a key process sends".into());
        }
        Ok(signature)
    }

    // ----------------------------------------------------------- seccomp

    /// The seccomp filter of a sealed key process: the system calls signing
    /// needs, and death for any other. `mmap` and `mprotect` only without
    /// `PROT_EXEC`.
    fn seal() -> io::Result<()> {
        const RET_ALLOW: u32 = 0x7fff_0000;
        const RET_KILL_PROCESS: u32 = 0x8000_0000;
        const SET_MODE_FILTER: libc::c_uint = 1;
        const FLAG_TSYNC: libc::c_ulong = 1;
        #[cfg(target_arch = "x86_64")]
        const ARCH: u32 = 0xc000_003e;
        #[cfg(target_arch = "aarch64")]
        const ARCH: u32 = 0xc000_00b7;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "its seccomp filter is written for x86_64 and aarch64 only",
        ));

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let plain = [
                libc::SYS_read,
                libc::SYS_write,
                libc::SYS_recvfrom,
                libc::SYS_sendto,
                libc::SYS_close,
                libc::SYS_exit,
                libc::SYS_exit_group,
                libc::SYS_futex,
                libc::SYS_brk,
                libc::SYS_munmap,
                libc::SYS_mremap,
                libc::SYS_madvise,
                libc::SYS_getrandom,
                libc::SYS_clock_gettime,
                // A sanitizer runtime's background thread (ThreadSanitizer's
                // wakes every 100 ms) sleeps and reads the clock with raw
                // system calls. Neither gives more than futex timeouts and
                // clock_gettime already do.
                libc::SYS_gettimeofday,
                libc::SYS_nanosleep,
                libc::SYS_clock_nanosleep,
                libc::SYS_rt_sigreturn,
                libc::SYS_rt_sigprocmask,
                libc::SYS_sigaltstack,
                libc::SYS_sched_yield,
                libc::SYS_restart_syscall,
            ];
            let no_exec = [libc::SYS_mmap, libc::SYS_mprotect];

            let mut program = Program::default();
            program.load(4); // arch
            program.jump_unless_equal(ARCH, Target::Kill);
            program.load(0); // nr
            #[cfg(target_arch = "x86_64")]
            program.jump_if_any_bit(0x4000_0000, Target::Kill); // x32 calls
            for nr in plain {
                program.jump_if_equal(nr as u32, Target::Allow);
            }
            for nr in no_exec {
                program.jump_if_equal(nr as u32, Target::CheckProt);
            }
            program.jump_if_equal(libc::SYS_fcntl as u32, Target::CheckGetFd);
            program.ret(RET_KILL_PROCESS);
            let filter = program.finish(RET_ALLOW, RET_KILL_PROCESS, libc::PROT_EXEC as u32);
            let fprog = SockFprog {
                len: filter.len() as u16,
                filter: filter.as_ptr(),
            };
            // SAFETY: NO_NEW_PRIVS takes no pointers; `fprog` points at
            // `filter`, which outlives the call (the kernel copies it).
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let r = libc::syscall(
                    libc::SYS_seccomp,
                    SET_MODE_FILTER,
                    FLAG_TSYNC,
                    &fprog as *const SockFprog,
                );
                if r != 0 {
                    return Err(if r < 0 {
                        io::Error::last_os_error()
                    } else {
                        io::Error::other(format!("thread {r} could not take the filter"))
                    });
                }
            }
            Ok(())
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    #[derive(Clone, Copy)]
    enum Target {
        Allow,
        Kill,
        /// Allowed if argument 2 (`prot`) has no `PROT_EXEC`.
        CheckProt,
        /// Allowed if argument 1 (`cmd`) is `F_GETFD`: what std's debug
        /// builds call before closing a descriptor.
        CheckGetFd,
    }

    /// A classic BPF program whose jumps go to three shared endings.
    #[derive(Default)]
    struct Program {
        code: Vec<(SockFilter, Option<(Target, bool)>)>,
    }

    impl Program {
        const LD_W_ABS: u16 = 0x20;
        const JEQ_K: u16 = 0x15;
        const JSET_K: u16 = 0x45;
        const RET_K: u16 = 0x06;

        fn push(&mut self, code: u16, k: u32, jump: Option<(Target, bool)>) {
            let filter = SockFilter {
                code,
                jt: 0,
                jf: 0,
                k,
            };
            self.code.push((filter, jump));
        }

        /// Loads the 32-bit word at `offset` of `struct seccomp_data`.
        fn load(&mut self, offset: u32) {
            self.push(Self::LD_W_ABS, offset, None);
        }

        fn jump_if_equal(&mut self, k: u32, to: Target) {
            self.push(Self::JEQ_K, k, Some((to, true)));
        }

        fn jump_unless_equal(&mut self, k: u32, to: Target) {
            self.push(Self::JEQ_K, k, Some((to, false)));
        }

        fn jump_if_any_bit(&mut self, k: u32, to: Target) {
            self.push(Self::JSET_K, k, Some((to, true)));
        }

        fn ret(&mut self, k: u32) {
            self.push(Self::RET_K, k, None);
        }

        /// Appends the endings and resolves the jumps to them.
        fn finish(mut self, allow: u32, kill: u32, prot_exec: u32) -> Vec<SockFilter> {
            // Argument n is at offset 16 + n * 8 of `struct seccomp_data`,
            // its low word first on a little-endian machine (both arches
            // this builds for).
            let get_fd = self.code.len();
            self.load(16 + 8);
            self.jump_if_equal(libc::F_GETFD as u32, Target::Allow);
            self.ret(kill);
            let check = self.code.len();
            self.load(16 + 2 * 8);
            self.jump_if_any_bit(prot_exec, Target::Kill);
            let allow_at = self.code.len();
            self.ret(allow);
            let kill_at = self.code.len();
            self.ret(kill);
            self.code
                .iter()
                .enumerate()
                .map(|(i, (filter, jump))| {
                    let mut filter = *filter;
                    if let Some((target, taken)) = jump {
                        let to = match target {
                            Target::Allow => allow_at,
                            Target::Kill => kill_at,
                            Target::CheckProt => check,
                            Target::CheckGetFd => get_fd,
                        };
                        let offset = u8::try_from(to - i - 1).expect("a short filter");
                        if *taken {
                            filter.jt = offset;
                        } else {
                            filter.jf = offset;
                        }
                    }
                    filter
                })
                .collect()
        }
    }

    // ----------------------------------------------------------- sockets

    fn seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors.
        let r = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: two new descriptors this function owns.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    /// Sends one whole message, without `SIGPIPE` (the child runs before
    /// std ignores it).
    fn send(fd: RawFd, data: &[u8]) -> io::Result<()> {
        loop {
            // SAFETY: `data` is valid for its length.
            let n = unsafe { libc::send(fd, data.as_ptr().cast(), data.len(), libc::MSG_NOSIGNAL) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return if n as usize == data.len() {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::WriteZero))
            };
        }
    }

    /// Receives one message into `buf`'s spare capacity (cleared first); a
    /// message that does not fit is an error, not cut short.
    fn recv_into(fd: RawFd, buf: &mut Vec<u8>) -> io::Result<usize> {
        buf.clear();
        let room = buf.capacity();
        loop {
            // SAFETY: the spare capacity is valid for `room` bytes; the
            // length is set to what the kernel wrote.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), room, libc::MSG_TRUNC) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            let n = n as usize;
            if n > room {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a message of {n} bytes, more than {room}"),
                ));
            }
            // SAFETY: the kernel wrote `n <= room` bytes.
            unsafe { buf.set_len(n) };
            return Ok(n);
        }
    }

    /// `true` once `fd` can be read, `false` at the deadline.
    fn wait_readable(fd: RawFd, deadline: Instant) -> io::Result<bool> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ms = left.as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut pfd, 1, ms) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n > 0 {
                return Ok(true);
            }
            if left.is_zero() || Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    /// Sends `data` with `fds` attached (`SCM_RIGHTS`).
    fn send_with_fds(fd: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
        let fd_bytes = std::mem::size_of_val(fds) as u32;
        // SAFETY: CMSG_SPACE only computes a size.
        let space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
        // u64 words keep the control buffer aligned for cmsghdr.
        let mut control = vec![0u64; space.div_ceil(8)];
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        // SAFETY: zero is a valid msghdr.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: the control buffer has room for one header and the
        // descriptors (CMSG_SPACE); the pointers stay in it.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(cmsg).cast(), fds.len());
        }
        loop {
            // SAFETY: `msg` points at live buffers.
            let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(());
        }
    }

    /// Receives one message into `buf` and the descriptors attached to it
    /// (at most `max`), close-on-exec.
    fn recv_with_fds(fd: RawFd, buf: &mut Vec<u8>, max: usize) -> io::Result<Vec<OwnedFd>> {
        buf.clear();
        let fd_bytes = (max * std::mem::size_of::<RawFd>()) as u32;
        // SAFETY: CMSG_SPACE only computes a size.
        let space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
        let mut control = vec![0u64; space.div_ceil(8)];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.capacity(),
        };
        // SAFETY: zero is a valid msghdr.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let n = loop {
            // SAFETY: `msg` points at live buffers of the given sizes.
            let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            break n as usize;
        };
        let mut fds = Vec::new();
        // SAFETY: walks the control messages the kernel wrote; each
        // SCM_RIGHTS descriptor is new and owned from here on.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                    let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..len / std::mem::size_of::<RawFd>() {
                        fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        if msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the setup message did not fit",
            ));
        }
        // SAFETY: the kernel wrote `n` bytes, within the capacity.
        unsafe { buf.set_len(n) };
        Ok(fds)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const PROBE: &str = "GIONG_TLS_TEST_RIGHTS";

        /// Not a test of its own: says which group this process runs as,
        /// for the test below.
        #[test]
        fn rights_probe() {
            if std::env::var_os(PROBE).is_some() {
                // SAFETY: reads this process's identity.
                println!("egid={}", unsafe { libc::getegid() });
            }
        }

        /// A group of this user's other than the one it runs as, to give a
        /// file to: any for root, one of the user's own otherwise.
        fn another_group() -> Option<libc::gid_t> {
            // SAFETY: the get*id calls read this process's identity;
            // getgroups writes at most as many groups as the list holds.
            unsafe {
                let now = libc::getegid();
                if libc::geteuid() == 0 {
                    return Some(if now == 54_321 { 54_322 } else { 54_321 });
                }
                let mut groups = [0 as libc::gid_t; 256];
                let n = libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr());
                groups[..usize::try_from(n).ok()?]
                    .iter()
                    .copied()
                    .find(|g| *g != now && *g != libc::getgid())
            }
        }

        /// A copy of this test binary that runs with a group its caller
        /// does not run as (set-group-ID) is told to be a key process, then
        /// a launch helper, by that caller. It serves as neither, and does
        /// not get to its `main`.
        #[test]
        fn a_program_with_more_rights_than_its_caller_serves_no_one() {
            use std::os::unix::fs::PermissionsExt;

            let Some(group) = another_group() else {
                eprintln!("skipped: this user has one group only");
                return;
            };
            struct Copy(std::path::PathBuf);
            impl Drop for Copy {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let exe = std::env::current_exe().unwrap();
            let name = format!("giong-tls-rights-{}", std::process::id());
            let copy = Copy(exe.with_file_name(&name));
            if std::fs::copy(&exe, &copy.0).is_err() {
                eprintln!("skipped: no copy of the test binary can be made beside it");
                return;
            }
            let path = std::ffi::CString::new(copy.0.as_os_str().as_bytes()).unwrap();
            // SAFETY: chown of a file by its NUL-terminated path; -1 keeps
            // the owner.
            let given = unsafe { libc::chown(path.as_ptr(), libc::uid_t::MAX, group) } == 0;
            let mode = std::fs::Permissions::from_mode(0o2755);
            if !given || std::fs::set_permissions(&copy.0, mode).is_err() {
                eprintln!("skipped: the copy cannot be made set-group-ID");
                return;
            }
            let run = |variable: Option<&str>, stdin: Stdio| {
                let mut command = Command::new(&copy.0);
                command
                    .args(["--exact", "key_process::linux::tests::rights_probe"])
                    .arg("--nocapture")
                    .env(PROBE, "1")
                    .stdin(stdin);
                if let Some(variable) = variable {
                    command.env(variable, "1");
                }
                let out = output(&mut command);
                (
                    out.status.code(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                )
            };
            let as_group = format!("egid={group}");
            // Where set-group-ID files have no effect (a `nosuid` mount),
            // the copy has its caller's rights and there is nothing to see.
            let (_, stdout, _) = run(None, Stdio::null());
            if !stdout.contains(&as_group) {
                eprintln!("skipped: a set-group-ID file has no effect here");
                return;
            }

            // The other ends are closed: a copy that served would read
            // the end of its orders and leave, not wait.
            let (_, key_process) = seqpacket_pair().unwrap();
            let (_, launch_helper) = std::os::unix::net::UnixStream::pair().unwrap();
            for (variable, stdin) in [
                (ENV, key_process),
                (crate::launch_helper::ENV, OwnedFd::from(launch_helper)),
            ] {
                let (code, stdout, stderr) = run(Some(variable), Stdio::from(stdin));
                assert_eq!(code, Some(1), "{variable}: {stderr}");
                assert!(
                    stderr.contains("more rights than its caller"),
                    "{variable}: {stderr}"
                );
                assert!(!stdout.contains("egid="), "{variable}: {stdout}");
            }
        }

        /// What `command` gives when it is run. A program this test has just
        /// written may still be open for writing for a moment, and such a
        /// file cannot be started (`ETXTBSY`): a test beside this one that
        /// starts a process holds, between its `fork` and its `exec`, a copy
        /// of every descriptor of this process, the one the program was
        /// written through among them. So a start refused for that is made
        /// again until the copies are gone.
        fn output(command: &mut Command) -> std::process::Output {
            let waited = Instant::now();
            loop {
                match command.output() {
                    Ok(out) => return out,
                    Err(e)
                        if e.raw_os_error() == Some(libc::ETXTBSY)
                            && waited.elapsed() < Duration::from_secs(10) =>
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => panic!("{:?} could not be started: {e}", command.get_program()),
                }
            }
        }

        #[test]
        fn a_program_still_open_for_writing_is_started_once_it_is_closed() {
            use std::os::unix::fs::PermissionsExt;

            struct Script(std::path::PathBuf);
            impl Drop for Script {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let name = format!("giong-tls-busy-{}", std::process::id());
            let script = Script(std::env::current_exe().unwrap().with_file_name(name));
            let mode = std::fs::Permissions::from_mode(0o755);
            if std::fs::write(&script.0, "#!/bin/sh\nexit 7\n").is_err()
                || std::fs::set_permissions(&script.0, mode).is_err()
            {
                eprintln!("skipped: no program can be written beside the test binary");
                return;
            }
            let writer = std::fs::OpenOptions::new()
                .write(true)
                .open(&script.0)
                .unwrap();
            let refused = Command::new(&script.0).output();
            if !matches!(&refused, Err(e) if e.raw_os_error() == Some(libc::ETXTBSY)) {
                eprintln!("skipped: a file open for writing is started here: {refused:?}");
                return;
            }
            let closing = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                drop(writer);
            });
            let out = output(&mut Command::new(&script.0));
            assert_eq!(out.status.code(), Some(7));
            closing.join().unwrap();
        }

        /// A pair this process made is its own: nothing has more rights
        /// here, and the maker is of this user and group.
        #[test]
        fn a_socket_says_who_made_it() {
            let (a, _b) = seqpacket_pair().unwrap();
            let peer = callers_own(a.as_raw_fd()).unwrap();
            // SAFETY: reads this process's identity.
            assert_eq!(peer.pid, unsafe { libc::getpid() });
            let file = std::fs::File::open("/proc/self/exe").unwrap();
            assert!(callers_own(file.as_raw_fd()).is_err());
        }

        #[test]
        fn the_filter_jumps_land_on_the_endings() {
            let mut program = Program::default();
            program.load(0);
            program.jump_if_equal(1, Target::Allow);
            program.jump_if_equal(9, Target::CheckProt);
            program.jump_if_equal(5, Target::CheckGetFd);
            program.ret(0);
            let f = program.finish(7, 0, 4);
            // load, jeq, jeq, jeq, ret, [get_fd] load, jeq, ret kill,
            // [check] load, jset, ret allow, ret kill
            assert_eq!(f.len(), 12);
            assert_eq!(1 + 1 + f[1].jt as usize, 10); // allow
            assert_eq!(2 + 1 + f[2].jt as usize, 8); // check
            assert_eq!(3 + 1 + f[3].jt as usize, 5); // get_fd
            assert_eq!(f[5].k, 16 + 8);
            assert_eq!(6 + 1 + f[6].jt as usize, 10); // F_GETFD: allow
            assert_eq!(f[8].k, 16 + 16);
            assert_eq!(9 + 1 + f[9].jt as usize, 11); // PROT_EXEC: kill
            assert_eq!(f[10].k, 7);
        }

        #[test]
        fn setup_replies_parse() {
            let mut reply = vec![0, 3, 1];
            reply.extend_from_slice(
                &u16::from(SignatureScheme::ECDSA_NISTP256_SHA256).to_be_bytes(),
            );
            reply.extend_from_slice(b"spki");
            let setup = Setup::parse(&reply).unwrap();
            assert_eq!(setup.algorithm, SignatureAlgorithm::ECDSA);
            assert_eq!(setup.schemes, [SignatureScheme::ECDSA_NISTP256_SHA256]);
            assert_eq!(setup.spki, b"spki");
            assert_eq!(
                Setup::parse(b"\x01no such file").err().unwrap(),
                "no such file"
            );
            assert!(Setup::parse(&[0, 3, 0]).is_err());
            assert!(Setup::parse(&[0, 3, 2, 0, 1]).is_err());
            assert!(Setup::parse(&[]).is_err());
        }
    }
}
