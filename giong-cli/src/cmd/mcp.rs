//! `giong mcp`: `giong`'s commands as tools for coding agents, over the
//! Model Context Protocol on standard input and output.
//!
//! An agent registers it once (`giong ai init` writes the entry:
//! `{"command": "giong", "args": ["mcp"]}`) and gets one tool per command
//! that has a policy ([`POLICIES`]; `test`, `new`, `add` and `ai` are
//! among those that have none), built from the command's flags and its named parameters ([`PARAMS`]:
//! `code`, `action`, ...; `words` is their older form), which runs `giong
//! <command> --json` and answers with its JSON document. `dev` is a tool
//! for the words that return: `status`, `logs` and `wait` read, and with `--allow-writes`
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
//! in the versions [`VERSIONS`] lists. Up to 2025-06-18 a client begins with
//! `initialize` and gets the version it asks for ([`handle`]). 2026-07-28 has
//! no handshake: every request names the version in `params._meta`, which is
//! how the two are told apart ([`stateless`]).

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command as Process, Stdio};

use giong_json::{json, Map, Value};

use super::{Command, COMMANDS};
use crate::args::{Args, Flag, Kind};
use crate::buildbox::NO_SANDBOX;
use crate::code::Code;
use crate::report::{Failure, Report};

pub const COMMAND: Command = Command {
    name: "mcp",
    summary: "serve giong's commands as tools to coding agents (MCP over stdio)",
    usage: "giong mcp [--allow-writes]\n\n\
            Speaks the Model Context Protocol on standard input and output: one tool per giong \
            command (doctor, check, explain, clean, ...), each answering with the command's JSON \
            document (dev: status, wait and logs of the project's giong dev). Register it with your agent: \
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

/// The newest version with an `initialize` handshake.
const PROTOCOL: &str = "2025-06-18";

/// The version without one.
const STATELESS: &str = "2026-07-28";

/// Every version served, newest first.
const VERSIONS: &[&str] = &[STATELESS, PROTOCOL, "2025-03-26", "2024-11-05"];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

/// How long a client may keep the tool list, in milliseconds: it is fixed
/// while the server runs, and an updated giong serves another one.
const TTL_MS: u64 = 5 * 60 * 1000;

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
/// project, `add` ends with lines to put into the code by hand, and `test`
/// runs the project's code: none is a tool. A thread that adds a command
/// adds its policy here, or it is not served.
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
        reads: "status (what giong dev serves, its last build), wait (returns once the build of \
                the files as they are now serves or has failed) and logs (the service's output)",
        writes: "--background starts the project's giong dev and returns once it serves on \
                 localhost (it rebuilds on every save); stop stops it and what giong started for \
                 the project, data kept",
        never: "giong dev in the foreground or with --once, and logs --follow (they do not \
                return), --lan, stop --all",
        destructive: false,
        idempotent: true,
        access: |words, flags| {
            if flags.contains(&"lan") || flags.contains(&"once") {
                return Access::Never;
            }
            match words.first().copied() {
                Some("logs") if flags.contains(&"follow") => Access::Never,
                Some("status" | "wait" | "logs") => Access::Read,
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

/// A parameter that stands for words after the command (after the
/// action), such as `code` for `giong explain <code>`.
pub struct Named {
    pub name: &'static str,
    /// Several words (an array of strings) rather than one (a string).
    pub many: bool,
    pub description: &'static str,
}

/// The named parameters of a tool, which take the place of its `words`:
/// `action` is the first word, one of `actions`, and `named` the words
/// after it, in order. `words` is still taken as an older form of the same
/// (not with them). Tools not listed take their words as `words`.
pub struct Params {
    pub tool: &'static str,
    /// The subcommands, as `action` (empty: the tool has none).
    pub actions: &'static [&'static str],
    pub named: &'static [Named],
    /// The parameters the schema says are required.
    pub required: &'static [&'static str],
    /// The flags whose value is a whole number.
    pub integers: &'static [&'static str],
}

