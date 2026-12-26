//! What a handler's failure says to whoever runs the server: JSON lines on
//! standard error, which MCP leaves free for logs on stdio too.
//!
//! One thread of the process writes them, so that a worker never waits for
//! a full pipe. While [`WAITING`] lines wait, more are dropped.

use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::OnceLock;
use std::time::Duration;

use giong::error::Code;
use giong_json::json;

const WAITING: usize = 1024;

enum Entry {
    Line(String),
    /// Everything before it is written.
    Written(SyncSender<()>),
}

fn writer() -> &'static SyncSender<Entry> {
    static WRITER: OnceLock<SyncSender<Entry>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (sender, entries) = sync_channel(WAITING);
        let thread = std::thread::Builder::new().name("giong-mcp-log".into());
        // Without a thread to write them, lines are dropped: `entries` is.
        let _ = thread.spawn(move || {
            for entry in entries {
                match entry {
                    Entry::Line(line) => {
                        use std::io::Write as _;
                        let _ = std::io::stderr().write_all(line.as_bytes());
                    }
                    Entry::Written(tell) => drop(tell.send(())),
                }
            }
        });
        sender
    })
}

/// Logs why the `kind` called `name` failed.
pub(crate) fn failed(code: Code, kind: &str, name: &str, why: &str) {
    let mut line = json!({ "level": "error", "code": code.to_string() });
    line[kind] = name.into();
    line["error"] = why.into();
    let _ = writer().try_send(Entry::Line(format!("{line}\n")));
}

/// Waits, for up to a second, until the lines so far are written: for a
/// process about to end. Blocks the thread.
pub(crate) fn flush() {
    let (tell, written) = sync_channel(1);
    if writer().try_send(Entry::Written(tell)).is_ok() {
        let _ = written.recv_timeout(Duration::from_secs(1));
    }
}
