//! MCP over standard input and output: one message on each line.
//!
//! Two threads do the reading and the writing, since a worker must wait for
//! neither: a file or a terminal given as input has no readiness to wait
//! for, and this way is the same on Linux, macOS and Windows. The reading
//! thread waits until its line has been taken, and a call until its answer
//! has been written, so neither side piles up what the other does not read.

use std::io::{self, BufRead, Write};
use std::rc::Rc;
use std::sync::mpsc as threads;
use std::time::Duration;

use giong::sync::{mpsc, oneshot};
use giong::JoinHandle;
use giong_json::Value;

use crate::protocol::{
    self, answer_text, Ask, Era, Message, Refusal, INVALID_REQUEST, PARSE_ERROR,
};
use crate::server::{until, Notify, Origin};
use crate::{log, App};

/// The longest line read.
const MAX_LINE: usize = 4 * 1024 * 1024;
/// Calls answered side by side at most.
const MAX_CALLS: usize = 256;
/// How long calls may go on once the input has ended: the client has left,
/// or it was a file, whose answers somebody still reads.
const AFTER_THE_END: Duration = Duration::from_secs(10);

impl<S: 'static> App<S> {
    /// Serves the client at the other end of the process's standard input
    /// and output, until the input ends.
    ///
    /// Nothing else may write to standard output meanwhile: `println!` in a
    /// handler breaks the protocol. Standard error is free, for logs.
    ///
    /// Calls run side by side, up to 256 at once. One that its client
    /// cancels is dropped. After the input has ended, those still running
    /// have ten seconds to finish.
    ///
    /// ```no_run
    /// use giong_mcp_server::{Mcp, Output, Tool};
    ///
    /// fn main() -> std::io::Result<()> {
    ///     giong::block_on(async {
    ///         Mcp::new("greeter", "1.0.0")
    ///             .tool(Tool::new("hello", "Says hello"), |_, _: ()| async {
    ///                 Ok(Output::text("hello"))
    ///             })
    ///             .build(())
    ///             .serve_stdio()
    ///             .await
    ///     })
    /// }
    /// ```
    ///
    /// Not cancel safe: a message that was being read is lost. Dropping the
    /// future drops the calls it was answering.
    ///
    /// # Errors
    ///
    /// When standard input cannot be read or standard output cannot be
    /// written: the client is gone.
    pub async fn serve_stdio(&self) -> io::Result<()> {
        let result = self
            .serve_lines(io::BufReader::new(io::stdin()), io::stdout())
            .await;
        log::flush();
        result
    }

    pub(crate) async fn serve_lines(
        &self,
        input: impl BufRead + Send + 'static,
        output: impl Write + Send + 'static,
    ) -> io::Result<()> {
        let (to_worker, lines) = mpsc::unbounded();
        let output = Rc::new(write_on_a_thread(output, to_worker.clone())?);
        let mut lines = read_on_a_thread(input, to_worker, lines)?;
        let mut calls = Calls::default();
        loop {
            let refusal = match lines.next().await? {
                Line::End => break,
                Line::Text(text) => match giong_json::parse_bytes(&text) {
                    Ok(message) => {
                        self.take(message, &output, &mut calls).await?;
                        continue;
                    }
                    Err(e) => format!("parse error: {e}"),
                },
                Line::TooLong => format!("parse error: a line is longer than {MAX_LINE} bytes"),
            };
            let refusal = Refusal::new(400, PARSE_ERROR, refusal);
            // Which version the client speaks is unknown; the older ones
            // have a null id here, which the newest one's clients skip.
            output.send(refusal.message(None, Era::Handshake)).await?;
        }
        // An answer that cannot be written ends this too.
        let finish = giong::time::timeout(AFTER_THE_END, calls.finish());
        match until(finish, lines.next()).await {
            Err(Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    /// Answers one message, or starts to.
    async fn take(&self, message: Value, output: &Rc<Output>, calls: &mut Calls) -> io::Result<()> {
        let (id, method, params) = match protocol::open(message) {
            Ok(Message::Request { id, method, params }) => (id, method, params),
            Ok(Message::Notification { method, params }) => {
                if method == "notifications/cancelled" {
                    if let Some(id) = params.get("requestId") {
                        calls.cancel(|running| running.id == *id);
                    }
                }
                return Ok(());
            }
            Ok(Message::Response) => return Ok(()),
            Err((id, refusal)) => return output.send(refusal.message(id, Era::Handshake)).await,
        };
        let era = match protocol::era(&params, None) {
            Ok(era) => era,
            Err(refusal) => return output.send(refusal.message(Some(id), Era::Stateless)).await,
        };
        let ask = match self.0.ask(era, method, params) {
            Ok(ask) => ask,
            Err(refusal) => return output.send(refusal.message(Some(id), era)).await,
        };
        let listens = matches!(&ask, Ask::News(uris) if !uris.is_empty());
        if calls.count() >= MAX_CALLS {
            let why = format!("{MAX_CALLS} calls are running: wait for one to end");
            let refusal = Refusal::new(200, INVALID_REQUEST, why);
            return output.send(refusal.message(Some(id), era)).await;
        }
        let (app, to_client) = (self.clone(), output.clone());
        let call = giong::spawn({
            let id = id.clone();
            async move {
                // A task that keeps its `Call` has nothing to say after the
                // answer.
                let open = Rc::new(to_client.clone());
                let progress = Rc::downgrade(&open);
                let notify: Notify = Rc::new(move |message| {
                    let progress = progress.clone();
                    Box::pin(async move {
                        let Some(to_client) = progress.upgrade().map(|p| Rc::clone(&p)) else {
                            return;
                        };
                        // The loop over the input learns of an error.
                        let _ = to_client.send(message).await;
                    })
                });
                let origin = Origin {
                    caller: None,
                    notify: Some(notify),
                };
                let answer = app.0.answer(&id, era, ask, origin).await;
                drop(open);
                let _ = to_client.line(answer_text(id, era, answer)).await;
            }
        });
        calls.0.push(Running { id, call, listens });
        Ok(())
    }
}

/// The calls being answered. Dropped with the server, it drops them.
#[derive(Default)]
struct Calls(Vec<Running>);

struct Running {
    id: Value,
    call: JoinHandle<()>,
    /// It ends only when it is told to.
    listens: bool,
}

impl Calls {
    /// How many are running.
    fn count(&mut self) -> usize {
        self.0.retain(|running| !running.call.is_finished());
        self.0.len()
    }

    fn cancel(&mut self, which: impl Fn(&Running) -> bool) {
        self.0.retain(|running| {
            let cancelled = which(running);
            if cancelled {
                running.call.abort();
            }
            !cancelled
        });
    }

    /// Waits for those that end by themselves.
    async fn finish(&mut self) {
        self.cancel(|running| running.listens);
        while let Some(running) = self.0.last_mut() {
            // A panic outside a handler: nothing is left to say to its client.
            let _ = (&mut running.call).await;
            self.0.pop();
        }
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        for running in &self.0 {
            running.call.abort();
        }
    }
}

enum Line {
    Text(Vec<u8>),
    TooLong,
    End,
}

type ToWorker = mpsc::UnboundedSender<io::Result<Line>>;

/// The lines another thread reads, and an error of either thread.
struct Lines {
    lines: mpsc::UnboundedReceiver<io::Result<Line>>,
    /// Asks the thread for one line.
    ask: threads::Sender<()>,
}

impl Lines {
    async fn next(&mut self) -> io::Result<Line> {
        let _ = self.ask.send(());
        // Each thread says why it ends, so one of them has.
        let gone = || Err(io::ErrorKind::BrokenPipe.into());
        self.lines.recv().await.unwrap_or_else(gone)
    }
}

/// Starts the thread that reads. It ends with the input, or after the line
/// it is reading once `Lines` is gone.
fn read_on_a_thread(
    mut input: impl BufRead + Send + 'static,
    to_worker: ToWorker,
    lines: mpsc::UnboundedReceiver<io::Result<Line>>,
) -> io::Result<Lines> {
    let (ask, asked) = threads::channel::<()>();
    std::thread::Builder::new()
        .name("giong-mcp-stdin".into())
        .spawn(move || {
            while asked.recv().is_ok() {
                let line = read_line(&mut input);
                let last = matches!(line, Ok(Line::End) | Err(_));
                if to_worker.send(line).is_err() || last {
                    return;
                }
            }
        })?;
    Ok(Lines { lines, ask })
}

/// The next line that is not blank, without its end. Holds no more than [`MAX_LINE`] bytes, however long the line.
fn read_line(input: &mut impl BufRead) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut too_long = false;
    loop {
        let piece = match input.fill_buf() {
            Ok(piece) => piece,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let ended = piece.is_empty();
        let end = piece.iter().position(|&b| b == b'\n');
        let (piece, used) = match end {
            Some(at) => (&piece[..at], at + 1),
            None => (piece, piece.len()),
        };
        too_long |= line.len() + piece.len() > MAX_LINE;
        if too_long {
            line = Vec::new();
        } else {
            line.extend_from_slice(piece);
        }
        input.consume(used);
        if end.is_none() && !ended {
            continue;
        }
        if too_long {
            return Ok(Line::TooLong);
        }
        if !line.trim_ascii().is_empty() {
            return Ok(Line::Text(line));
        }
        if ended {
            return Ok(Line::End);
        }
        line.clear();
    }
}

/// The output, written by another thread.
struct Output(threads::Sender<(String, oneshot::Sender<()>)>);

impl Output {
    async fn send(&self, message: Value) -> io::Result<()> {
        self.line(message.to_string()).await
    }

    /// Writes one line, whole even when the future is dropped, and waits
    /// until it is written.
    async fn line(&self, mut text: String) -> io::Result<()> {
        text.push('\n');
        let (tell, written) = oneshot::channel();
        let gone = || io::Error::from(io::ErrorKind::BrokenPipe);
        self.0.send((text, tell)).map_err(|_| gone())?;
        written.await.map_err(|_| gone())
    }
}

/// Starts the thread that writes. It ends when `Output` is gone, or with
/// the first error, which it tells the worker.
fn write_on_a_thread(
    mut output: impl Write + Send + 'static,
    to_worker: ToWorker,
) -> io::Result<Output> {
    let (to_thread, texts) = threads::channel::<(String, oneshot::Sender<()>)>();
    std::thread::Builder::new()
        .name("giong-mcp-stdout".into())
        .spawn(move || {
            for (text, tell) in texts {
                let result = output
                    .write_all(text.as_bytes())
                    .and_then(|()| output.flush());
                if let Err(e) = result {
                    let _ = to_worker.send(Err(e));
                    return;
                }
                let _ = tell.send(());
            }
        })?;
    Ok(Output(to_thread))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_whole_blank_and_too_long() {
        let long = "x".repeat(MAX_LINE);
        let text = format!("one\r\n\n  \n{long}\n{long}y\ntwo\nlast");
        // A small buffer, so that lines come in pieces.
        let mut input = io::BufReader::with_capacity(1000, text.as_bytes());
        let mut lines = Vec::new();
        loop {
            lines.push(match read_line(&mut input).unwrap() {
                Line::Text(line) => String::from_utf8(line).unwrap(),
                Line::TooLong => "too long".to_owned(),
                Line::End => break,
            });
        }
        let expected = ["one\r", &long, "too long", "two", "last"];
        assert!(lines == expected, "{} lines", lines.len());
    }

    /// A change is heard from the moment the client may know that it
    /// listens: here it comes while that is being written.
    #[test]
    fn news_right_after_a_client_listens() {
        /// One line, and the end once `Changing` is told of the change.
        struct Input(io::Cursor<Vec<u8>>, threads::Receiver<()>);
        impl io::Read for Input {
            fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
                let read = self.0.read(into)?;
                if read == 0 {
                    let heard = self.1.recv_timeout(Duration::from_secs(30));
                    heard.map_err(|_| io::ErrorKind::TimedOut)?;
                }
                Ok(read)
            }
        }
        struct Changing(crate::Updates, threads::Sender<()>);
        impl Write for Changing {
            fn write(&mut self, line: &[u8]) -> io::Result<usize> {
                let said = |what: &[u8]| line.windows(what.len()).any(|w| w == what);
                if said(b"subscriptions/acknowledged") {
                    self.0.resource("a:b");
                } else if said(b"resources/updated") {
                    let _ = self.1.send(());
                }
                Ok(line.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"subscriptions/listen","params":{{"_meta":{{"{}":"{}","{}":{{}}}},"notifications":{{"resourceSubscriptions":["a:b"]}}}}}}"#,
            protocol::META_VERSION,
            protocol::STATELESS,
            protocol::META_CAPABILITIES,
        );
        line.push('\n');
        let updates = crate::Updates::new();
        let (heard, end) = threads::channel();
        let input = io::BufReader::new(Input(io::Cursor::new(line.into_bytes()), end));
        giong::block_on(async {
            let app = crate::Mcp::new("t", "0")
                .resource(crate::Resource::new("a:b", ""), |_| async {
                    Ok(crate::Contents::text(""))
                })
                .updates(&updates)
                .build(());
            let output = Changing(updates.clone(), heard);
            app.serve_lines(input, output).await.unwrap();
        });
    }
}