pub const PARAMS: &[Params] = &[
    Params {
        tool: "explain",
        actions: &[],
        named: &[Named {
            name: "code",
            many: false,
            description: "the code: GIONG-E5009, E5009, or a compiler code such as E0425",
        }],
        required: &["code"],
        integers: &[],
    },
    Params {
        tool: "dev",
        // `wait` is giong dev's word for waiting until the build of the
        // current files serves or fails.
        actions: &["status", "logs", "stop", "wait"],
        named: &[],
        required: &[],
        integers: &["lines"],
    },
    Params {
        tool: "db",
        actions: &["up", "down", "status", "new", "migrate", "reset"],
        named: &[Named {
            name: "name",
            many: false,
            description: "new: the migration's name",
        }],
        required: &[],
        integers: &[],
    },
    Params {
        tool: "env",
        actions: &["show", "check", "init", "get"],
        named: &[],
        required: &[],
        integers: &[],
    },
    Params {
        tool: "record",
        actions: &["list", "show", "save", "replay"],
        named: &[Named {
            name: "exchanges",
            many: true,
            description:
                "show: one exchange number; save: numbers, ranges such as 3-7, last or all",
        }],
        required: &[],
        integers: &[],
    },
    Params {
        tool: "cache",
        actions: &["status", "share", "fill", "gc"],
        named: &[Named {
            name: "dirs",
            many: true,
            description: "share: directories to share every cargo project under",
        }],
        required: &[],
        integers: &[],
    },
];

fn params(tool: &str) -> Option<&'static Params> {
    PARAMS.iter().find(|p| p.tool == tool)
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
    let mut stdin = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    let mut line = Vec::new();
    // Bytes, not `lines()`: a line that is not UTF-8 is answered as any
    // other that is no JSON, and does not end the server.
    while stdin.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = std::mem::take(&mut line);
        if text.trim_ascii().is_empty() {
            continue;
        }
        let replies = match giong_json::parse_bytes(&text) {
            Ok(msg) => answer(&msg, writes),
            Err(e) => vec![error(Value::Null, -32700, &format!("not JSON: {e}"))],
        };
        let sent = replies
            .iter()
            .try_for_each(|reply| writeln!(out, "{reply}"))
            .and_then(|()| out.flush());
        if sent.is_err() {
            break;
        }
    }
    // The client closed the connection: nothing to print.
    Ok(Report::new("mcp").quiet())
}

/// The messages to send back for one line of input, in whichever version of
/// the protocol it is in.
fn answer(msg: &Value, writes: bool) -> Vec<Value> {
    let claimed = |m: &Value| m["params"]["_meta"][META_VERSION].clone();
    if let Value::Array(batch) = msg {
        if batch.iter().any(|m| claimed(m) == STATELESS) {
            let why = format!("MCP {STATELESS} has no batches: send one message per line");
            return vec![without_id(error(Value::Null, -32600, &why))];
        }
        let replies: Vec<Value> = batch.iter().filter_map(|m| handle(m, writes)).collect();
        return if replies.is_empty() {
            vec![]
        } else {
            vec![Value::Array(replies)]
        };
    }
    let id = match msg.get("id") {
        Some(id) if !claimed(msg).is_null() => id.clone(),
        // A notification, or a client that begins with a handshake.
        _ => return handle(msg, writes).into_iter().collect(),
    };
    if !matches!(id, Value::String(_) | Value::Number(_)) {
        let why = "id must be a string or a number";
        return vec![without_id(error(id, -32600, why))];
    }
    match claimed(msg).as_str() {
        Some(STATELESS) => stateless(id, msg, writes),
        Some(known) if VERSIONS.contains(&known) => handle(msg, writes).into_iter().collect(),
        Some(unknown) => {
            let mut e = error(id, -32022, "unsupported protocol version");
            e["error"]["data"] = json!({"supported": VERSIONS, "requested": unknown});
            vec![e]
        }
        None => {
            let why = format!("_meta: {META_VERSION} must be a string");
            vec![error(id, -32602, &why)]
        }
    }
}

