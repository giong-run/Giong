//! The keys of `giong dev` in a terminal: a letter and Enter.
//!
//! The terminal stays as the shell set it up, so Ctrl-C, Ctrl-Z, paste and
//! the shell afterwards work as ever: a whole line is read, and no key alone.
//! One line is read at a time, and none after `q`, so what is typed next is
//! the shell's.
//!
//! What a person types is read only while `giong dev` has the terminal. In the
//! background (Ctrl-Z and `bg`, or started with `&`) it is the shell's, and a
//! process that reads it anyway is stopped by the system (`SIGTTIN`). Nor is
//! it read while cargo may fetch a dependency ([`Keys::pause`]): git or ssh
//! can then ask for a password on the same terminal. Nor while a program that
//! `giong dev` is piped into reads single keys (`giong dev | less`).
//!
//! The service is not in the way: `giong dev` gives it an empty standard
//! input.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use crate::term::{lock, visible, Screen};

/// How often a thread that must not read looks whether it may again, and the
/// longest a wait for something typed lasts.
#[cfg(unix)]
const LOOK: Duration = Duration::from_millis(200);

/// What the keys asked for, until the runner does it, and what they have to
/// know of it.
#[derive(Default)]
struct Asked {
    restart: AtomicBool,
    quit: AtomicBool,
    /// Something else may read the terminal.
    paused: AtomicBool,
    /// The person was told of the keys.
    told: AtomicBool,
    /// Where a browser reaches the service, when giong dev knows it.
    url: Mutex<Option<String>>,
}

pub(crate) struct Keys {
    asked: Arc<Asked>,
    screen: Arc<Screen>,
}

impl Keys {
    /// Reads keys on a thread of its own, which is left alone when the
    /// process ends. None without a person: standard input or standard error
    /// is no terminal, or not the one this process belongs to. `address` as
    /// for [`Keys::serves_on`].
    pub(crate) fn start(screen: &Arc<Screen>, address: Option<SocketAddr>) -> Option<Keys> {
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            return None;
        }
        #[cfg(unix)]
        crate::unixproc::in_foreground()?;
        let asked = Arc::new(Asked::default());
        let does = Does {
            asked: Arc::clone(&asked),
            screen: Arc::clone(screen),
        };
        let keys = Keys {
            asked,
            screen: Arc::clone(screen),
        };
        keys.serves_on(address);
        std::thread::spawn(move || read(&does));
        Some(keys)
    }

    /// Takes `address` as where the service listens from now on, which a
    /// change of `LISTEN` moves. None when giong dev does not know it.
    pub(crate) fn serves_on(&self, address: Option<SocketAddr>) {
        *lock(&self.asked.url) = address.map(|a| format!("http://{a}"));
    }

    /// Says once that there are keys, when the person can use them.
    pub(crate) fn tell(&self) {
        if self.asked.told.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(unix)]
        if crate::unixproc::in_foreground() != Some(true) || !crate::unixproc::gives_lines() {
            return;
        }
        self.asked.told.store(true, Ordering::Relaxed);
        self.screen.hint("press h + Enter for the keys");
    }

    /// Whether `r` was typed since the last call.
    pub(crate) fn restart(&self) -> bool {
        self.asked.restart.swap(false, Ordering::Relaxed)
    }

    /// Whether `q` was typed.
    pub(crate) fn quit(&self) -> bool {
        self.asked.quit.load(Ordering::Relaxed)
    }

    /// Whether the runner has something to do for a key.
    pub(crate) fn pending(&self) -> bool {
        self.quit() || self.asked.restart.load(Ordering::Relaxed)
    }

    /// Reads nothing while `on`: what is typed waits in the terminal.
    pub(crate) fn pause(&self, on: bool) {
        self.asked.paused.store(on, Ordering::SeqCst);
    }
}

/// What the thread that reads needs to act on a key.
struct Does {
    asked: Arc<Asked>,
    screen: Arc<Screen>,
}

