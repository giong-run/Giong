//! What of a service's output the terminal of `giong dev` shows: all of it,
//! but for the two things that hide the rest from a reader. `.giong/dev.log`
//! has every line as it was written.
//!
//! - A panic's backtrace, which `giong dev` asks for (`RUST_BACKTRACE=1`), is
//!   over two hundred lines for a handler of the web template. The message
//!   and the line of the project that panicked come before them, so they were
//!   gone from the screen. It is cut to the project's own frames, as
//!   `giong dev logs` prints it.
//! - giong-mcp says where it listens at every start. `giong dev` chose that
//!   socket for its own commands, and nobody has to know it.

use std::path::{Path, PathBuf};

use super::dev::{frame_at, is_frame, trim_backtraces};

/// The most lines of a backtrace held back: a longer one is no backtrace.
const HELD: usize = 4096;

/// One output stream of a service, a line at a time.
pub(crate) struct Echo {
    root: PathBuf,
    /// What giong-mcp says of the socket that giong dev gave it.
    own: Option<String>,
    /// A backtrace being read, from its first line on: it is cut once whole.
    held: Vec<String>,
}

impl Echo {
    /// For a service of the project at `root`, with giong dev's own giong-mcp
    /// socket (empty when the user chose where it listens).
    pub(crate) fn new(root: &Path, mcp: &Path) -> Echo {
        Echo {
            root: root.to_path_buf(),
            own: (!mcp.as_os_str().is_empty())
                .then(|| format!("giong-mcp: listening on the Unix socket {}", mcp.display())),
            held: Vec::new(),
        }
    }

    /// Whether `line` only says where giong dev's own giong-mcp socket is.
    pub(crate) fn is_own(&self, line: &str) -> bool {
        self.own.as_deref() == Some(line)
    }

    /// What to print now that the service wrote `line`, which ends with a
    /// newline.
    pub(crate) fn line(&mut self, line: &[u8]) -> Vec<u8> {
        let lossy = String::from_utf8_lossy(line);
        let text = lossy.trim_end();
        if self.held.is_empty() {
            if text.trim() == "stack backtrace:" {
                self.held.push(text.to_string());
                return Vec::new();
            }
            return if self.is_own(text) {
                Vec::new()
            } else {
                line.to_vec()
            };
        }
        // A request that was logged meanwhile is no part of the backtrace.
        if text.starts_with('{') {
            return line.to_vec();
        }
        let frame = is_frame(text);
        // `RUST_BACKTRACE=full` prints an address in each frame: who asked
        // for that wants all of them.
        let full = frame && text.contains(": ") && text.contains(" 0x");
        if (frame || frame_at(text).is_some()) && !full && self.held.len() < HELD {
            self.held.push(text.to_string());
            return Vec::new();
        }
        // The note after the last frame belongs to the backtrace.
        if text
            .trim_start()
            .starts_with("note: Some details are omitted")
        {
            self.held.push(text.to_string());
            return self.rest();
        }
        let mut out = self.rest();
        out.extend_from_slice(line);
        out
    }

    /// What is still held back, for when the output ended.
    pub(crate) fn rest(&mut self) -> Vec<u8> {
        let held = std::mem::take(&mut self.held);
        let mut out = Vec::new();
        for l in trim_backtraces(&held, Some(&self.root)) {
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(echo: &mut Echo, text: &str) -> String {
        let mut out = Vec::new();
        for l in text.split_inclusive('\n') {
            out.extend(echo.line(l.as_bytes()));
        }
        out.extend(echo.rest());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_backtrace_is_cut_to_the_projects_frames_and_the_rest_stays() {
        let mut echo = Echo::new(Path::new("/home/k/api"), Path::new(""));
        let text = "before\n\
                    thread 'giong-0' (7) panicked at src/lib.rs:4:5:\n\
                    boom\n\
                    stack backtrace:\n\
                    \x20  0: __rustc::rust_begin_unwind\n\
                    \x20            at /rustc/abc/library/std/src/panicking.rs:676:5\n\
                    \x20  1: {async_fn#0}\n\
                    \x20            at ./src/lib.rs:4:5\n\
                    \x20  2: giong_web::next::run\n\
                    note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.\n\
                    {\"status\":500}\n";
        assert_eq!(
            shown(&mut echo, text),
            "before\n\
             thread 'giong-0' (7) panicked at src/lib.rs:4:5:\n\
             boom\n\
             stack backtrace (2 frames of the standard library and dependencies left out; .giong/dev.log has them):\n\
             \x20  1: {async_fn#0}\n\
             \x20            at ./src/lib.rs:4:5\n\
             {\"status\":500}\n"
        );
    }

    #[test]
    fn a_backtrace_is_shown_when_its_note_comes_without_waiting_for_more() {
        let mut echo = Echo::new(Path::new("/p"), Path::new(""));
        assert!(echo.line(b"stack backtrace:\n").is_empty());
        assert!(echo.line(b"   0: api::main\n").is_empty());
        assert!(echo.line(b"             at ./src/main.rs:1:1\n").is_empty());
        let out = echo.line(b"note: Some details are omitted, run with ...\n");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "stack backtrace:\n   0: api::main\n             at ./src/main.rs:1:1\n"
        );
    }

    #[test]
    fn a_request_logged_in_the_middle_does_not_end_the_backtrace() {
        let mut echo = Echo::new(Path::new("/p"), Path::new(""));
        let text = "stack backtrace:\n   0: core::panicking::panic_fmt\n{\"path\":\"/\"}\n\
                    \x20  1: std::rt::lang_start\nnote: Some details are omitted, run with ...\n";
        assert_eq!(
            shown(&mut echo, text),
            "{\"path\":\"/\"}\nstack backtrace (2 frames of the standard library and \
             dependencies left out; .giong/dev.log has them):\n"
        );
    }

    #[test]
    fn a_full_backtrace_and_what_only_looks_like_one_stay_whole() {
        let mut echo = Echo::new(Path::new("/p"), Path::new(""));
        let full = "stack backtrace:\n\
                    \x20  0:     0x5581a2b3c4d5 - std::backtrace_rs::trace\n\
                    \x20                              at /rustc/abc/library/std/src/lib.rs:1:1\n\
                    \x20  1:     0x5581a2b3c4d6 - api::main\n\
                    after\n";
        assert_eq!(shown(&mut echo, full), full);
        let plain = "stack backtrace:\nnothing of the kind\n";
        assert_eq!(shown(&mut echo, plain), plain);
        // Bytes that are no text are passed on as they are.
        assert_eq!(echo.line(b"\xff\xfe\n"), b"\xff\xfe\n");
    }

    #[test]
    fn only_the_socket_that_giong_dev_chose_is_left_out() {
        let line = "giong-mcp: listening on the Unix socket /p/.giong/mcp-7-1.sock\n";
        let mut own = Echo::new(Path::new("/p"), Path::new("/p/.giong/mcp-7-1.sock"));
        assert_eq!(shown(&mut own, line), "");
        let mut users = Echo::new(Path::new("/p"), Path::new(""));
        assert_eq!(shown(&mut users, line), line);
        let failed = "giong-mcp: GIONG-E0113: the address is in use\n";
        assert_eq!(shown(&mut own, failed), failed);
    }
}