/// Answers a request of a client of [`STATELESS`].
fn stateless(id: Value, msg: &Value, writes: bool) -> Vec<Value> {
    if !msg["params"]["_meta"][META_CAPABILITIES].is_object() {
        let why =
            format!("every request of MCP {STATELESS} needs {META_CAPABILITIES} in params._meta");
        return vec![error(id, -32602, &why)];
    }
    let mut acknowledged = None;
    let mut result = match msg["method"].as_str().unwrap_or("") {
        "server/discover" => json!({
            "supportedVersions": VERSIONS,
            "capabilities": {"tools": {"listChanged": false}},
            "instructions": instructions(writes),
            "ttlMs": TTL_MS,
            "cacheScope": "public",
        }),
        "tools/list" => json!({
            "tools": tools(writes),
            "ttlMs": TTL_MS,
            "cacheScope": "public",
        }),
        "tools/call" => match call_tool(msg, writes) {
            Ok(result) => result,
            Err(why) => return vec![refused(id, why)],
        },
        // Nothing a client can listen for changes while the server runs:
        // it is told so, and that this is all.
        "subscriptions/listen" => {
            if !msg["params"]["notifications"].is_object() {
                let why = "subscriptions/listen needs a notifications object";
                return vec![error(id, -32602, why)];
            }
            let mut first = json!({
                "jsonrpc": "2.0",
                "method": "notifications/subscriptions/acknowledged",
                "params": {"_meta": {}, "notifications": {}},
            });
            first["params"]["_meta"][META_SUBSCRIPTION] = id.clone();
            acknowledged = Some(first);
            json!({})
        }
        other => return vec![no_method(id, other)],
    };
    result["resultType"] = "complete".into();
    result["_meta"] = json!({});
    result["_meta"][META_SERVER] = server_info();
    if acknowledged.is_some() {
        result["_meta"][META_SUBSCRIPTION] = id.clone();
    }
    acknowledged.into_iter().chain([ok(id, result)]).collect()
}

/// `e` for a request whose id is not known: [`STATELESS`] has no null ids.
fn without_id(mut e: Value) -> Value {
    if let Some(e) = e.as_object_mut() {
        e.remove("id");
    }
    e
}

fn server_info() -> Value {
    json!({"name": "giong", "version": env!("CARGO_PKG_VERSION")})
}

/// What the server tells a model about its tools.
fn instructions(writes: bool) -> &'static str {
    if writes {
        "giong's commands as tools. Each answers with the command's JSON \
                        document: findings carry a GIONG-E code, a fix and, when giong fix can apply \
                        it, edits. Pass `dir` to run in a project other than the current directory. \
                        Writes are allowed (dev --background and dev stop, clean, fix, env init, \
                        db up/migrate/new, record save, bench, image, upgrade); db reset, db \
                        down, clean --all, upgrade --self and secrets are not tools: ask the person to run them. To run the \
                        service: dev with background once (it serves on localhost and rebuilds on \
                        every save), then after each edit dev wait (it returns once the build of \
                        the files serves or has failed), dev status and dev logs; dev stop when \
                        done. Not cargo \
                        run, a release build or a container."
    } else {
        "giong's commands as tools. Each answers with the command's JSON \
                        document: findings carry a GIONG-E code, a fix and, when giong fix can apply \
                        it, edits. Pass `dir` to run in a project other than the current directory. \
                        The tools only read: for a change (giong fix, clean, env init, db up, ...) \
                        tell the person the command, or ask them to restart giong mcp with \
                        --allow-writes. The service runs under one giong dev per project (the \
                        person starts it with giong dev --background): after an edit, dev wait \
                        returns once the build of the files serves or has failed; read it with dev \
                        status and dev logs; do not start another with cargo run or a container."
    }
}

/// The result of a `tools/call` message.
fn call_tool(msg: &Value, writes: bool) -> Result<Value, ToolError> {
    let name = msg["params"]["name"].as_str().unwrap_or("");
    call(name, &msg["params"]["arguments"], writes)
}

/// The answer to a call that was not run.
fn refused(id: Value, why: ToolError) -> Value {
    let mut e = error(id, -32602, &why.message);
    if let Some(usage) = why.usage {
        e["error"]["data"] = json!({"code": Code::USAGE.to_string(), "usage": usage});
    }
    e
}

fn no_method(id: Value, method: &str) -> Value {
    error(id, -32601, &format!("giong mcp has no method {method:?}"))
}

