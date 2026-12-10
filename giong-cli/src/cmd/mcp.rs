//! `giong mcp`: `giong`'s commands as tools for coding agents, over the
//! Model Context Protocol on standard input and output.
//!
//! An agent registers it once (`giong ai init` writes the entry:
//! `{"command": "giong", "args": ["mcp"]}`) and gets one tool per command
//! that has a policy ([`POLICIES`]; `test`, `new`, `ai` and `dashboard` have none),
//! built from the command's flags, which runs `giong <command> --json` and
//! answers with its JSON document. `dev` is a tool for the words that
//! return: `status` and `logs` read, and with `--allow-writes`
//! `--background` starts the project's one runner and `stop` stops it; `giong
//! dev` in the foreground never returns and is not a tool. `dev_status`
//! (older) reads `.giong/dev.json` as it is.
//!
//! An agent acts without asking at each step, so what a tool may do is
//! decided here, not by the agent ([`POLICIES`]). By default every tool only
//! reads: `doctor`, `check`, `explain`, `env show` with secrets masked, `db
//! status`, and so on. `giong mcp --allow-writes` adds what changes the
//! project but can be undone or redone (`clean` without `--all`, `fix`, `env
//! init`, `db up`, ...). What destroys data or hands out secrets (`db reset`,
//! `db down --volumes`, `clean --all`, `env get`, `--reveal`, `image --push`)
//! is never a tool: a person types it. A command with no policy is not a
//! tool at all. "Reads" is about the project's files and data: `check` runs
//! cargo, which runs the project's build scripts and proc macros, the same
//! trust as opening the project in an editor with rust-analyzer; `test`, which
//! runs the project's own code, is not a tool. Every tool carries MCP's `readOnlyHint`, `destructiveHint`
//! and `idempotentHint`, so a client can ask before a write.
//!
//! The protocol: JSON-RPC 2.0, one message per line (MCP's stdio transport),
//! version 2025-06-18 (older clients get the version they ask for).

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command as Process, Stdio};

use giong_json::{json, Map, Value};

use super::{Command, COMMANDS};
use crate::args::{Args, Flag, Kind};
use crate::code::Code;
use crate::report::{Failure, Report};

pub const COMMAND: Command = Command {
    name: "mcp",
    summary: "serve giong's commands as tools to coding agents (MCP over stdio)",
    usage: "giong mcp [--allow-writes]\n\n\
            Speaks the Model Context Protocol on standard input and output: one tool per giong \
            command (doctor, check, explain, clean, ...), each answering with the command's JSON \
            document (dev: status and logs of the project's giong dev). Register it with your agent: \
            claude mcp add giong -- giong mcp (giong ai init writes .mcp.json for you).\n\n\
            The tools only read unless --allow-writes is given; then they may also change the \
            project (dev --background and stop, clean, fix, env init, db up/migrate/new, record \
            save, bench, image, upgrade). db reset, db down --volumes, clean --all, env get, --reveal \
            and upgrade --self are never tools, and neither is test (it runs the project's code).",
    flags: &[Flag {
        name: "allow-writes",
        kind: Kind::Switch,
        help: "let the tools change the project too (dev --background and stop, clean, fix, env \
               init, db up/migrate/new, record save, bench, image, upgrade); never db reset, db \
               down --volumes, clean --all, upgrade --self or secrets",
    }],
    max_words: 0,
    run,
};

const PROTOCOL: &str = "2025-06-18";

/// What one use of a tool does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// Only reads: always allowed.
    Read,
    /// Changes the project in a way that can be undone or redone: allowed
    /// with `--allow-writes`.
    Write,
    /// Destroys data, hands out secrets or reaches outside: never a tool.
    Never,
}

/// What a command may do as a tool.
pub struct Policy {
    pub name: &'static str,
    /// What it reads (empty: it has no read-only use).
    pub reads: &'static str,
    /// What `--allow-writes` adds (empty: nothing).
    pub writes: &'static str,
    /// What it never does as a tool (empty: nothing is refused).
    pub never: &'static str,
    /// Whether an allowed write can delete or overwrite (MCP's destructiveHint).
    pub destructive: bool,
    /// Whether running it twice does what running it once does.
    pub idempotent: bool,
    /// The access of one use, from its words and the flags it sets.
    pub access: fn(words: &[&str], flags: &[&str]) -> Access,
}

