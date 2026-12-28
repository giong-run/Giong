//! What `giong dev` shows a person at a terminal: a few colours, a request
//! of the service as one short row instead of a JSON object, and cargo's
//! progress on a line that is redrawn.
//!
//! All of it is for a terminal only, decided for standard output and standard
//! error each ([`shows`]): what goes to a pipe, a file, CI or an agent, and
//! everything with `--json`, is written as it always was, and `.giong/dev.log`
//! has the service's lines as they came.
//!
//! What a service prints is not trusted: a client chooses the path of a
//! request. In its log line a control character is escaped by the JSON, and
//! it stays escaped in the row made of it ([`visible`]), so that no request
//! moves the cursor or changes the colours of the terminal.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::build::strip_ansi;

const RESET: &str = "\u{1b}[0m";
const BOLD: &str = "\u{1b}[1m";
const DIM: &str = "\u{1b}[2m";
const RED: &str = "\u{1b}[31m";
const GREEN: &str = "\u{1b}[32m";
const YELLOW: &str = "\u{1b}[33m";
const CYAN: &str = "\u{1b}[36m";

/// To the start of the line, and nothing left on it.
const CLEAR_LINE: &str = "\r\u{1b}[K";
/// An empty screen, the lines above it kept.
const CLEAR_SCREEN: &str = "\u{1b}[H\u{1b}[2J";

/// How long a build runs before its progress is shown: the build of a save is
/// over before that as a rule, and must not flicker.
const SHOW_AFTER: Duration = Duration::from_secs(1);
/// How often the progress line is drawn again when something on it changed.
const REDRAW: Duration = Duration::from_millis(100);
/// The width of a terminal that does not say it.
const COLUMNS: usize = 80;
/// The longest path of a request, and the longest cause of an error, that a
/// row shows, in characters.
const LONGEST: usize = 300;

/// Whether what a person sees at a terminal applies to a stream: `terminal`
/// says whether it is one, and `term` is `TERM`, which Windows does not set.
fn shows(terminal: bool, json: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    terminal && !json && no_color.map_or(true, OsStr::is_empty) && !dumb(term)
}

/// A terminal that understands no escape sequences, or does not say which.
fn dumb(term: Option<&OsStr>) -> bool {
    match term {
        Some(term) => term.is_empty() || term == "dumb",
        None => !cfg!(windows),
    }
}

/// Where `giong dev` writes for people. Shared by the threads that do.
pub(crate) struct Screen {
    /// Standard output, and standard error, are shown to a person in colour.
    out: bool,
    err: bool,
    /// Standard error is a terminal, in colour or not.
    terminal: bool,
    /// Standard error understands escape sequences.
    escapes: bool,
    /// The progress line that stands on the terminal now; empty without one.
    /// Held while a line is written, so that no two of them mix.
    progress: Mutex<String>,
    /// The modes of the console before giong changed them.
    #[cfg(windows)]
    consoles: Vec<crate::winproc::Console>,
}

impl Screen {
    pub(crate) fn new(json: bool) -> Screen {
        let no_color = std::env::var_os("NO_COLOR");
        let term = std::env::var_os("TERM");
        let shows = |terminal| shows(terminal, json, no_color.as_deref(), term.as_deref());
        let out = std::io::stdout().is_terminal();
        let err = std::io::stderr().is_terminal();
        #[cfg(not(windows))]
        let escapes = !dumb(term.as_deref());
        // A console shows escape sequences only once it is asked to; one that
        // refuses gets none.
        #[cfg(windows)]
        let (consoles, escapes) = {
            use crate::winproc::Console;
            let ask = |on: bool, console: fn() -> Option<Console>| on.then(console).flatten();
            let consoles: Vec<Console> = [
                ask(err && !json, Console::of_stderr),
                ask(out && !json, Console::of_stdout),
            ]
            .into_iter()
            .flatten()
            .collect();
            let asked = usize::from(err && !json) + usize::from(out && !json);
            let escapes = consoles.len() == asked && !dumb(term.as_deref());
            (consoles, escapes)
        };
        Screen {
            out: shows(out) && escapes,
            err: shows(err) && escapes,
            terminal: err && !json,
            escapes,
            progress: Mutex::new(String::new()),
            #[cfg(windows)]
            consoles,
        }
    }

