//! The server over standard input and output, as the client that starts it
//! sees it: this program runs itself as the server.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;

use giong::sync::Notify;
use giong_json::{json, Value};
use giong_mcp_server::{App, Call, Contents, Mcp, Output, Resource, Tool, Updates};

/// What the tools that wait share.
#[derive(Default)]
struct State {
    waiting: Cell<u32>,
    dropped: Cell<u32>,
    go: Notify,
    updates: Updates,
}

struct Waiting(Call<Rc<State>>);

impl Drop for Waiting {
    fn drop(&mut self) {
        let dropped = &self.0.state().dropped;
        dropped.set(dropped.get() + 1);
    }
}

fn app() -> App<Rc<State>> {
    let state = Rc::<State>::default();
    Mcp::new("stdio", "1.0.0")
        .tool(
            Tool::new("wait", "Waits for go"),
            |call: Call<Rc<State>>, _: ()| async move {
                let state = call.state().clone();
                state.waiting.set(state.waiting.get() + 1);
                let waiting = Waiting(call);
                waiting.0.progress(1.0, None, "waiting").await;
                state.go.notified().await;
                Ok(Output::text("went"))
            },
        )
        .tool(
            Tool::new("go", "Lets one go"),
            |call: Call<Rc<State>>, _: ()| async move {
                call.state().go.notify_one();
                Ok(Output::text(""))
            },
        )
        .tool(
            Tool::new("counts", "How many waited, and how many are gone"),
            |call: Call<Rc<State>>, _: ()| async move {
                let state = call.state();
                Ok(Output::text(format!(
                    "{} {}",
                    state.waiting.get(),
                    state.dropped.get()
                )))
            },
        )
        .tool(
            Tool::new("outlived", "Answers before its task ends"),
            |call: Call<Rc<State>>, _: ()| async move {
                call.progress(1.0, None, "").await;
                giong::spawn(async move {
                    let mut done = 1.0;
                    loop {
                        done += 1.0;
                        call.progress(done, None, "").await;
                        giong::yield_now().await;
                    }
                });
                Ok(Output::text("answered"))
            },
        )
        .tool(Tool::new("slow", "Takes a moment"), |_, _: ()| async {
            giong::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(Output::text("done"))
        })
        .tool(Tool::new("fails", "Fails"), |_, _: ()| async {
            Err(std::io::Error::other("the \"database\" is away").into())
        })
        .tool(
            Tool::new("change", "Changes a:b"),
            |call: Call<Rc<State>>, _: ()| async move {
                call.state().updates.resource("a:b");
                Ok(Output::text(""))
            },
        )
        .resource(Resource::new("a:b", "b"), |_| async {
            Ok(Contents::text(""))
        })
        .updates(&state.updates)
        .build(state)
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Client {
    fn start() -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }

    fn call(&mut self, id: u32, tool: &str) {
        let params = json!({ "name": tool, "_meta": { "progressToken": id } });
        let message =
            json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        self.send(&message.to_string());
    }

    fn listen(&mut self, id: &str, uris: Value) {
        let params = json!({
            "notifications": { "resourceSubscriptions": uris },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        });
        let method = "subscriptions/listen";
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send(&message.to_string());
    }

    fn next(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "it ended");
        giong_json::parse(&line).unwrap()
    }

    fn text(&mut self, id: u32) -> String {
        let answer = self.next();
        assert_eq!(answer["id"], id, "{answer}");
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Ends the input: what the server writes after it, to both outputs.
    fn end(mut self) -> (String, String) {
        drop(self.input.take());
        let (mut rest, mut log) = (String::new(), String::new());
        self.output.read_to_string(&mut rest).unwrap();
        let mut stderr = self.child.stderr.take().unwrap();
        stderr.read_to_string(&mut log).unwrap();
        assert!(self.child.wait().unwrap().success(), "{log}");
        // Where io_uring is blocked, such as in Docker, the runtime says so.
        if log.starts_with("giong: running on the epoll driver") {
            log = log.split_once('\n').unwrap().1.to_owned();
        }
        (rest, log)
    }
}

fn both_kinds_of_clients() {
    let mut client = Client::start();
    client.send(
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    );
    assert_eq!(client.next()["result"]["protocolVersion"], "2025-06-18");
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    client.send("\r");
    client.send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
    assert_eq!(client.next()["result"], json!({}));

    let meta = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;
    client.send(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"server/discover","params":{{{meta}}}}}"#
    ));
    assert_eq!(client.next()["result"]["resultType"], "complete");
    client.send(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"subscriptions/listen","params":{{{meta},"notifications":{{}}}}}}"#
    ));
    let acknowledged = client.next();
    assert_eq!(
        acknowledged["method"],
        "notifications/subscriptions/acknowledged"
    );
    assert_eq!(client.next()["id"], 3);

    client.send("{");
    let answer = client.next();
    assert_eq!(answer["error"]["code"], -32700);
    assert_eq!(answer.get("id"), Some(&Value::Null));
    client.send(&"x".repeat(5 << 20));
    assert_eq!(client.next()["error"]["code"], -32700);
    client.send(
        r#"{"jsonrpc":"2.0","id":4,"method":"ping","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2030-01-01"}}}"#,
    );
    assert_eq!(client.next()["error"]["code"], -32022);
    assert_eq!(client.end(), (String::new(), String::new()));
}