/// Set in the environment of every command run as a tool.
pub const TOOL_ENV: &str = "GIONG_MCP_TOOL";

/// The commands that are tools. `dashboard` never returns, `help`
/// and `version` say nothing an agent needs, `new` and `ai` write a whole
/// project, and `test` runs the project's code: none is a tool. A thread
/// that adds a command adds its policy here, or it is not served.
pub const POLICIES: &[Policy] = &[
    read_only("doctor", "checks this machine and project"),
    read_only("check", "lints the project"),
    read_only("explain", "explains a GIONG code"),
    read_only("routes", "lists the service's routes"),
    read_only("top", "shows a running service's load"),
    read_only(
        "sandbox",
        "checks the effects a learning run had against the effect manifest",
    ),
    Policy {
        name: "dev",
        reads: "status (what giong dev serves, its last build) and logs (the service's output)",
        writes: "--background starts the project's giong dev and returns once it serves on \
                 localhost (it rebuilds on every save); stop stops it and what giong started for \
                 the project, data kept",
        never: "giong dev in the foreground or with --once (they do not return), --lan, stop --all",
        destructive: false,
        idempotent: true,
        access: |words, flags| {
            if flags.contains(&"lan") || flags.contains(&"once") {
                return Access::Never;
            }
            match words.first().copied() {
                Some("status" | "logs") => Access::Read,
                Some("stop") if flags.contains(&"all") => Access::Never,
                Some("stop") => Access::Write,
                None if flags.contains(&"background") => Access::Write,
                _ => Access::Never,
            }
        },
    },
    Policy {
        name: "openapi",
        reads: "prints the OpenAPI document",
        writes: "--out writes it to a file",
        never: "",
        destructive: true,
        idempotent: true,
        access: |_, flags| {
            if flags.contains(&"out") {
                Access::Write
            } else {
                Access::Read
            }
        },
    },
    Policy {
        name: "clean",
        reads: "--dry-run lists what would go",
        writes: "removes old builds",
        never: "--all",
        destructive: true,
        idempotent: true,
        access: |_, flags| {
            if flags.contains(&"all") {
                Access::Never
            } else if flags.contains(&"dry-run") {
                Access::Read
            } else {
                Access::Write
            }
        },
    },
    Policy {
        name: "cache",
        reads: "status, and gc --dry-run",
        writes:
            "share links builds to the store; fill adds other projects' dependency builds to this one's dev build; gc removes builds no project uses or over the budget",
        never: "",
        destructive: true,
        idempotent: true,
        access: |words, flags| match words.first().copied() {
            None | Some("status") => Access::Read,
            Some("gc") if flags.contains(&"dry-run") => Access::Read,
            Some("share" | "fill" | "gc") => Access::Write,
            Some(_) => Access::Never,
        },
    },
    Policy {
        name: "fix",
        reads: "",
        writes: "applies the edits giong check offers",
        never: "",
        destructive: true,
        idempotent: true,
        access: |_, _| Access::Write,
    },
    Policy {
        name: "env",
        reads: "show (secrets masked) and check",
        writes: "init writes .env from .env.example",
        never: "get and --reveal",
        destructive: false,
        idempotent: true,
        access: |words, flags| {
            if flags.contains(&"reveal") {
                return Access::Never;
            }
            match words.first().copied() {
                None | Some("show" | "check") => Access::Read,
                Some("init") => Access::Write,
                Some(_) => Access::Never,
            }
        },
    },
    Policy {
        name: "db",
        reads: "status",
        writes: "up, migrate and new",
        never: "reset, down and anything else",
        destructive: false,
        idempotent: false,
        access: |words, _| match words.first().copied() {
            Some("status") => Access::Read,
            Some("up" | "migrate" | "new") => Access::Write,
            _ => Access::Never,
        },
    },
    Policy {
        name: "record",
        reads: "list and show",
        writes: "save writes a test from a recorded request",
        never: "anything else",
        destructive: true,
        idempotent: false,
        access: |words, _| match words.first().copied() {
            Some("list" | "show") => Access::Read,
            Some("save") => Access::Write,
            _ => Access::Never,
        },
    },
    Policy {
        name: "bench",
        reads: "",
        writes: "loads the project's service, or a URL on this machine, and writes results",
        never: "a URL that is not on this machine",
        destructive: false,
        idempotent: false,
        access: |words, _| match words.first() {
            Some(url) if !loopback_url(url) => Access::Never,
            _ => Access::Write,
        },
    },
    Policy {
        name: "upgrade",
        reads: "--dry-run says what moving the project to the newest giong release would change",
        writes: "moves the project's giong crates to a release (Cargo.toml, Cargo.lock, agent \
                 files), put back as they were if cargo check fails",
        never: "--self, or a release newer than the giong command (that replaces the command \
                itself: a person runs it)",
        destructive: false,
        idempotent: true,
        access: |_, flags| {
            if flags.contains(&"self") {
                Access::Never
            } else if flags.contains(&"dry-run") {
                Access::Read
            } else {
                Access::Write
            }
        },
    },
    Policy {
        name: "image",
        reads: "",
        writes: "builds a container image (--load into the local engine)",
        never: "--push",
        destructive: true,
        idempotent: true,
        access: |_, flags| {
            if flags.contains(&"push") {
                Access::Never
            } else {
                Access::Write
            }
        },
    },
];