    /// Leaves the terminal as it was found.
    pub(crate) fn end(&self) {
        // The last one first: both streams are one console as a rule, and
        // the first of them found it as it was.
        #[cfg(windows)]
        for console in self.consoles.iter().rev() {
            console.restore();
        }
    }

    /// One line of the runner, `giong dev: <message>`, on standard error.
    /// `failed`: it says that nothing serves.
    pub(crate) fn say(&self, event: &str, failed: bool, message: &str) {
        let line = if self.err {
            said(event, failed, message)
        } else {
            format!("giong dev: {message}\n")
        };
        self.write(true, line.as_bytes());
    }

    /// A line of the runner that is there for when it is needed: the keys.
    pub(crate) fn hint(&self, message: &str) {
        let line = if self.err {
            format!("{DIM}giong dev: {}{RESET}\n", visible(message))
        } else {
            format!("giong dev: {message}\n")
        };
        self.write(true, line.as_bytes());
    }

    /// Goes to the start of a line, after what asked at the terminal and got no
    /// answer: in the place of its question, where that line is giong dev's.
    pub(crate) fn over_a_question(&self) {
        if self.err && may_draw() {
            self.write(true, CLEAR_LINE.as_bytes());
        } else if self.terminal {
            self.write(true, b"\n");
        }
    }

    /// Text of the compiler or of cargo, in the colours it has, on standard
    /// error. A person who asked for no colours at a terminal gets none.
    pub(crate) fn text(&self, text: &str) {
        if self.terminal && !self.err {
            self.write(true, strip_ansi(text).as_bytes());
        } else {
            self.write(true, text.as_bytes());
        }
    }

    /// One line of the service's output, with its line end.
    pub(crate) fn service(&self, is_err: bool, line: &[u8]) {
        let shown = if is_err { self.err } else { self.out };
        match shown.then(|| row(line)).flatten() {
            Some(row) => self.write(is_err, row.as_bytes()),
            None => self.write(is_err, line),
        }
    }

    /// Clears the screen; false when this terminal cannot.
    pub(crate) fn clear(&self) -> bool {
        if self.terminal && self.escapes {
            self.write(true, CLEAR_SCREEN.as_bytes());
        }
        self.terminal && self.escapes
    }