fn calls_side_by_side() {
    let mut client = Client::start();
    for id in [1, 2] {
        client.call(id, "wait");
        let progress = client.next();
        assert_eq!(progress["params"]["progressToken"], id, "{progress}");
    }
    client.call(3, "counts");
    assert_eq!(client.text(3), "2 0");

    // Cancelled, it is dropped and not answered.
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#);
    client.call(4, "counts");
    assert_eq!(client.text(4), "2 1");
    client.call(5, "go");
    let mut ids = [client.next()["id"].clone(), client.next()["id"].clone()];
    ids.sort_by_key(|id| id.as_i64());
    assert_eq!(ids, [2, 5]);
    client.end();
}

/// A client listens beside its calls, until it cancels or leaves.
fn news_of_a_resource() {
    let mut client = Client::start();
    for id in ["one", "two"] {
        client.listen(id, json!(["a:b"]));
        let acknowledged = client.next();
        let heard = &acknowledged["params"]["notifications"];
        assert_eq!(*heard, json!({ "resourceSubscriptions": ["a:b"] }));
    }
    client.send(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"one"}}"#,
    );
    client.call(1, "change");
    let mut both = [client.next(), client.next()];
    both.sort_by_key(|message| message.get("id").is_some());
    assert_eq!(both[0]["method"], "notifications/resources/updated");
    let whose = &both[0]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"];
    assert_eq!(whose, "two");
    assert_eq!(both[1]["id"], 1);
    // It does not hold the server up when the input has ended.
    let start = std::time::Instant::now();
    assert_eq!(client.end().0, "");
    assert!(start.elapsed() < std::time::Duration::from_secs(9));
}

fn what_runs_when_the_input_ends_is_answered() {
    // One that listens for nothing ends by itself too.
    for _ in 0..8 {
        let mut client = Client::start();
        client.listen("x", json!([]));
        let (rest, _) = client.end();
        assert_eq!(rest.lines().count(), 2, "{rest}");
    }

    let mut client = Client::start();
    client.call(1, "wait");
    client.next();
    client.call(2, "go");
    client.call(3, "slow");
    let (rest, _) = client.end();
    let answers: Vec<Value> = rest
        .lines()
        .map(|l| giong_json::parse(l).unwrap())
        .collect();
    assert_eq!(answers.len(), 3, "{rest}");
}

/// A task that still has the call says nothing about it any more.
fn nothing_follows_the_answer() {
    let mut client = Client::start();
    client.call(1, "outlived");
    while client.next()["id"] != 1 {}
    for id in 2..20 {
        client.call(id, "counts");
        assert_eq!(client.text(id), "0 0");
    }
    client.end();
}

fn too_many_calls() {
    let mut client = Client::start();
    for id in 0..256 {
        client.call(id, "wait");
        client.next();
    }
    client.call(256, "wait");
    let answer = client.next();
    assert_eq!(
        (&answer["id"], &answer["error"]["code"]),
        (&json!(256), &json!(-32600))
    );
    // Killed: 256 calls that never end would be waited for.
    client.child.kill().unwrap();
    client.child.wait().unwrap();
}

fn why_a_tool_failed_goes_to_the_log() {
    let mut client = Client::start();
    client.call(1, "fails");
    assert!(client.text(1).starts_with("GIONG-E4502: "));
    let (rest, log) = client.end();
    assert_eq!(rest, "");
    assert_eq!(
        giong_json::parse(&log).unwrap(),
        json!({ "level": "error", "code": "GIONG-E4502", "tool": "fails",
                "error": "the \"database\" is away" })
    );
}

/// The server ends when nobody reads what it writes, though its input stays
/// open.
fn a_client_that_reads_no_more() {
    let mut client = Client::start();
    drop(client.output);
    let message = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    writeln!(client.input.as_mut().unwrap(), "{message}").unwrap();
    assert!(!client.child.wait().unwrap().success());
}

fn main() -> std::io::Result<()> {
    if std::env::args().any(|a| a == "--server") {
        return giong::block_on(async { app().serve_stdio().await });
    }
    let tests: [(&str, fn()); 8] = [
        ("both_kinds_of_clients", both_kinds_of_clients),
        ("calls_side_by_side", calls_side_by_side),
        ("news_of_a_resource", news_of_a_resource),
        (
            "what_runs_when_the_input_ends_is_answered",
            what_runs_when_the_input_ends_is_answered,
        ),
        ("nothing_follows_the_answer", nothing_follows_the_answer),
        ("too_many_calls", too_many_calls),
        (
            "why_a_tool_failed_goes_to_the_log",
            why_a_tool_failed_goes_to_the_log,
        ),
        ("a_client_that_reads_no_more", a_client_that_reads_no_more),
    ];
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    if std::env::args().any(|a| a == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return Ok(());
    }
    for (name, test) in tests {
        if wanted.is_empty() || wanted.iter().any(|w| name.contains(w.as_str())) {
            println!("test {name} ...");
            test();
        }
    }
    Ok(())
}