/// Whether a URL's host is this machine: 127.0.0.0/8, ::1 or localhost
/// (with or without a scheme, a port, a path or user information).
fn loopback_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

const fn read_only(name: &'static str, reads: &'static str) -> Policy {
    Policy {
        name,
        reads,
        writes: "",
        never: "",
        destructive: false,
        idempotent: true,
        access: |_, _| Access::Read,
    }
}

fn policy(name: &str) -> Option<&'static Policy> {
    POLICIES.iter().find(|p| p.name == name)
}

fn run(args: &Args) -> Result<Report, Failure> {
    // Standard output carries JSON-RPC: a report document there would break
    // the client, and printing nothing would look like success.
    if args.json() {
        return Err(Failure::new(
            Code::USAGE,
            "giong mcp answers in JSON-RPC on standard output, so --json does not apply to it",
            "run giong mcp without --json (claude mcp add giong -- giong mcp)",
        ));
    }
    let writes = args.has("allow-writes");
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match giong_json::parse(&line) {
            Ok(Value::Array(batch)) => {
                let replies: Vec<Value> = batch.iter().filter_map(|m| handle(m, writes)).collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(msg) => handle(&msg, writes),
            Err(e) => Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        if let Some(reply) = reply {
            if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
    // The client closed the connection: nothing to print.
    Ok(Report::new("mcp").quiet())
}

/// The answer to one message; `None` for a notification. `writes`: the
/// server was started with `--allow-writes`.
pub fn handle(msg: &Value, writes: bool) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg["method"].as_str().unwrap_or("");
    let Some(id) = id else {
        // Notifications (initialized, cancelled): nothing to answer.
        return None;
    };
    Some(match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"]
                .as_str()
                .unwrap_or(PROTOCOL);
            let version = if asked < PROTOCOL { asked } else { PROTOCOL };
            ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "giong", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": if writes {
                        "giong's commands as tools. Each answers with the command's JSON \
                        document: findings carry a GIONG-E code, a fix and, when giong fix can apply \
                        it, edits. Pass `dir` to run in a project other than the current directory. \
                        Writes are allowed (dev --background and dev stop, clean, fix, env init, \
                        db up/migrate/new, record save, bench, image, upgrade); db reset, db \
                        down, clean --all, upgrade --self and secrets are not tools: ask the person to run them. To run the \
                        service: dev with background once (it serves on localhost and rebuilds on \
                        every save), then dev status and dev logs; dev stop when done. Not cargo \
                        run, a release build or a container."
                    } else {
                        "giong's commands as tools. Each answers with the command's JSON \
                        document: findings carry a GIONG-E code, a fix and, when giong fix can apply \
                        it, edits. Pass `dir` to run in a project other than the current directory. \
                        The tools only read: for a change (giong fix, clean, env init, db up, ...) \
                        tell the person the command, or ask them to restart giong mcp with \
                        --allow-writes. The service runs under one giong dev per project (the \
                        person starts it with giong dev --background): read it with dev status \
                        and dev logs; do not start another with cargo run or a container."
                    },
                }),
            )
        }
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({"tools": tools(writes)})),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = &msg["params"]["arguments"];
            match call(name, args, writes) {
                Ok(result) => ok(id, result),
                Err(why) => {
                    let mut e = error(id, -32602, &why.message);
                    if let Some(usage) = why.usage {
                        e["error"]["data"] = json!({"usage": usage});
                    }
                    e
                }
            }
        }
        _ => error(id, -32601, &format!("giong mcp has no method {method:?}")),
    })
}

fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The commands served as tools, with their policies: those with a policy,
/// and with `writes` false only those with a read-only use.
fn tool_commands(writes: bool) -> impl Iterator<Item = (&'static Command, &'static Policy)> {
    COMMANDS.iter().filter_map(move |c| {
        let p = policy(c.name)?;
        (writes || !p.reads.is_empty()).then_some((*c, p))
    })
}

/// One tool per command, its input schema from the command's flags. The
/// description is the summary and what the tool may do; the usage stays
/// behind `giong <command> --help` and comes with an error about the
/// arguments ([`ToolError`]), so that the list every session loads stays small.
pub fn tools(writes: bool) -> Vec<Value> {
    let mut out: Vec<Value> = tool_commands(writes)
        .map(|(c, p)| {
            let mut props = Map::new();
            for f in c.flags {
                let ty = match f.kind {
                    Kind::Switch => "boolean",
                    Kind::Value => "string",
                };
                props.insert(f.name.to_string(), json!({"type": ty, "description": short(f.help)}));
            }
            if c.max_words > 0 {
                props.insert("words",
                    json!({"type": "array", "items": {"type": "string"}, "maxItems": c.max_words,
                           "description": "the words after the command"}),
                );
            }
            if c.usage.contains("-- ") {
                props.insert("passthrough",
                    json!({"type": "array", "items": {"type": "string"},
                           "description": "arguments after --"}),
                );
            }
            props.insert("dir", json!({"type": "string", "description": DIR}));
            let writes_here = writes && !p.writes.is_empty();
            json!({
                "name": c.name,
                "title": format!("giong {}", c.name),
                "description": description(c, p, writes),
                "inputSchema": {"type": "object", "properties": props, "additionalProperties": false},
                "annotations": {
                    "readOnlyHint": !writes_here,
                    "destructiveHint": writes_here && p.destructive,
                    "idempotentHint": !writes_here || p.idempotent,
                    "openWorldHint": false,
                },
            })
        })
        .collect();
    out.push(json!({
        "name": "dev_status",
        "title": "giong dev status",
        "description": "What a running giong dev serves: its pid, the service's pid and addresses, \
            the last build (state, errors, first error) and the log file, as .giong/dev.json \
            keeps them. The dev tool with words [\"status\"] says the same with findings.",
        "inputSchema": {"type": "object", "properties": {
            "dir": {"type": "string", "description": DIR}
        }, "additionalProperties": false},
        "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true,
                        "openWorldHint": false},
    }));
    out
}

/// The schema's description of `dir`, which every tool takes.
const DIR: &str = "the project directory (default: where giong mcp runs)";

/// A tool's description: the command's summary, what the tool reads and
/// writes here and what it never does, and where the usage is.
fn description(c: &Command, p: &Policy, writes: bool) -> String {
    let mut text = format!("{}.", c.summary);
    if !p.reads.is_empty() {
        text += &format!(" Reads: {}.", p.reads);
    }
    if !p.writes.is_empty() {
        text += &if writes {
            format!(" Writes: {}.", p.writes)
        } else {
            format!(
                " Not as a tool here (giong mcp --allow-writes): {}.",
                p.writes
            )
        };
    }
    if !p.never.is_empty() {
        text += &format!(" Never as a tool: {}.", p.never);
    }
    text + &format!(" Run `giong {} --help` for details.", c.name)
}

/// A flag's help, short enough for a schema: without the parentheses that
/// give its default (`giong <command> --help` has them).
fn short(help: &str) -> String {
    let mut out = String::with_capacity(help.len());
    let mut rest = help;
    while let Some(open) = rest.find(" (default") {
        out += &rest[..open];
        let mut depth = 0;
        let end = rest[open + 1..].char_indices().find_map(|(i, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(open + 1 + i + 1)
        });
        // An aside that never closes is kept as it is.
        let Some(end) = end else {
            out += &rest[open..];
            return out;
        };
        rest = &rest[end..];
    }
    out + rest
}