    /// Writes whole lines to one of the two streams, above the progress line
    /// when there is one.
    fn write(&self, is_err: bool, lines: &[u8]) {
        // Only what goes to the terminal can meet that line: a pipe that
        // nobody reads (`giong dev | less`) would keep the lock, and with it
        // every line of the runner.
        let meets = self.err && (is_err || self.out);
        let mut shown = meets.then(|| lock(&self.progress));
        if let Some(progress) = shown.as_mut().filter(|p| !p.is_empty() && !may_draw()) {
            progress.clear();
        }
        let progress = shown.as_deref().map_or("", String::as_str);
        let above = !progress.is_empty();
        // One write for all of it where that is possible: nothing else
        // that writes to the terminal then comes between.
        let _ = match (is_err, above) {
            (true, false) => std::io::stderr().lock().write_all(lines),
            (true, true) => {
                let all = [CLEAR_LINE.as_bytes(), lines, progress.as_bytes()].concat();
                std::io::stderr().lock().write_all(&all)
            }
            (false, false) => std::io::stdout().lock().write_all(lines),
            (false, true) => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(CLEAR_LINE.as_bytes());
                let _ = std::io::stdout().lock().write_all(lines);
                err.write_all(progress.as_bytes())
            }
        };
    }

    /// Puts `line` in the place of the progress line, or takes it away when
    /// `line` is empty. In the background the line is left as it is.
    fn draw(&self, line: &str) {
        let mut shown = lock(&self.progress);
        if !may_draw() {
            shown.clear();
        } else if *shown != line {
            let _ = write!(std::io::stderr().lock(), "{CLEAR_LINE}{line}");
            line.clone_into(&mut shown);
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the line where the cursor stands is giong dev's to draw on. After
/// Ctrl-Z and `bg`, or when it was started with `&`, that line is the shell's
/// prompt, with what a person types there.
fn may_draw() -> bool {
    #[cfg(unix)]
    {
        crate::unixproc::draws_in_foreground() != Some(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The progress of one cargo run, on a line of its own that is redrawn while
/// the value lives and gone after it. Nothing is shown of a run that ends
/// within [`SHOW_AFTER`], nor while git may ask for a password ([`may_ask`]),
/// nor once something else has asked ([`Progress::makes_way`]).
pub(crate) struct Progress {
    screen: Arc<Screen>,
    /// What cargo said last ([`cargo_says`]).
    says: Arc<Mutex<String>>,
    /// Dropped to end the thread that draws.
    end: Option<Sender<()>>,
    draws: Option<std::thread::JoinHandle<()>>,
}

impl Progress {
    /// None when standard error is not shown to a person. A terminal that shows
    /// no colours has no such line, only what stands beside it.
    pub(crate) fn start(screen: &Arc<Screen>) -> Option<Progress> {
        if !screen.terminal {
            return None;
        }
        let says = Arc::new(Mutex::new(String::from("building")));
        if !screen.err {
            return Some(Progress {
                screen: Arc::clone(screen),
                says,
                end: None,
                draws: None,
            });
        }
        let (on, latest) = (Arc::clone(screen), Arc::clone(&says));
        let (end, ended) = std::sync::mpsc::channel();
        let started = Instant::now();
        let draws = std::thread::spawn(move || {
            let mut wait = SHOW_AFTER;
            while ended.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                // Held while it draws: nothing is drawn over a question that
                // follows what `listener` was told meanwhile.
                let says = lock(&latest);
                if !may_ask(&says) {
                    let columns = columns().unwrap_or(COLUMNS);
                    on.draw(&progress_line(&says, started.elapsed(), columns));
                }
                wait = REDRAW;
            }
            on.draw("");
        });
        Some(Progress {
            screen: Arc::clone(screen),
            says,
            end: Some(end),
            draws: Some(draws),
        })
    }

    /// Draws nothing any more: what asks at the terminal writes its question on
    /// the line where the progress would be, and nothing tells when.
    pub(crate) fn makes_way(&mut self) {
        self.end = None;
        if let Some(draws) = self.draws.take() {
            let _ = draws.join();
        }
    }

    /// Whether there is such a line.
    pub(crate) fn draws(&self) -> bool {
        self.draws.is_some()
    }

    /// Whether the last that cargo said is what git or a login may ask at.
    pub(crate) fn may_ask(&self) -> bool {
        may_ask(&lock(&self.says))
    }

    /// What to call with each line and each progress bar that cargo prints.
    pub(crate) fn listener(&self) -> crate::build::Said {
        let (screen, says) = (Arc::clone(&self.screen), Arc::clone(&self.says));
        // What git said of a fetch that failed: why it asks again. Without
        // another try it comes with the error of cargo, and is shown with that.
        let mut why: Vec<String> = Vec::new();
        Box::new(move |text| {
            let now = cargo_says(text);
            // In colour with `CARGO_TERM_COLOR=always`.
            let plain = strip_ansi(text);
            if crate::build::is_of_git(&plain) {
                why.push(text.to_string());
            } else if now.is_some() || plain.starts_with("warning: spurious") {
                why.drain(..).for_each(|line| screen.hint(&line));
            }
            if let Some(now) = now {
                let mut says = lock(&says);
                if may_ask(&now) {
                    screen.draw("");
                    screen.hint(&now);
                }
                *says = now;
            }
        })
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.makes_way();
    }
}

/// How wide the terminal on standard error is, when it says so.
fn columns() -> Option<usize> {
    #[cfg(unix)]
    {
        crate::unixproc::terminal_columns()
    }
    #[cfg(windows)]
    {
        crate::winproc::terminal_columns()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// `giong dev: compiling 37/112: serde, syn (12 s)`, on one line of a
/// terminal `columns` wide: a line that wraps cannot be taken back.
fn progress_line(says: &str, took: Duration, columns: usize) -> String {
    const PREFIX: &str = "giong dev: ";
    let took = format!(" ({} s)", took.as_secs());
    // The last column stays free: writing there makes some terminals wrap.
    let room = columns.saturating_sub(PREFIX.len() + took.len() + 1);
    let says = visible(says);
    let says = if says.chars().count() > room {
        let kept: String = says.chars().take(room.saturating_sub(3)).collect();
        format!("{kept}...")
    } else {
        says
    };
    format!("{DIM}{PREFIX}{RESET}{says}{DIM}{took}{RESET}")
}

/// What the progress line says after `text`, a line of cargo's or its bar
/// (`Building [=====>     ] 37/112: serde, syn(build)`). None when it says
/// nothing new: the bar names what is compiled.
fn cargo_says(text: &str) -> Option<String> {
    let text = strip_ansi(text);
    let text = text.trim();
    if text.starts_with("Building [") {
        let (_, of) = text.split_once("] ")?;
        return Some(format!("compiling {}", of.trim()));
    }
    // What rustup does before it starts the cargo of a toolchain that is not
    // there yet.
    if let Some(does) = text.strip_prefix("info: ") {
        let long = ["syncing ", "downloading ", "installing "];
        return (long.iter().any(|w| does.starts_with(w))).then(|| does.to_string());
    }
    // What a first build does before it compiles, or waits for.
    let waits = ["Updating ", "Downloading ", "Downloaded ", "Blocking "];
    if waits.iter().any(|w| text.starts_with(w)) && !text.contains(" [") {
        let mut chars = text.chars();
        let first = chars.next()?.to_lowercase();
        return Some(first.chain(chars).collect());
    }
    None
}

/// Whether git, ssh or a registry's login may ask the person something on the
/// terminal while cargo does what it `says`. The question stands on the line
/// where the progress would be drawn, so what cargo says is then one line
/// that stays, and no progress. The index of crates.io asks nothing.
fn may_ask(says: &str) -> bool {
    says.starts_with("updating ") && says != "updating crates.io index"
}

/// The line of the runner about `event`, in colour.
fn said(event: &str, failed: bool, message: &str) -> String {
    let message = message
        .split('\n')
        .map(visible)
        .collect::<Vec<_>>()
        .join("\n");
    let painted = match event {
        _ if failed => format!("{RED}{message}{RESET}"),
        "warning" => format!("{YELLOW}{message}{RESET}"),
        "ready" => match message.strip_prefix("ready") {
            Some(rest) => format!("{BOLD}{GREEN}ready{RESET}{}", with_addresses(rest)),
            None => message,
        },
        "dashboard" => with_addresses(&message),
        // "built in 1.2 s (2 warnings)"
        "built" => match message.split_once(" (") {
            Some((built, warnings)) => format!("{built} {YELLOW}({warnings}{RESET}"),
            None => message,
        },
        _ => message,
    };
    format!("{DIM}giong dev:{RESET} {painted}\n")
}

/// `text` with each `http://` address in it standing out.
fn with_addresses(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(at) = rest.find("http://") {
        let (before, address) = rest.split_at(at);
        let end = address
            .find(|c: char| c == ',' || c.is_whitespace())
            .unwrap_or(address.len());
        let (address, after) = address.split_at(end);
        let _ = write!(out, "{before}{BOLD}{CYAN}{address}{RESET}");
        rest = after;
    }
    out + rest
}

/// `text` with every character that a terminal acts on, rather than shows,
/// written as JSON escapes it: control characters, the 8-bit ones too, and
/// the marks that turn the direction of the text around them.
pub(crate) fn visible(text: &str) -> String {
    let acts = |c: char| {
        c.is_control()
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.contains(acts) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if acts(c) {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

/// `text`, which came from the service, for one row: on one line, safe to
/// show ([`visible`]) and cut to [`LONGEST`].
fn one_line(text: &str) -> String {
    let text = text.split(['\n', '\r']).map(str::trim);
    let text: Vec<&str> = text.filter(|l| !l.is_empty()).collect();
    let text = text.join(" ");
    if text.chars().count() > LONGEST {
        visible(&text.chars().take(LONGEST).collect::<String>()) + "..."
    } else {
        visible(&text)
    }
}

/// How giong-web begins each line it logs: the time, always as long as this
/// one, then the level.
const LOGGED: &[u8] = b"{\"ts\":\"2026-11-13T08:40:01.123456Z\",\"level\":\"";

/// The row for a line of the service, with its line end, when it is one that
/// giong-web logs: a request, or an event of its own. None for any other,
/// which is shown as it came. Every line of the service comes through here:
/// one that does not begin as giong-web's do costs a look at its first bytes.
fn row(line: &[u8]) -> Option<String> {
    let alike = |part: std::ops::Range<usize>| line.get(part.clone()) == LOGGED.get(part);
    if !alike(0..7) || !alike(34..LOGGED.len()) {
        return None;
    }
    let line = std::str::from_utf8(line).ok()?.trim_end();
    if let Some(row) = usual_row(line) {
        return Some(row);
    }
    let v = giong_json::parse(line).ok()?;
    let time = time_of(v["ts"].as_str()?)?;
    let level = v["level"].as_str()?;
    let event = v["event"].as_str()?;
    let mut out = format!("{DIM}{time}{RESET} ");
    match event {
        "request" | "request cancelled" | "exchange" | "error" if v["method"].is_string() => {
            request(&v, event, &mut out)?;
        }
        _ => {
            let color = match level {
                "error" => RED,
                "warn" => YELLOW,
                "info" | "debug" | "trace" => DIM,
                _ => return None,
            };
            let _ = write!(out, "{color}{level}{RESET} {}", one_line(event));
            for (key, value) in v.as_object()?.iter() {
                if matches!(key.as_str(), "ts" | "level" | "event") || value.is_null() {
                    continue;
                }
                let value = match value.as_str() {
                    Some(text) => one_line(text),
                    None => one_line(&value.to_string()),
                };
                let _ = write!(out, " {DIM}{}={RESET}{value}", one_line(key));
            }
        }
    }
    out.push('\n');
    Some(out)
}

/// [`row`] for the line of almost every request, read field by field in the
/// order giong-web's `Logger` writes them. A service under load writes a
/// hundred thousand of them a second, and making a tree of each would hold it
/// up. None for anything out of the ordinary, which is read in full: an
/// escape in the path, a query, a `5xx` with its cause.
fn usual_row(line: &str) -> Option<String> {
    // The text up to the next quote, when all of it can be shown as it is.
    fn text(rest: &str) -> Option<(&str, &str)> {
        let end = rest.bytes().position(|b| b == b'"')?;
        let (text, rest) = rest.split_at(end);
        let shown = |b: u8| matches!(b, b' '..=b'~') && b != b'\\';
        (text.len() <= LONGEST && text.bytes().all(shown)).then_some((text, &rest[1..]))
    }
    fn number(rest: &str) -> Option<(u64, &str)> {
        let end = rest.bytes().position(|b| !b.is_ascii_digit())?;
        Some((rest[..end].parse().ok()?, &rest[end..]))
    }
    let time = time_of(line.get(7..34)?)?;
    let rest = line.get(34..)?.strip_suffix('}')?;
    let rest = rest.strip_prefix(r#"","level":"info","event":"request","method":""#)?;
    let (method, rest) = text(rest)?;
    let (path, rest) = text(rest.strip_prefix(r#","path":""#)?)?;
    let rest = rest.strip_prefix(r#","route":"#)?;
    let rest = match rest.strip_prefix('"') {
        Some(route) => text(route)?.1,
        None => rest.strip_prefix("null")?,
    };
    let (status, rest) = number(rest.strip_prefix(r#","status":"#)?)?;
    let (us, _) = number(rest.strip_prefix(r#","duration_us":"#)?)?;
    if status >= 500 {
        return None;
    }
    let mut out = String::with_capacity(path.len() + 80);
    let _ = write!(out, "{DIM}{time}{RESET} {method} {path}");
    push_status(&mut out, status);
    push_duration(&mut out, us);
    out.push('\n');
    Some(out)
}

fn push_status(out: &mut String, status: u64) {
    let color = match status {
        200..=299 => GREEN,
        300..=399 => CYAN,
        400..=499 => YELLOW,
        500..=599 => RED,
        _ => DIM,
    };
    let _ = write!(out, " {color}{status}{RESET}");
}

fn push_duration(out: &mut String, us: u64) {
    let _ = write!(out, " {DIM}{}{RESET}", duration(us));
}

/// `GET /users/7 200 153 µs`, and for a `5xx` the error and its cause on the
/// next line.
fn request(v: &Value, event: &str, out: &mut String) -> Option<()> {
    let method = one_line(v["method"].as_str()?);
    // The line for an error that no `Logger` saw has the route only.
    let path = v["path"].as_str().or(v["route"].as_str()).unwrap_or("");
    let _ = write!(out, "{method} {}", one_line(path));
    if let Some(query) = v["query"].as_str() {
        let _ = write!(out, "?{}", one_line(query));
    }
    let status = v["status"].as_u64();
    match status {
        Some(status) => push_status(out, status),
        None if event == "request cancelled" => {
            let _ = write!(out, " {YELLOW}cancelled{RESET}");
        }
        None => return None,
    }
    if let Some(us) = v["duration_us"].as_u64() {
        push_duration(out, us);
    }
    if event == "exchange" {
        // giong-web's Record: the bodies are in .giong/dev.log.
        let _ = write!(out, " {DIM}recorded{RESET}");
    }
    let error = &v["error"];
    if status.is_some_and(|s| s >= 500) && error.is_object() {
        let why = error["cause"].as_str().or(error["detail"].as_str());
        let _ = write!(
            out,
            "\n          {RED}{}: {}{RESET}",
            one_line(error["code"].as_str().unwrap_or("error")),
            one_line(why.unwrap_or("no cause given"))
        );
    }
    Some(())
}

/// `08:40:01Z` of `2026-11-13T08:40:01.123456Z`.
fn time_of(ts: &str) -> Option<String> {
    let bytes = ts.as_bytes();
    let time = ts.get(11..19)?;
    let shaped = bytes.get(10) == Some(&b'T')
        && ts.ends_with('Z')
        && time.bytes().enumerate().all(|(i, b)| match i {
            2 | 5 => b == b':',
            _ => b.is_ascii_digit(),
        });
    shaped.then(|| format!("{time}Z"))
}

/// Microseconds in the unit a person reads: `153 µs`, `1.5 ms`, `230 ms`,
/// `12.3 s`.
fn duration(us: u64) -> String {
    match us {
        0..=999 => format!("{us} µs"),
        1000..=9_999 => format!("{:.1} ms", us as f64 / 1e3),
        10_000..=999_999 => format!("{} ms", us / 1000),
        _ => format!("{:.1} s", us as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"info","event":"request","method":"GET","path":"/users/7","route":"/users/{id}","status":200,"duration_us":153,"bytes":512,"request_id":"5f3a9c2e8b41d706000100000000002a","peer":"10.0.0.7:51234","worker":1}"#;

    /// The row of `line` without its colours.
    fn plain(line: &str) -> Option<String> {
        row(format!("{line}\n").as_bytes()).map(|r| strip_ansi(&r))
    }

    #[test]
    fn only_a_terminal_of_a_person_who_wants_it_gets_colours() {
        let xterm = Some(OsStr::new("xterm-256color"));
        assert!(shows(true, false, None, xterm));
        assert!(shows(true, false, Some(OsStr::new("")), xterm));
        assert!(!shows(false, false, None, xterm), "a pipe");
        assert!(!shows(true, true, None, xterm), "--json");
        assert!(!shows(true, false, Some(OsStr::new("1")), xterm));
        assert!(!shows(true, false, None, Some(OsStr::new("dumb"))));
        // Windows sets no TERM; elsewhere nothing is known without it.
        assert_eq!(shows(true, false, None, None), cfg!(windows));
    }

    #[test]
    fn a_request_is_one_row() {
        assert_eq!(
            plain(REQUEST).unwrap(),
            "08:40:01Z GET /users/7 200 153 µs\n"
        );
        let row = |status: &str| {
            let line = REQUEST.replace("\"status\":200", &format!("\"status\":{status}"));
            super::row(line.as_bytes()).unwrap()
        };
        for (status, color) in [("204", GREEN), ("304", CYAN), ("404", YELLOW), ("500", RED)] {
            assert!(row(status).contains(&format!("{color}{status}{RESET}")));
        }
        let gone = REQUEST
            .replace("\"request\"", "\"request cancelled\"")
            .replace("\"status\":200", "\"status\":null");
        assert_eq!(
            plain(&gone).unwrap(),
            "08:40:01Z GET /users/7 cancelled 153 µs\n"
        );
        let query = REQUEST.replace("/users/7\"", "/users/7\",\"query\":\"a=1&b=2\"");
        assert!(plain(&query).unwrap().contains("/users/7?a=1&b=2 200"));
    }

    /// The short way to the row of a usual line ends where the long one does.
    #[test]
    fn a_usual_line_gives_the_same_row_read_either_way() {
        let in_full = |line: &str| {
            // A space that JSON allows and giong-web does not write.
            let line = line.replace("\"method\":", "\"method\": ");
            assert_eq!(usual_row(&line), None);
            row(line.as_bytes())
        };
        let null = REQUEST.replace("\"/users/{id}\"", "null");
        let status = REQUEST.replace(":200,", ":404,");
        for line in [REQUEST, &null, &status] {
            assert!(usual_row(line).is_some(), "{line}");
            assert_eq!(usual_row(line), in_full(line), "{line}");
        }
        let long = REQUEST.replace("/users/7", &"/x".repeat(LONGEST));
        for line in [
            &long,
            &REQUEST.replace("/users/7", "/\\u001b[2J"),
            &REQUEST.replace("/users/7", "/\u{9b}2J"),
            &REQUEST.replace("}", ""),
        ] {
            assert_eq!(usual_row(line), None, "{line}");
        }
        assert!(plain(&long).unwrap().contains("/x... 200"));
    }

    #[test]
    fn a_5xx_says_why_on_the_next_line() {
        let failed = REQUEST.replace("\"status\":200", "\"status\":500");
        let failed = failed.strip_suffix('}').unwrap().to_string()
            + r#","error":{"code":"GIONG-E1210","detail":"The handler panicked.","cause":"the handler panicked: assertion failed\n  left: 1\n right: 2"}}"#;
        assert_eq!(
            plain(&failed).unwrap(),
            "08:40:01Z GET /users/7 500 153 µs\n          GIONG-E1210: the handler panicked: \
             assertion failed left: 1 right: 2\n"
        );
        // Without a Logger, giong-web tells of the error alone.
        let error = r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"error","event":"error","method":"GET","route":"/x","status":503,"error":{"code":"GIONG-E1211","detail":"busy"}}"#;
        assert_eq!(
            plain(error).unwrap(),
            "08:40:01Z GET /x 503\n          GIONG-E1211: busy\n"
        );
    }

    /// A client chooses the path: what the JSON escaped stays escaped, so no
    /// request clears the terminal or writes a row of its own.
    #[test]
    fn a_request_cannot_drive_the_terminal() {
        let hostile = REQUEST.replace(
            "/users/7",
            "/\\u001b[2J\\u001b]0;owned\\u0007\\r\\n08:40:01Z GET /ok 200\\u009b31m\\u202e",
        );
        let row = super::row(hostile.as_bytes()).unwrap();
        assert_eq!(row.matches('\n').count(), 1, "{row:?}");
        let ours = strip_ansi(&row);
        assert!(
            ours.trim_end()
                .chars()
                .all(|c| !c.is_control() && c != '\u{202e}'),
            "{ours:?}"
        );
        assert!(ours.contains("\\u001b[2J\\u001b]0;owned\\u0007"), "{ours}");
        // The same for a cause, an event's fields and what the runner says.
        let failed = REQUEST.replace("\"status\":200", "\"status\":500");
        let failed = failed.strip_suffix('}').unwrap().to_string()
            + r#","error":{"code":"E1","cause":"no \u001b[2J disk"}}"#;
        assert!(plain(&failed)
            .unwrap()
            .ends_with("E1: no \\u001b[2J disk\n"));
        let event = r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"warn","event":"odd","na\u001bme":"\u001b[2J","list":["\u007f"]}"#;
        assert_eq!(
            plain(event).unwrap(),
            "08:40:01Z warn odd na\\u001bme=\\u001b[2J list=[\"\\u007f\"]\n"
        );
        assert!(!said("ready", false, "a\u{1b}[2Jb").contains("\u{1b}[2J"));
    }

    #[test]
    fn events_of_giong_are_shown_with_their_fields() {
        assert_eq!(
            plain(r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"warn","event":"log_dropped","lines":12,"worker":null}"#)
                .unwrap(),
            "08:40:01Z warn log_dropped lines=12\n"
        );
    }

    /// What only looks like a line of giong-web, or is none, is not touched.
    #[test]
    fn any_other_line_is_shown_as_it_came() {
        for line in [
            "",
            "listening on 127.0.0.1:8080",
            "{",
            "{}",
            "{\"ts\":\"",
            r#"{"level":"info","event":"request","method":"GET"}"#,
            r#"{"ts":"2026-11-13 08:40:01.123456Z","level":"info","event":"request"}"#,
            r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"info","message":"mine"}"#,
            r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"loud","event":"mine"}"#,
            r#"{"ts":"2026-11-13T08:40:01.123456Z","level":"info","event":"request","method":"GET"}"#,
            &REQUEST[..REQUEST.len() - 1],
        ] {
            assert_eq!(row(format!("{line}\n").as_bytes()), None, "{line}");
        }
        assert_eq!(row(b"{\"ts\":\"\xff\xff\n"), None);
    }

    #[test]
    fn a_duration_is_in_the_unit_a_person_reads() {
        for (us, text) in [
            (0, "0 µs"),
            (999, "999 µs"),
            (1_530, "1.5 ms"),
            (230_400, "230 ms"),
            (12_340_000, "12.3 s"),
        ] {
            assert_eq!(duration(us), text);
        }
    }

    #[test]
    fn the_progress_line_says_what_cargo_does_and_fits_the_terminal() {
        let bar = "    Building [=====>          ] 37/112: serde, syn(build)       ";
        let says = cargo_says(bar).unwrap();
        assert_eq!(says, "compiling 37/112: serde, syn(build)");
        assert_eq!(
            cargo_says("    Updating crates.io index").unwrap(),
            "updating crates.io index"
        );
        assert_eq!(
            cargo_says("    \u{1b}[1mBlocking\u{1b}[0m waiting for file lock on build directory")
                .unwrap(),
            "blocking waiting for file lock on build directory"
        );
        // Where git may ask for a password, nothing is drawn.
        let git = cargo_says("    Updating git repository `ssh://git@host/a`").unwrap();
        assert!(may_ask(&git) && !may_ask("updating crates.io index") && !may_ask(&says));
        // rustup, before the first cargo of a toolchain.
        assert_eq!(
            cargo_says("info: downloading component 'rustc'").unwrap(),
            "downloading component 'rustc'"
        );
        let nothing_new = [
            "   Compiling syn v2.0.1",
            "warning: Building [x",
            "info: latest update on 2025-08-07",
            "",
        ];
        for nothing_new in nothing_new {
            assert_eq!(cargo_says(nothing_new), None);
        }
        let took = Duration::from_secs(12);
        assert_eq!(
            strip_ansi(&progress_line(&says, took, 80)),
            "giong dev: compiling 37/112: serde, syn(build) (12 s)"
        );
        for columns in [0, 10, 20, 40, 60] {
            let line = strip_ansi(&progress_line(&says, took, columns));
            assert!(line.chars().count() < columns.max(23), "{columns}: {line}");
        }
    }

    #[test]
    fn the_runners_lines_keep_their_words() {
        let ready = said(
            "ready",
            false,
            "ready in 1.2 s, on http://127.0.0.1:1, http://[::1]:1",
        );
        assert_eq!(
            strip_ansi(&ready),
            "giong dev: ready in 1.2 s, on http://127.0.0.1:1, http://[::1]:1\n"
        );
        assert!(ready.contains(&format!("{CYAN}http://127.0.0.1:1{RESET}, ")));
        assert!(said("build_failed", true, "no").contains(RED));
        assert!(said("warning", false, "hm").contains(YELLOW));
        for (event, message) in [("built", "built in 1.2 s (2 warnings)"), ("note", "a\nb")] {
            assert_eq!(
                strip_ansi(&said(event, false, message)),
                format!("giong dev: {message}\n")
            );
        }
    }
}