/// The answer to one message of a client that begins with a handshake;
/// `None` for a notification. `writes`: the server was started with
/// `--allow-writes`.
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
                    "serverInfo": server_info(),
                    "instructions": instructions(writes),
                }),
            )
        }
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({"tools": tools(writes)})),
        "tools/call" => match call_tool(msg, writes) {
            Ok(result) => ok(id, result),
            Err(why) => refused(id, why),
        },
        other => no_method(id, other),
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
            let named = params(c.name);
            if let Some(n) = named {
                if !n.actions.is_empty() {
                    props.insert("action", json!({"type": "string", "enum": n.actions}));
                }
                for w in n.named {
                    let schema = if w.many {
                        json!({"type": "array", "items": {"type": "string"}, "description": w.description})
                    } else {
                        json!({"type": "string", "description": w.description})
                    };
                    props.insert(w.name, schema);
                }
            }
            for f in options(c) {
                let ty = match f.kind {
                    Kind::Switch => "boolean",
                    Kind::Value if named.is_some_and(|n| n.integers.contains(&f.name)) => "integer",
                    Kind::Value => "string",
                };
                props.insert(f.name.to_string(), json!({"type": ty, "description": short(f.help)}));
            }
            if c.max_words > 0 {
                let what = if named.is_some() {
                    "deprecated: use the named parameters"
                } else {
                    "the words after the command"
                };
                props.insert("words",
                    json!({"type": "array", "items": {"type": "string"}, "maxItems": c.max_words,
                           "description": what}),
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
            let mut schema = json!({"type": "object", "properties": props, "additionalProperties": false});
            if let Some(n) = named.filter(|n| !n.required.is_empty()) {
                schema["required"] = json!(n.required);
            }
            json!({
                "name": c.name,
                "title": format!("giong {}", c.name),
                "description": description(c, p, writes),
                "inputSchema": schema,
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
            the last build, why nothing serves (failure), the last panics and 5xx with their \
            cause (recent_errors) and the log file, as .giong/dev.json keeps them. The dev tool \
            with action \"status\" says the same with findings.",
        "inputSchema": {"type": "object", "properties": {
            "dir": {"type": "string", "description": DIR}
        }, "additionalProperties": false},
        "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true,
                        "openWorldHint": false},
    }));
    out
}

/// The schema's description of `dir`, which every tool takes (the
/// server's instructions say that the default is the current directory).
const DIR: &str = "the project directory";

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
        None | Some(Value::Null) => None,
        // A model fills in a parameter it does not need this way.
        Some(Value::String(d)) if d.is_empty() => None,
        Some(Value::String(d)) => Some(PathBuf::from(d)),
        Some(_) => return Err("dir must be a string".into()),
    };
    // Said here: a program started in a directory that is not there fails
    // with "No such file or directory", as if giong itself were missing.
    if let Some(d) = dir.as_ref().filter(|d| !d.is_dir()) {
        return Err(format!(
            "dir {:?} is not a directory here: give the path of the project's directory",
            d.display().to_string()
        )
        .into());
    }
    if name == "dev_status" {
        return Ok(dev_status(dir));
    }
    let (command, argv) = command_line(name, args, writes)?;
    let exe = crate::project::this_giong().map_err(|e| format!("giong cannot find itself: {e}"))?;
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
               "error": {"message": crate::build::plain(String::from_utf8_lossy(&out.stderr).trim())}})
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
    // It hands the machine's secrets to every build script: for a person.
    if line.set.contains(&NO_SANDBOX.name) {
        return Err(
            "--no-sandbox is never given as a tool (build scripts and macros then get the \
             network and your secrets); tell the person to run it themselves"
                .into(),
        );
    }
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