/// Why a tool call was refused before anything ran, and the command's
/// usage when the arguments were wrong: the details the tool list leaves
/// out. It is answered as JSON-RPC's invalid params (-32602), the usage in
/// the error's `data`.
#[derive(Debug)]
pub struct ToolError {
    pub message: String,
    pub usage: Option<&'static str>,
}

impl From<String> for ToolError {
    fn from(message: String) -> ToolError {
        ToolError {
            message,
            usage: None,
        }
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> ToolError {
        ToolError::from(message.to_string())
    }
}

/// Runs a tool: `giong <name> --json ...` in a child process (a command
/// that fails cannot take the server down), answering with its document.
pub fn call(name: &str, args: &Value, writes: bool) -> Result<Value, ToolError> {
    let empty = Map::new();
    let args = match args {
        Value::Object(m) => m,
        Value::Null => &empty,
        _ => return Err("arguments must be an object".into()),
    };
    let dir = match args.get("dir") {
        Some(Value::String(d)) => Some(PathBuf::from(d)),
        None | Some(Value::Null) => None,
        Some(_) => return Err("dir must be a string".into()),
    };
    if name == "dev_status" {
        return Ok(dev_status(dir));
    }
    let (command, argv) = command_line(name, args, writes)?;
    let exe = std::env::current_exe().map_err(|e| format!("giong cannot find itself: {e}"))?;
    let mut cmd = Process::new(exe);
    cmd.args(&argv)
        // What a tool must not do although its policy allows the command
        // (giong upgrade replacing the giong command itself) checks this.
        .env(TOOL_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = &dir {
        cmd.current_dir(d);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("giong {} could not run: {e}", command.name))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let doc: Value = giong_json::parse(&text).unwrap_or_else(|_| {
        json!({"command": command.name, "ok": false,
               "error": {"message": crate::build::strip_ansi(String::from_utf8_lossy(&out.stderr).trim())}})
    });
    // Exit status 2: the command could not do its job (a tool error);
    // 1: it ran and found errors (a result like any other).
    let failed = out.status.code() == Some(2) || doc.get("error").is_some();
    Ok(json!({
        "content": [{"type": "text", "text": doc.to_string()}],
        "structuredContent": doc,
        "isError": failed,
    }))
}

/// The command line a tool call runs (`giong <name> --json ...`), checked
/// against the command's flags and its policy before anything runs.
fn command_line(
    name: &str,
    args: &Map,
    writes: bool,
) -> Result<(&'static Command, Vec<String>), ToolError> {
    // Every command with a policy is looked up, so that a write asked of a
    // read-only server says how to allow it.
    let Some((command, policy)) = tool_commands(true).find(|(c, _)| c.name == name) else {
        return Err(format!("giong mcp has no tool {name:?}").into());
    };
    let line = arguments(command, args).map_err(|message| ToolError {
        message,
        usage: Some(command.usage),
    })?;
    let words: Vec<&str> = line.words.iter().map(String::as_str).collect();
    let shown = std::iter::once(command.name)
        .chain(words.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    match (policy.access)(&words, &line.set) {
        Access::Read => {}
        Access::Write if writes => {}
        Access::Write => {
            return Err(format!(
                "giong mcp was started read-only, and giong {shown} changes the project: tell \
                 the person to run it, or to restart giong mcp with --allow-writes"
            )
            .into())
        }
        Access::Never => {
            return Err(format!(
                "giong {shown} with these options is never run as a tool (it can destroy data \
                 or reveal secrets: {}); tell the person to run it themselves",
                policy.never
            )
            .into())
        }
    }
    let mut argv = vec![command.name.to_string(), "--json".to_string()];
    argv.extend(line.words);
    argv.extend(line.flags);
    if !line.passthrough.is_empty() {
        argv.push("--".into());
        argv.extend(line.passthrough);
    }
    Ok((command, argv))
}

/// A tool call's arguments, read: the words after the command, the flags
/// as giong takes them (`--name` or `--name=value`) and the names of those
/// set, and what goes after `--`.
struct Line {
    words: Vec<String>,
    flags: Vec<String>,
    set: Vec<&'static str>,
    passthrough: Vec<String>,
}

/// Reads a tool call's arguments against the command's flags.
fn arguments(command: &'static Command, args: &Map) -> Result<Line, String> {
    let mut line = Line {
        words: Vec::new(),
        flags: Vec::new(),
        set: Vec::new(),
        passthrough: Vec::new(),
    };
    for (key, value) in args {
        match key.as_str() {
            "dir" => {}
            // `code` names the one word explain takes, the way agents
            // often pass it.
            "code" if command.name == "explain" => {
                let w = value.as_str().ok_or("code must be a string")?;
                if w.starts_with('-') {
                    return Err(format!("{w:?} is a flag, not a code"));
                }
                line.words.push(w.to_string());
            }
            "words" => {
                let given = value
                    .as_array()
                    .ok_or("words must be an array of strings")?;
                for w in given {
                    let w = w.as_str().ok_or("words must be an array of strings")?;
                    if w.starts_with('-') {
                        return Err(format!("{w:?} is a flag, not a word"));
                    }
                    line.words.push(w.to_string());
                }
            }
            "passthrough" if command.usage.contains("-- ") => {
                let items = value
                    .as_array()
                    .ok_or("passthrough must be an array of strings")?;
                for p in items {
                    line.passthrough.push(
                        p.as_str()
                            .ok_or("passthrough must be an array of strings")?
                            .to_string(),
                    );
                }
            }
            flag => {
                let Some(f) = command.flags.iter().find(|f| f.name == flag) else {
                    let mut why = format!("giong {} has no option {flag:?}", command.name);
                    if command.max_words > 0 {
                        why += "; the words after the command go in \"words\", an array of \
                                strings (see the tool's input schema)";
                    }
                    return Err(why);
                };
                match (f.kind, value) {
                    (Kind::Switch, Value::Bool(true)) => line.flags.push(format!("--{flag}")),
                    (Kind::Switch, Value::Bool(false) | Value::Null) => continue,
                    (Kind::Value, Value::String(v)) => line.flags.push(format!("--{flag}={v}")),
                    (Kind::Value, Value::Number(n)) => line.flags.push(format!("--{flag}={n}")),
                    (Kind::Value, Value::Null) => continue,
                    _ => return Err(format!("{flag} has the wrong type")),
                }
                line.set.push(f.name);
            }
        }
    }
    Ok(line)
}

fn dev_status(dir: Option<PathBuf>) -> Value {
    let dir = dir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let root = crate::project::find_manifest_dir(&dir).unwrap_or(dir);
    let doc = match crate::state::read_to_string(&crate::state::dir(&root).join("dev.json"))
        .ok()
        .and_then(|t| giong_json::parse(&t).ok())
    {
        // A giong dev that was killed leaves its file behind.
        Some(v) if super::dev::is_runner(v["pid"].as_u64(), &v["pid_started"]) => {
            json!({"running": true, "dev": v})
        }
        Some(_) => json!({"running": false,
                          "hint": "the last giong dev here was stopped: start it again with giong dev --background"}),
        None => json!({"running": false,
                       "hint": "giong dev is not running in this project: start it with giong dev --background"}),
    };
    json!({"content": [{"type": "text", "text": doc.to_string()}], "structuredContent": doc, "isError": false})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handshake_and_the_tool_list() {
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t"}}}), false)
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            false
        )
        .is_none());
        let list = handle(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            true,
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"doctor") && names.contains(&"check") && names.contains(&"dev_status")
        );
        assert!(names.contains(&"dev") && !names.contains(&"mcp"));
        assert!(!names.contains(&"dashboard"), "it serves until stopped");
        assert!(names.contains(&"record") && names.contains(&"openapi"));
        let clean = &list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "clean")
            .unwrap()["inputSchema"];
        assert_eq!(clean["properties"]["all"]["type"], "boolean");
        assert_eq!(clean["properties"]["days"]["type"], "string");
        let bad = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "nope"}), false).unwrap();
        assert_eq!(bad["error"]["code"], -32601);
    }

    #[test]
    fn bad_arguments_are_refused_before_running() {
        assert!(call("clean", &json!({"bogus": true}), true).is_err());
        assert!(call("clean", &json!({"all": "yes"}), true).is_err());
        assert!(call("explain", &json!({"words": ["--all"]}), true).is_err());
        assert!(call("nope", &json!({}), true).is_err());
        assert!(call("dev", &json!({}), true).is_err());
        // No passthrough where the command takes none.
        assert!(call("clean", &json!({"passthrough": ["--all"]}), true).is_err());
    }

    fn line(name: &str, args: Value, writes: bool) -> Result<Vec<String>, String> {
        let Value::Object(m) = args else {
            panic!("an object")
        };
        command_line(name, &m, writes)
            .map(|(_, argv)| argv)
            .map_err(|e| e.message)
    }

    /// Agents pass explain's code by name: it is the one word explain takes.
    #[test]
    fn explain_takes_its_code_by_name() {
        let by_word = line("explain", json!({"words": ["GIONG-E5009"]}), false).unwrap();
        let by_name = line("explain", json!({"code": "GIONG-E5009"}), false).unwrap();
        assert_eq!(by_word, by_name);
        assert_eq!(by_name, ["explain", "--json", "GIONG-E5009"]);
        assert!(line("explain", json!({"code": "--all"}), false).is_err());
        assert!(line("explain", json!({"code": 5009}), false).is_err());
        // Only explain: another command's unknown option says where words go.
        let e = line("dev", json!({"args": ["logs"]}), false).unwrap_err();
        assert!(e.contains("\"words\""), "{e}");
        let e = line("dev", json!({"code": "x"}), false).unwrap_err();
        assert!(e.contains("no option \"code\""), "{e}");
    }

    /// The tool list every session loads holds the summary and the limits;
    /// the usage comes with an error about the arguments.
    #[test]
    fn descriptions_are_short_and_the_usage_comes_with_an_error() {
        for writes in [false, true] {
            for t in tools(writes) {
                let name = t["name"].as_str().unwrap();
                let text = t["description"].as_str().unwrap();
                if let Some(c) = COMMANDS.iter().find(|c| c.name == name) {
                    assert!(
                        text.ends_with(&format!("Run `giong {name} --help` for details.")),
                        "{text}"
                    );
                    assert!(!text.contains(c.usage), "{name}: the usage is in the list");
                }
            }
        }
        let e = handle(
            &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": {"name": "clean", "arguments": {"bogus": true}}}),
            true,
        )
        .unwrap();
        assert_eq!(e["error"]["code"], -32602);
        assert_eq!(
            e["error"]["data"]["usage"],
            super::super::clean::COMMAND.usage
        );
        // A tool that does not exist has no usage to give.
        let e = handle(
            &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": {"name": "nope", "arguments": {}}}),
            true,
        )
        .unwrap();
        assert!(e["error"].get("data").is_none(), "{e}");
    }

    #[test]
    fn a_flags_schema_description_leaves_out_its_default() {
        assert_eq!(
            short("seconds measured per round (default 10)"),
            "seconds measured per round"
        );
        assert_eq!(
            short("WORKERS for the service (default: unset, one worker per core)"),
            "WORKERS for the service"
        );
        assert_eq!(
            short("rounds (default 1 (or 5) with --against), then more (see x)"),
            "rounds, then more (see x)"
        );
        assert_eq!(
            short("an aside (default that never closes"),
            "an aside (default that never closes"
        );
        assert_eq!(short("no aside"), "no aside");
    }

    fn names(writes: bool) -> Vec<String> {
        tools(writes)
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn tool(writes: bool, name: &str) -> Value {
        tools(writes)
            .into_iter()
            .find(|t| t["name"] == name)
            .unwrap()
    }

    #[test]
    fn the_tools_only_read_unless_writes_are_allowed() {
        // fix has no read-only use: listed only with --allow-writes.
        let ro = names(false);
        assert!(ro.contains(&"doctor".into()) && ro.contains(&"clean".into()));
        for t in tools(false) {
            assert_eq!(t["annotations"]["readOnlyHint"], true, "{}", t["name"]);
            assert_eq!(t["annotations"]["destructiveHint"], false, "{}", t["name"]);
        }
        let clean = tool(true, "clean");
        assert_eq!(clean["annotations"]["readOnlyHint"], false);
        assert_eq!(clean["annotations"]["destructiveHint"], true);
        assert_eq!(tool(true, "doctor")["annotations"]["readOnlyHint"], true);
        assert!(tool(false, "clean")["description"]
            .as_str()
            .unwrap()
            .contains("--allow-writes"));
        // Read-only: a write is refused before anything runs, and says how
        // to allow it.
        let e = call("clean", &json!({}), false).unwrap_err().message;
        assert!(e.contains("--allow-writes"), "{e}");
        // Never, whatever the mode.
        let e = call("clean", &json!({"all": true}), true)
            .unwrap_err()
            .message;
        assert!(e.contains("never"), "{e}");
    }

    #[test]
    fn destructive_uses_and_secrets_are_never_tools() {
        let access = |name: &str, words: &[&str], flags: &[&str]| {
            (policy(name).unwrap().access)(words, flags)
        };
        assert_eq!(access("db", &["reset"], &["yes"]), Access::Never);
        assert_eq!(access("db", &["down"], &["volumes"]), Access::Never);
        assert_eq!(access("db", &["down"], &[]), Access::Never);
        assert_eq!(access("db", &[], &[]), Access::Never);
        assert_eq!(access("db", &["status"], &[]), Access::Read);
        assert_eq!(access("db", &["migrate"], &[]), Access::Write);
        assert_eq!(access("env", &["get"], &[]), Access::Never);
        assert_eq!(access("env", &[], &["reveal"]), Access::Never);
        assert_eq!(access("env", &["show"], &["reveal"]), Access::Never);
        assert_eq!(access("env", &[], &[]), Access::Read);
        assert_eq!(access("env", &["check"], &[]), Access::Read);
        assert_eq!(access("env", &["init"], &[]), Access::Write);
        assert_eq!(access("clean", &[], &["all"]), Access::Never);
        assert_eq!(access("clean", &[], &["dry-run"]), Access::Read);
        assert_eq!(access("clean", &[], &["days"]), Access::Write);
        assert_eq!(access("record", &["show"], &[]), Access::Read);
        assert_eq!(access("record", &["save"], &[]), Access::Write);
        assert_eq!(access("record", &["drop"], &[]), Access::Never);
        assert_eq!(access("image", &[], &["push"]), Access::Never);
        assert_eq!(access("upgrade", &[], &["self"]), Access::Never);
        assert_eq!(access("upgrade", &[], &["self", "dry-run"]), Access::Never);
        assert_eq!(access("upgrade", &[], &["dry-run"]), Access::Read);
        assert_eq!(access("upgrade", &[], &["to"]), Access::Write);
        assert_eq!(access("openapi", &[], &["out"]), Access::Write);
        assert_eq!(access("bench", &[], &["rate"]), Access::Write);
        assert_eq!(access("dev", &[], &[]), Access::Never);
        assert_eq!(access("dev", &[], &["once"]), Access::Never);
        assert_eq!(access("dev", &[], &["background", "lan"]), Access::Never);
        assert_eq!(access("dev", &[], &["background"]), Access::Write);
        assert_eq!(access("dev", &["status"], &["all"]), Access::Read);
        assert_eq!(access("dev", &["logs"], &["lines"]), Access::Read);
        assert_eq!(access("dev", &["stop"], &[]), Access::Write);
        assert_eq!(access("dev", &["stop"], &["all"]), Access::Never);
        for here in [
            "http://127.0.0.1:8080/users",
            "127.0.0.2:9000",
            "http://[::1]:8080",
            "https://LOCALHOST/",
            "http://u:p@localhost:1",
        ] {
            assert_eq!(access("bench", &[here], &[]), Access::Write, "{here}");
        }
        for away in [
            "https://example.com",
            "http://10.0.0.5:8080",
            "http://localhost.example.com",
            "http://127.0.0.1@example.com/",
            "http://[2001:db8::1]/",
        ] {
            assert_eq!(access("bench", &[away], &[]), Access::Never, "{away}");
        }
        // Commands with no policy are not tools.
        for name in ["new", "ai", "test", "dashboard", "help", "version", "mcp"] {
            assert!(policy(name).is_none(), "{name}");
        }
    }
}