impl Does {
    /// Acts on one line that was typed; false when nothing more is to be read.
    fn key(&self, line: &str) -> bool {
        let key = line.trim();
        match key.to_ascii_lowercase().as_str() {
            "" => {}
            "r" => self.asked.restart.store(true, Ordering::Relaxed),
            "q" => {
                self.asked.quit.store(true, Ordering::Relaxed);
                return false;
            }
            "o" => self.open(),
            "c" => {
                if !self.screen.clear() {
                    self.screen.hint("this terminal cannot be cleared");
                }
            }
            "h" => {
                let open = match &*lock(&self.asked.url) {
                    Some(url) => format!("open {url} in the browser"),
                    None => "open the service in the browser (its address is not known)".into(),
                };
                self.screen.hint("the keys, each with Enter:");
                for (key, does) in [
                    ("r", "start the service again, without a build"),
                    ("o", &open),
                    ("c", "clear the screen"),
                    ("q", "stop, as Ctrl-C does"),
                    ("h", "this list"),
                ] {
                    self.screen.hint(&format!("  {key}  {does}"));
                }
            }
            _ => {
                let mut shown: String = visible(key).chars().take(20).collect();
                if shown.len() < visible(key).len() {
                    shown.push_str("...");
                }
                self.screen
                    .hint(&format!("no key \"{shown}\": h + Enter lists them"));
            }
        }
        true
    }

    /// Opens the service in the browser, or says why it cannot.
    fn open(&self) {
        let Some(url) = lock(&self.asked.url).clone() else {
            self.screen.hint(
                "giong dev does not know the service's address: set LISTEN in .env, or read it \
                 in the service's output",
            );
            return;
        };
        let cannot = format!("no browser could be opened from here: open {url} in yours");
        let Some(mut opener) = opener(&url) else {
            return self.screen.hint(&cannot);
        };
        opener
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The browser may be a child of the opener: it must not get the
        // Ctrl-C that ends giong dev.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut opener, 0);
        match crate::leash::start(&mut opener) {
            Ok(mut child) => {
                self.screen.hint(&format!("opening {url}"));
                // It can last as long as the browser does.
                let screen = Arc::clone(&self.screen);
                std::thread::spawn(move || {
                    if !child.wait().is_ok_and(|s| s.success()) {
                        screen.hint(&cannot);
                    }
                });
            }
            Err(_) => self.screen.hint(&cannot),
        }
    }
}

/// The program that opens `url` in the person's browser. None on a Linux
/// without a display (a server, a container): `xdg-open` would start a
/// browser for the terminal there, if it finds one.
fn opener(url: &str) -> Option<Command> {
    if cfg!(target_os = "macos") {
        let mut open = Command::new("open");
        open.arg(url);
        Some(open)
    } else if cfg!(windows) {
        // The first argument in quotes would be the title of a window.
        let mut start = Command::new("cmd");
        start.args(["/c", "start", "", url]);
        Some(start)
    } else {
        let display = ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()));
        display.then(|| {
            let mut open = Command::new("xdg-open");
            open.arg(url);
            open
        })
    }
}

/// Reads lines and acts on them until `q` or the end of input.
#[cfg(unix)]
fn read(does: &Does) {
    use crate::unixproc::{gives_lines, in_foreground, read_typed, typed_within};
    let may_read = || {
        !does.asked.paused.load(Ordering::SeqCst) && in_foreground() == Some(true) && gives_lines()
    };
    let mut typed: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if !may_read() {
            std::thread::sleep(LOOK);
            continue;
        }
        // Looked at again: what is there now was typed for giong dev.
        if !typed_within(LOOK) || !may_read() {
            continue;
        }
        match read_typed(&mut buf) {
            Ok(0) => {
                does.screen
                    .hint("the keys are off: the terminal gave the end of input (Ctrl-C stops)");
                return;
            }
            Ok(n) => typed.extend_from_slice(&buf[..n]),
            Err(e)
                if in_foreground() == Some(false)
                    || matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) => {}
            // The terminal is gone.
            Err(_) => return,
        }
        // Enter is a carriage return in a terminal that does not translate it.
        while let Some(end) = typed.iter().position(|b| matches!(b, b'\n' | b'\r')) {
            let line: Vec<u8> = typed.drain(..=end).collect();
            if !does.key(&String::from_utf8_lossy(&line)) {
                return;
            }
        }
    }
}

/// Reads lines and acts on them until `q` or the end of input (Ctrl-Z and
/// Enter in a console). A read cannot be given up here: the end of the
/// process ends it.
#[cfg(not(unix))]
fn read(does: &Does) {
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        // Meant for what else may read the terminal, a password perhaps.
        if does.asked.paused.load(Ordering::SeqCst) {
            continue;
        }
        if !does.key(&line) {
            return;
        }
    }
}