/// Reads a tool call's arguments against the command's flags and named
/// parameters.
fn arguments(command: &'static Command, args: &Map) -> Result<Line, String> {
    let named = params(command.name);
    let mut line = Line {
        words: Vec::new(),
        flags: Vec::new(),
        set: Vec::new(),
        passthrough: Vec::new(),
    };
    let mut action: Option<String> = None;
    let mut after: Vec<(usize, Vec<String>)> = Vec::new();
    let mut old_words = false;
    for (key, value) in args {
        match key.as_str() {
            "dir" => {}
            "action" if named.is_some_and(|n| !n.actions.is_empty()) => {
                let actions = named.map_or(&[][..], |n| n.actions);
                let a = value
                    .as_str()
                    .filter(|a| actions.contains(a))
                    .ok_or_else(|| format!("action must be one of {}", actions.join(", ")))?;
                action = Some(a.to_string());
            }
            "words" => {
                old_words = true;
                line.words.extend(strings(value, "words")?);
            }
            "passthrough" if command.usage.contains("-- ") => {
                line.passthrough.extend(strings(value, "passthrough")?);
            }
            key if named.is_some_and(|n| n.named.iter().any(|w| w.name == key)) => {
                let n = named.map_or(&[][..], |n| n.named);
                let i = n.iter().position(|w| w.name == key).unwrap_or(0);
                // Where several words may go, one alone is taken too,
                // and a number as its digits ("exchanges": 3).
                let given = match (value, word(value), n[i].many) {
                    (Value::String(w), _, _) => vec![w.clone()],
                    (_, Some(w), true) => vec![w],
                    (_, None, true) => strings(value, key)?,
                    (_, _, false) => return Err(format!("{key} must be a string")),
                };
                after.push((i, given));
            }
            flag => {
                let Some(f) = command.flags.iter().find(|f| f.name == flag) else {
                    return Err(no_option(command, flag));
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
    if old_words && (action.is_some() || !after.is_empty()) {
        return Err(
            "give the named parameters or \"words\" (their older form), not both".to_string(),
        );
    }
    if action.is_none() && named.is_some_and(|n| !n.actions.is_empty()) {
        if let Some((i, _)) = after.first() {
            let name = named.map_or("", |n| n.named[*i].name);
            return Err(format!("{name} goes with an action"));
        }
    }
    after.sort_by_key(|(i, _)| *i);
    line.words.extend(action);
    line.words.extend(after.into_iter().flat_map(|(_, w)| w));
    if let Some(w) = line.words.iter().find(|w| w.starts_with('-')) {
        return Err(format!("{w:?} is a flag, not a word"));
    }
    Ok(line)
}

/// A string, or a number as its digits.
fn word(value: &Value) -> Option<String> {
    match value {
        Value::String(w) => Some(w.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// An array of strings, for `key`.
fn strings(value: &Value, key: &str) -> Result<Vec<String>, String> {
    let why = || format!("{key} must be an array of strings");
    value
        .as_array()
        .ok_or_else(why)?
        .iter()
        .map(|w| w.as_str().map(str::to_string).ok_or_else(why))
        .collect()
}

/// The flags that a tool has: `--no-sandbox` is for a person.
fn options(command: &Command) -> impl Iterator<Item = &'static Flag> {
    let flags: &'static [Flag] = command.flags;
    flags.iter().filter(|f| f.name != NO_SANDBOX.name)
}

/// Why `flag` is refused, with the parameters the tool takes.
fn no_option(command: &Command, flag: &str) -> String {
    let mut takes: Vec<&str> = Vec::new();
    if let Some(n) = params(command.name) {
        if !n.actions.is_empty() {
            takes.push("action");
        }
        takes.extend(n.named.iter().map(|w| w.name));
    } else if command.max_words > 0 {
        takes.push("words");
    }
    takes.extend(options(command).map(|f| f.name));
    if command.usage.contains("-- ") {
        takes.push("passthrough");
    }
    takes.push("dir");
    format!(
        "giong {} has no option {flag:?}; the tool takes {}",
        command.name,
        takes.join(", ")
    )
}

fn dev_status(dir: Option<PathBuf>) -> Value {
    let dir = dir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let root = super::devctl::runner_above(&dir).or_else(|| crate::service::served_from(&dir));
    if let Some(root) = &root {
        super::devctl::let_the_log_arrive(root);
    }
    let state =
        |r: PathBuf| super::devctl::read_state(&r).map(|v| (super::dev::runs_here(&r, &v), v));
    let doc = match root.and_then(state) {
        Some((true, v)) => json!({"running": true, "dev": v}),
        // A giong dev that was killed leaves its file behind.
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

    /// An agent may ask for the build sandbox, not take a build out of it.
    #[test]
    fn no_tool_builds_without_the_sandbox() {
        for name in ["check", "dev", "fix", "bench", "image"] {
            let with = |flag: &str| {
                let mut args = Map::new();
                args.insert(flag, json!(true));
                if name == "dev" {
                    args.insert("background", json!(true));
                }
                line(name, Value::Object(args), true)
            };
            assert!(with("sandbox").unwrap().contains(&"--sandbox".to_string()));
            let e = with("no-sandbox").unwrap_err();
            assert!(e.contains("--no-sandbox is never given as a tool"), "{e}");
            let props = &tool(true, name)["inputSchema"]["properties"];
            assert!(props["no-sandbox"].is_null(), "{props}");
            assert_eq!(props["sandbox"]["type"], "boolean");
            let e = with("sandboxed").unwrap_err();
            assert!(
                e.contains("sandbox") && !e.contains("no-sandbox"),
                "it is offered nowhere: {e}"
            );
        }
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
        // Only explain: another command's unknown option says what the tool
        // takes.
        let e = line("dev", json!({"args": ["logs"]}), false).unwrap_err();
        assert!(e.contains("the tool takes action, "), "{e}");
        let e = line("clean", json!({"args": ["x"]}), false).unwrap_err();
        assert!(e.contains("the tool takes words, "), "{e}");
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

    /// The named parameters make the command line the words made, and the
    /// words are still taken alone.
    #[test]
    fn named_parameters_stand_for_the_words() {
        let same = |named: Value, words: Value, argv: &[&str]| {
            let by_name = line(argv[0], named, true).unwrap();
            assert_eq!(by_name, argv);
            assert_eq!(line(argv[0], words, true).unwrap(), argv);
        };
        same(
            json!({"action": "logs", "lines": 5}),
            json!({"words": ["logs"], "lines": "5"}),
            &["dev", "--json", "logs", "--lines=5"],
        );
        same(
            json!({"action": "status", "all": true}),
            json!({"words": ["status"], "all": true}),
            &["dev", "--json", "status", "--all"],
        );
        same(
            json!({"name": "add_age", "action": "new"}),
            json!({"words": ["new", "add_age"]}),
            &["db", "--json", "new", "add_age"],
        );
        same(
            json!({"action": "init"}),
            json!({"words": ["init"]}),
            &["env", "--json", "init"],
        );
        same(
            json!({"action": "show", "exchanges": 3}),
            json!({"words": ["show", "3"]}),
            &["record", "--json", "show", "3"],
        );
        same(
            json!({"action": "save", "exchanges": ["2", "4-6"], "name": "users"}),
            json!({"words": ["save", "2", "4-6"], "name": "users"}),
            &["record", "--json", "save", "2", "4-6", "--name=users"],
        );
        same(
            json!({"action": "share", "dirs": ["a", "b"]}),
            json!({"words": ["share", "a", "b"]}),
            &["cache", "--json", "share", "a", "b"],
        );
        same(
            json!({"code": "E5000"}),
            json!({"words": ["E5000"]}),
            &["explain", "--json", "E5000"],
        );
        // dev wait reads, as status does.
        assert_eq!(
            line("dev", json!({"action": "wait"}), false).unwrap(),
            ["dev", "--json", "wait"]
        );
        // The policy reads the action as the word it is.
        let e = line("db", json!({"action": "reset", "yes": true}), true).unwrap_err();
        assert!(e.contains("never run as a tool"), "{e}");
        let e = line("env", json!({"action": "get"}), true).unwrap_err();
        assert!(e.contains("never run as a tool"), "{e}");
        let e = line("db", json!({"action": "up"}), false).unwrap_err();
        assert!(e.contains("--allow-writes"), "{e}");
    }

    #[test]
    fn wrong_named_parameters_are_refused_with_the_usage() {
        let e = line("dev", json!({"action": "restart"}), true).unwrap_err();
        assert_eq!(e, "action must be one of status, logs, stop, wait");
        assert!(line("dev", json!({"action": 1}), true).is_err());
        let e = line("db", json!({"name": "x"}), true).unwrap_err();
        assert_eq!(e, "name goes with an action");
        assert!(line("db", json!({"action": "new", "name": ["x"]}), true).is_err());
        assert!(line("cache", json!({"action": "share", "dirs": [1]}), true).is_err());
        assert!(line("cache", json!({"action": "share", "dirs": ["--all"]}), true).is_err());
        // explain has no action.
        assert!(line("explain", json!({"action": "x"}), true).is_err());
        // Both forms at once: refused, as a usage error with the usage.
        for both in [
            json!({"action": "logs", "words": ["logs"]}),
            json!({"words": ["status"], "action": "status"}),
        ] {
            let e = line("dev", both, true).unwrap_err();
            assert!(e.contains("not both"), "{e}");
        }
        let e = line(
            "explain",
            json!({"code": "E5000", "words": ["E5000"]}),
            true,
        )
        .unwrap_err();
        assert!(e.contains("not both"), "{e}");
        let e = handle(
            &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                    "params": {"name": "record", "arguments": {"action": "list", "words": ["list"]}}}),
            false,
        )
        .unwrap();
        assert_eq!(e["error"]["code"], -32602);
        assert_eq!(e["error"]["data"]["code"], "GIONG-E5000");
        assert_eq!(
            e["error"]["data"]["usage"],
            super::super::record::COMMAND.usage
        );
    }

    #[test]
    fn the_schema_names_the_parameters() {
        let explain = &tool(false, "explain")["inputSchema"];
        assert_eq!(explain["required"], json!(["code"]));
        assert_eq!(explain["properties"]["code"]["type"], "string");
        let dev = &tool(false, "dev")["inputSchema"];
        assert_eq!(
            dev["properties"]["action"]["enum"],
            json!(["status", "logs", "stop", "wait"])
        );
        assert_eq!(dev["properties"]["lines"]["type"], "integer");
        for (name, actions) in [
            (
                "db",
                json!(["up", "down", "status", "new", "migrate", "reset"]),
            ),
            ("env", json!(["show", "check", "init", "get"])),
            ("record", json!(["list", "show", "save", "replay"])),
            ("cache", json!(["status", "share", "fill", "gc"])),
        ] {
            assert_eq!(
                tool(true, name)["inputSchema"]["properties"]["action"]["enum"],
                actions
            );
        }
        assert_eq!(
            tool(true, "db")["inputSchema"]["properties"]["name"]["type"],
            "string"
        );
        assert_eq!(
            tool(true, "record")["inputSchema"]["properties"]["exchanges"]["type"],
            "array"
        );
        assert_eq!(
            tool(true, "cache")["inputSchema"]["properties"]["dirs"]["type"],
            "array"
        );
        // words: still in the schema (an older client sends it), required
        // nowhere, and marked as the older form where named ones exist.
        for t in tools(true) {
            let schema = &t["inputSchema"];
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            assert!(!required.contains(&json!("words")), "{t}");
            let words = &schema["properties"]["words"];
            if params(t["name"].as_str().unwrap()).is_some() {
                assert!(
                    words["description"]
                        .as_str()
                        .unwrap()
                        .starts_with("deprecated"),
                    "{t}"
                );
            }
        }
        // Every action is a word its command knows (wait comes with giong
        // dev wait), and the policy decides each.
        for p in PARAMS {
            let command = COMMANDS.iter().find(|c| c.name == p.tool).unwrap();
            for a in p.actions {
                assert!(
                    command.usage.contains(&format!("giong {} {a}", p.tool))
                        || command.usage.contains(&format!("giong {} [{a}]", p.tool))
                        || *a == "wait",
                    "{} {a}",
                    p.tool
                );
            }
        }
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
        assert_eq!(access("dev", &["wait"], &["timeout"]), Access::Read);
        assert_eq!(access("dev", &["logs"], &["follow"]), Access::Never);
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
        for name in [
            "new",
            "add",
            "ai",
            "test",
            "dashboard",
            "help",
            "version",
            "mcp",
            "gateway",
            "serve",
        ] {
            assert!(policy(name).is_none(), "{name}");
        }
    }
}
