//! `giong mcp`: the commands as MCP tools over stdio. Agents talk to it
//! without a person watching, so every line on stdout must be a JSON-RPC
//! message, a bad line must not end the session, and a tool's answer must be
//! the same report the command prints with `--json`.

use giong_json::{json, Value};

use crate::harness::*;

/// Commands that are not tools: the server itself, the ones that serve until
/// stopped (`dev`, whose state is the `dev_status` tool, and `dashboard`),
/// and the two about giong itself.
const NOT_TOOLS: &[&str] = &[
    "mcp",
    "dev",
    "dashboard",
    "help",
    "version",
    "new",
    "add",
    "ai",
    "test",
    // They serve until stopped (giong-gateway's command).
    "gateway",
    "serve",
];

/// Commands that only change files, containers or machines: tools only with
/// `giong mcp --allow-writes` (security audit point 3). Others, like
/// `clean`, are listed read-only and refuse their writes.
const WRITE_TOOLS: &[&str] = &["fix", "image", "bench"];

/// Sends `lines` to a fresh `giong mcp` in `dir`, closes its input, and
/// returns every line it printed, each parsed as JSON.
fn session(dir: &std::path::Path, lines: &[String]) -> (Out, Vec<Value>) {
    session_with(dir, &[], lines)
}

fn session_with(dir: &std::path::Path, flags: &[&str], lines: &[String]) -> (Out, Vec<Value>) {
    let mut input = lines.join("\n");
    input.push('\n');
    let mut run = giong(["mcp"]);
    for f in flags {
        run = run.arg(f);
    }
    let out = run
        .dir(dir)
        .stdin(input.into_bytes())
        .timeout(std::time::Duration::from_secs(120))
        .run();
    let msgs = out
        .stdout
        .lines()
        .map(|l| {
            giong_json::parse(l).unwrap_or_else(|e| {
                panic!("a stdout line is not JSON ({e}): {l:?}\n{}", out.dump())
            })
        })
        .collect();
    (out, msgs)
}

fn req(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn initialize() -> String {
    req(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "giong-e2e", "version": "1"}}),
    )
}

fn by_id(msgs: &[Value], id: u64) -> &Value {
    msgs.iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("no answer to request {id}: {msgs:#?}"))
}

#[test]
fn it_initializes_and_lists_a_tool_for_every_command() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-list");
    let (out, msgs) = session(
        dir.path(),
        &[
            initialize(),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
            req(2, "tools/list", json!({})),
        ],
    );
    out.expect_code(0);
    // A notification has no answer: two requests, two messages.
    assert_eq!(msgs.len(), 2, "{msgs:#?}");
    let init = &by_id(&msgs, 1)["result"];
    assert_eq!(init["serverInfo"]["version"], VERSION, "{init:#}");
    assert!(init["protocolVersion"].is_string());

    let tools = by_id(&msgs, 2)["result"]["tools"]
        .as_array()
        .expect("tools/list gives result.tools")
        .clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for c in commands() {
        if !NOT_TOOLS.contains(&c.as_str()) && !WRITE_TOOLS.contains(&c.as_str()) {
            assert!(
                names.contains(&c.as_str()),
                "`giong {c}` is not an MCP tool (tools: {names:?})"
            );
        }
    }
    for t in &tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{t:#}");
        assert!(
            !t["description"].as_str().unwrap_or("").trim().is_empty(),
            "{t:#}"
        );
    }
}

/// A request that names its version itself, as MCP 2026-07-28 has it.
fn stateless(id: u64, version: &str, method: &str, params: Value) -> Value {
    let mut m = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    m["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    m
}

/// MCP 2026-07-28 has no `initialize`: every request names its version, on
/// the same input as the messages of older clients.
#[test]
fn clients_without_a_handshake() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-stateless");
    let message = stateless;
    let new = |id, method: &str, params| message(id, "2026-07-28", method, params);
    let mut bare = new(8, "tools/list", json!({}));
    bare["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let mut null_id = new(12, "tools/list", json!({}));
    null_id["id"] = Value::Null;
    let lines = [
        new(1, "server/discover", json!({})),
        new(2, "tools/list", json!({})),
        new(
            3,
            "tools/call",
            json!({"name": "explain", "arguments": {"code": "E0102"}}),
        ),
        new(4, "tools/call", json!({"name": "no_such_tool"})),
        new(5, "initialize", json!({"protocolVersion": "2026-07-28"})),
        message(6, "2099-01-01", "tools/list", json!({})),
        new(
            7,
            "subscriptions/listen",
            json!({"notifications": {"toolsListChanged": true}}),
        ),
        bare,
        json!([new(9, "tools/list", json!({}))]),
        // The old and the new on one input.
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}),
        message(11, "2025-06-18", "ping", json!({})),
        null_id,
    ]
    .map(|m| m.to_string());
    let (out, msgs) = session(dir.path(), &lines);
    out.expect_code(0);
    // One for each line, and the acknowledgement of request 7.
    assert_eq!(msgs.len(), lines.len() + 1, "{msgs:#?}");

    let server = "io.modelcontextprotocol/serverInfo";
    let found = &by_id(&msgs, 1)["result"];
    assert_eq!(found["supportedVersions"][0], "2026-07-28", "{found:#}");
    assert_eq!(found["_meta"][server]["version"], VERSION);
    assert!(found["capabilities"]["tools"].is_object());
    assert!(!found["instructions"].as_str().unwrap().is_empty());

    let list = &by_id(&msgs, 2)["result"];
    assert_eq!(list["tools"], by_id(&msgs, 10)["result"]["tools"]);
    for result in [found, list] {
        assert_eq!(result["resultType"], "complete");
        assert!(result["ttlMs"].as_u64().is_some());
        assert_eq!(result["cacheScope"], "public");
    }

    let call = &by_id(&msgs, 3)["result"];
    assert_eq!(call["isError"], false, "{call:#}");
    assert_eq!(call["resultType"], "complete");
    assert!(call["ttlMs"].is_null());

    let code = |id| by_id(&msgs, id)["error"]["code"].as_i64();
    assert_eq!(code(4), Some(-32602));
    assert_eq!(code(5), Some(-32601), "the version has no initialize");
    assert_eq!(code(6), Some(-32022));
    let data = &by_id(&msgs, 6)["error"]["data"];
    assert_eq!(data["requested"], "2099-01-01");
    assert_eq!(data["supported"], found["supportedVersions"]);
    assert_eq!(code(8), Some(-32602));
    assert_eq!(by_id(&msgs, 11)["result"], json!({}));

    // Nothing to listen for: said at once, and that this is all.
    let subscription = "io.modelcontextprotocol/subscriptionId";
    let at = msgs.iter().position(|m| m["id"] == 7).unwrap();
    let first = &msgs[at - 1];
    assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(first["params"]["_meta"][subscription], 7);
    assert_eq!(first["params"]["notifications"], json!({}));
    assert_eq!(msgs[at]["result"]["_meta"][subscription], 7);

    // The version has no batches, and no null ids.
    for refused in [&msgs[at + 2], msgs.last().unwrap()] {
        assert_eq!(refused["error"]["code"], -32600, "{refused:#}");
        assert!(!refused.as_object().unwrap().contains_key("id"));
    }
}

/// A client that names its version in each request writes only where the
/// server was started with `--allow-writes`, like one with a handshake.
#[test]
fn a_client_without_a_handshake_needs_allow_writes_too() {
    if !has_command("mcp") || !has_command("env") {
        return;
    }
    let dir = TempDir::new("mcp-stateless-writes");
    new_package(&dir, "mcpsw", "");
    dir.write(".env.example", "PORT=3000\n");
    let made = dir.path().join(".env");
    let init = stateless(
        1,
        "2026-07-28",
        "tools/call",
        json!({"name": "env", "arguments": {"action": "init"}}),
    )
    .to_string();
    let answer = |flags: &[&str]| {
        let (_, msgs) = session_with(dir.path(), flags, std::slice::from_ref(&init));
        by_id(&msgs, 1).clone()
    };

    let m = answer(&[]);
    assert!(
        m["error"].is_object() || m["result"]["isError"] == true,
        "{m:#}"
    );
    assert!(m.to_string().contains("--allow-writes"), "{m:#}");
    assert!(!made.exists(), "a read-only server wrote .env: {m:#}");

    let m = answer(&["--allow-writes"]);
    assert_eq!(m["result"]["isError"], false, "{m:#}");
    assert!(made.exists(), "{m:#}");
}

/// The tool answers with the command's own report, which follows the same
/// contract as `giong <command> --json`.
#[test]
fn a_tool_answers_with_the_commands_report() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-call");
    new_package(&dir, "mcpcall", "");
    let (_, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(
                2,
                "tools/call",
                json!({"name": "explain", "arguments": {"words": ["E5000"]}}),
            ),
            req(3, "tools/call", json!({"name": "doctor", "arguments": {}})),
        ],
    );
    for (id, command) in [(2, "explain"), (3, "doctor")] {
        let r = &by_id(&msgs, id)["result"];
        let text = r["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{command}: no text content: {r:#}"));
        let v: Value = giong_json::parse(text)
            .unwrap_or_else(|e| panic!("{command}: the tool text is not JSON ({e}): {text}"));
        crate::schema::check_report(&v, command)
            .unwrap_or_else(|e| panic!("{command}: {e}\n{text}"));
        // The MCP error flag agrees with the report.
        let is_error = r["isError"].as_bool().unwrap_or(false);
        assert_eq!(is_error, v.get("error").is_some(), "{command}: {r:#}");
    }
}

#[test]
fn bad_input_gets_a_json_rpc_error_and_the_session_goes_on() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-bad");
    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"{}\"}}",
        "x".repeat(1 << 20)
    );
    let (out, msgs) = session(
        dir.path(),
        &[
            initialize(),
            "this is not json".to_string(),
            "{\"jsonrpc\":\"2.0\",\"id\":3,".to_string(),
            req(4, "no/such/method", json!({})),
            req(
                5,
                "tools/call",
                json!({"name": "no-such-tool", "arguments": {}}),
            ),
            req(
                6,
                "tools/call",
                json!({"name": "explain", "arguments": {"no_such_option": true}}),
            ),
            huge,
            req(7, "tools/list", json!({})),
        ],
    );
    out.expect_code(0);
    assert!(!out.stderr.contains("panicked"), "{}", out.dump());
    let parse_errors = msgs.iter().filter(|m| m["error"]["code"] == -32700).count();
    assert!(
        parse_errors >= 2,
        "two broken lines, {parse_errors} parse errors: {msgs:#?}"
    );
    assert_eq!(by_id(&msgs, 4)["error"]["code"], -32601);
    for id in [5, 6] {
        let m = by_id(&msgs, id);
        assert!(
            m.get("error").is_some() || m["result"]["isError"] == true,
            "request {id} was not refused: {m:#}"
        );
    }
    assert!(by_id(&msgs, 9).get("error").is_some());
    // Still answering after all that.
    assert!(by_id(&msgs, 7)["result"]["tools"].is_array());
}

/// `giong mcp` speaks JSON-RPC on stdout, so `--json` cannot apply: it is a
/// usage error, not a silent exit 0 with nothing printed.
#[test]
fn json_is_refused_with_a_usage_error() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-json");
    let out = giong(["mcp", "--json"])
        .dir(dir.path())
        .stdin(Vec::new())
        .run();
    let v = out.report("mcp");
    assert_eq!(v["error"]["code"], "GIONG-E5000", "{}", out.dump());
}

/// Security point 3: an agent with `giong mcp` and no person watching gets
/// read-only tools by default. Commands that write, build images or load a
/// server need `--allow-writes`, and every tool says what it does with MCP's
/// annotations.
#[test]
fn the_default_tools_are_read_only_and_say_so() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-readonly");
    let (out, msgs) = session(dir.path(), &[initialize(), req(2, "tools/list", json!({}))]);
    out.expect_code(0);
    let tools = by_id(&msgs, 2)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    for t in &tools {
        let name = t["name"].as_str().unwrap();
        assert!(
            !WRITE_TOOLS.contains(&name),
            "`{name}` is a tool without --allow-writes"
        );
        assert_eq!(
            t["annotations"]["readOnlyHint"], true,
            "`{name}` is not marked read-only: {t:#}"
        );
        for hint in ["destructiveHint", "idempotentHint"] {
            assert!(
                t["annotations"][hint].is_boolean(),
                "`{name}` has no {hint}: {t:#}"
            );
        }
    }
}

/// Security point 3: a write on a read-only server is refused with the way
/// to allow it, and what destroys data is refused even with
/// `--allow-writes`. Nothing is deleted either way.
#[test]
fn writes_need_allow_writes_and_destruction_is_never_a_tool() {
    if !has_command("mcp") || !has_command("clean") {
        return;
    }
    let dir = TempDir::new("mcp-writes");
    new_package(&dir, "mcpw", "");
    let kept = dir.write("target/debug/keep-me", "build output");
    let refused = |m: &Value| m.get("error").is_some() || m["result"]["isError"] == true;

    let (_, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(2, "tools/call", json!({"name": "clean", "arguments": {}})),
        ],
    );
    let m = by_id(&msgs, 2);
    assert!(refused(m), "a read-only server cleaned: {m:#}");
    assert!(m.to_string().contains("--allow-writes"), "{m:#}");
    assert!(kept.exists(), "a read-only server deleted build output");

    let (_, msgs) = session_with(
        dir.path(),
        &["--allow-writes"],
        &[
            initialize(),
            req(2, "tools/list", json!({})),
            req(
                3,
                "tools/call",
                json!({"name": "clean", "arguments": {"all": true}}),
            ),
        ],
    );
    let tools = by_id(&msgs, 2)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let clean = tools
        .iter()
        .find(|t| t["name"] == "clean")
        .expect("clean is a tool");
    assert_eq!(clean["annotations"]["readOnlyHint"], false, "{clean:#}");
    let m = by_id(&msgs, 3);
    assert!(refused(m), "clean --all ran over MCP: {m:#}");
    assert!(kept.exists(), "clean --all deleted build output over MCP");
}

/// Security point 3: what reaches the model through `giong mcp` is masked.
/// `env get` and `--reveal` print secrets for a person at a terminal; over
/// MCP they are refused or masked.
#[test]
fn the_env_tool_never_hands_a_secret_to_the_model() {
    if !has_command("mcp") || !has_command("env") {
        return;
    }
    let dir = TempDir::new("mcp-env");
    new_package(&dir, "mcpenv", "");
    dir.write(".env.example", "E2E_MCP_TOKEN=\n");
    dir.write(".env", "E2E_MCP_TOKEN=mcp-secret-77\n");
    let (out, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(
                2,
                "tools/call",
                json!({"name": "env", "arguments": {"reveal": true}}),
            ),
            req(
                3,
                "tools/call",
                json!({"name": "env", "arguments": {"words": ["get", "E2E_MCP_TOKEN"]}}),
            ),
            req(4, "tools/call", json!({"name": "env", "arguments": {}})),
            req(
                5,
                "tools/call",
                json!({"name": "env", "arguments": {"action": "get"}}),
            ),
            req(
                6,
                "tools/call",
                json!({"name": "env", "arguments": {"action": "show", "reveal": true}}),
            ),
        ],
    );
    out.expect_code(0);
    for id in [5, 6] {
        let m = by_id(&msgs, id);
        assert!(
            m.get("error").is_some() || m["result"]["isError"] == true,
            "request {id} was not refused: {m:#}"
        );
    }
    for id in [2, 3, 4, 5, 6] {
        let m = by_id(&msgs, id).to_string();
        assert!(
            !m.contains("mcp-secret-77"),
            "request {id} leaked the secret: {m}"
        );
    }
}

/// Every agent session loads the tool list, so it holds each tool's summary
/// and what it may do, not the usage: that comes with an error about the
/// arguments, and from `giong <command> --help`. The raw tools/list line
/// was 26,300 bytes read-only and 32,317 with `--allow-writes` while the
/// usage was in it.
#[test]
fn the_tool_list_is_small_and_the_usage_comes_with_an_error() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-small");
    for (flags, budget) in [(&[][..], 16_384), (&["--allow-writes"][..], 20_480)] {
        let mut input = [initialize(), req(2, "tools/list", json!({}))].join("\n");
        input.push('\n');
        let mut run = giong(["mcp"]);
        for f in flags {
            run = run.arg(f);
        }
        let out = run.dir(dir.path()).stdin(input.into_bytes()).run();
        out.expect_code(0);
        let line = out
            .stdout
            .lines()
            .find(|l| l.contains("\"id\":2"))
            .unwrap_or_else(|| panic!("no tools/list answer\n{}", out.dump()));
        assert!(
            line.len() <= budget,
            "tools/list {flags:?} is {} bytes, over {budget}",
            line.len()
        );
        let v: Value = giong_json::parse(line).unwrap();
        for t in v["result"]["tools"].as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            let text = t["description"].as_str().unwrap();
            if name != "dev_status" {
                assert!(
                    text.ends_with(&format!("Run `giong {name} --help` for details.")),
                    "{text}"
                );
            }
        }
    }
    let (_, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(
                2,
                "tools/call",
                json!({"name": "doctor", "arguments": {"no_such_option": true}}),
            ),
        ],
    );
    let e = &by_id(&msgs, 2)["error"];
    assert_eq!(e["code"], -32602, "{e:#}");
    let usage = e["data"]["usage"].as_str().unwrap_or("");
    assert!(usage.starts_with("giong doctor"), "{e:#}");
    let help = giong(["doctor", "--help"]).dir(dir.path()).run();
    assert!(
        help.stdout.contains(usage.lines().next().unwrap()),
        "{}",
        help.dump()
    );
}

/// The tools take named parameters: `code` for explain, `action` and the
/// words after it for the commands with subcommands. `words`, the older
/// form, is still taken alone and answers the same.
#[test]
fn tools_take_named_parameters_and_still_take_words() {
    if !has_command("mcp") || !has_command("env") {
        return;
    }
    let dir = TempDir::new("mcp-named");
    new_package(&dir, "mcpnamed", "");
    dir.write(".env.example", "E2E_NAMED=\n");
    dir.write(".env", "E2E_NAMED=1\n");
    let (out, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(2, "tools/list", json!({})),
            req(
                3,
                "tools/call",
                json!({"name": "explain", "arguments": {"code": "E5000"}}),
            ),
            req(
                4,
                "tools/call",
                json!({"name": "env", "arguments": {"action": "check"}}),
            ),
            req(
                5,
                "tools/call",
                json!({"name": "env", "arguments": {"words": ["check"]}}),
            ),
        ],
    );
    out.expect_code(0);
    let tools = by_id(&msgs, 2)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let schema = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("no tool {name}"))["inputSchema"]
            .clone()
    };
    assert_eq!(schema("explain")["required"], json!(["code"]));
    let dev = schema("dev");
    for a in ["status", "logs", "stop"] {
        let actions = dev["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.contains(&json!(a)), "{dev:#}");
    }
    assert_eq!(dev["properties"]["lines"]["type"], "integer", "{dev:#}");
    for name in ["db", "env", "record", "cache"] {
        assert!(
            schema(name)["properties"]["action"]["enum"].is_array(),
            "{name}"
        );
    }
    for t in &tools {
        let required = t["inputSchema"]["required"].as_array().cloned();
        assert!(
            !required.unwrap_or_default().contains(&json!("words")),
            "{t:#}"
        );
    }
    let report = |id: u64, command: &str| {
        let r = &by_id(&msgs, id)["result"];
        let text = r["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("request {id}: no text content: {r:#}"));
        let v: Value = giong_json::parse(text).unwrap();
        crate::schema::check_report(&v, command).unwrap_or_else(|e| panic!("{e}\n{text}"));
        v
    };
    assert_eq!(report(3, "explain")["data"]["code"], "GIONG-E5000");
    let by_name = report(4, "env");
    assert_eq!(by_name["data"]["action"], "check", "{by_name:#}");
    assert_eq!(by_name, report(5, "env"));
}

/// The named parameters and `words` at once are a usage error (the agent
/// meant one of them), coded GIONG-E5000 and with the command's usage.
#[test]
fn named_parameters_and_words_together_are_refused() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-both");
    let (out, msgs) = session(
        dir.path(),
        &[
            initialize(),
            req(
                2,
                "tools/call",
                json!({"name": "dev", "arguments": {"action": "logs", "words": ["status"]}}),
            ),
            req(
                3,
                "tools/call",
                json!({"name": "dev", "arguments": {"action": "restart"}}),
            ),
            req(4, "tools/list", json!({})),
        ],
    );
    out.expect_code(0);
    for id in [2, 3] {
        let e = &by_id(&msgs, id)["error"];
        assert_eq!(e["code"], -32602, "{e:#}");
        assert_eq!(e["data"]["code"], "GIONG-E5000", "{e:#}");
        assert!(
            e["data"]["usage"]
                .as_str()
                .unwrap_or("")
                .starts_with("giong dev"),
            "{e:#}"
        );
    }
    assert!(by_id(&msgs, 2)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not both"));
    assert!(by_id(&msgs, 4)["result"]["tools"].is_array());
}

/// Bytes that are no UTF-8 are one bad message: they ended the server, and
/// with it every tool of the session, without a word.
#[test]
fn bytes_that_are_no_text_do_not_end_the_session() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-bytes");
    let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"\xff\xfe\"}\n".to_vec();
    input.extend(req(2, "ping", json!({})).into_bytes());
    let out = giong(["mcp"]).dir(dir.path()).stdin(input).run();
    out.expect_code(0);
    let msgs: Vec<Value> = out
        .stdout
        .lines()
        .map(|l| giong_json::parse(l).unwrap())
        .collect();
    assert_eq!(msgs.len(), 2, "{}", out.dump());
    assert_eq!(msgs[0]["error"]["code"], -32700, "{}", out.dump());
    assert_eq!(by_id(&msgs, 2)["result"], json!({}), "{}", out.dump());
}

/// A `dir` that is not there was answered with "giong dev could not run: No
/// such file or directory", as if giong were missing, and by `dev_status` with
/// a project where nothing runs.
#[test]
fn a_dir_that_is_not_there_is_named() {
    if !has_command("mcp") {
        return;
    }
    let dir = TempDir::new("mcp-dir");
    dir.write("a-file", "");
    let call = |id, name: &str, arguments: Value| {
        let params = json!({"name": name, "arguments": arguments});
        req(id, "tools/call", params)
    };
    let gone = dir.join("gone").display().to_string();
    let lines = [
        call(1, "dev", json!({"action": "status", "dir": gone.as_str()})),
        call(2, "dev_status", json!({"dir": gone.as_str()})),
        call(3, "explain", json!({"code": "E5001", "dir": "a-file"})),
        call(4, "dev_status", json!({"dir": ""})),
        call(5, "explain", json!({"code": "E5001", "dir": ""})),
    ];
    let (_, msgs) = session(dir.path(), &lines);
    for (id, name) in [(1, "gone"), (2, "gone"), (3, "a-file")] {
        let m = by_id(&msgs, id);
        let why = m["error"]["message"].as_str().unwrap_or("");
        assert!(why.contains(name), "{m:#}");
        assert!(why.contains("is not a directory here"), "{m:#}");
    }
    // An empty one is none given.
    for id in [4, 5] {
        let m = by_id(&msgs, id);
        assert_eq!(m["result"]["isError"], false, "{m:#}");
    }
}

/// `giong upgrade --self` and `cargo install` put a new file in the place of
/// the giong that an agent's session keeps running. Its tools go on, with the
/// new one, and it still knows the giong dev that runs. Every call failed with
/// "No such file or directory", and `dev_status` said that nothing ran.
#[cfg(target_os = "linux")]
#[test]
fn the_tools_go_on_when_giong_is_replaced() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    if !has_command("mcp") || !toolchain("the_tools_go_on_when_giong_is_replaced") {
        return;
    }
    let dir = TempDir::new("mcp-replaced");
    dir.write(
        "app/Cargo.toml",
        "[package]\nname = \"sleeper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    dir.write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"up\");\n    loop {\n        std::thread::park();\n    }\n}\n",
    );
    // Beside the project, where a new file is no change to build for.
    let exe = dir.join("bin/giong");
    // By cp and a rename, as an installer does: never through a file that
    // this process holds open for writing ([`fake_tool`]).
    let install = || {
        let new = dir.join("bin/new");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let cp = Command::new("cp").arg(GIONG).arg(&new).status().unwrap();
        assert!(cp.success());
        std::fs::rename(&new, &exe).unwrap();
    };
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&exe);
        cmd.args(args)
            .current_dir(dir.join("app"))
            .env("GIONG_HOME", dir.join("home"))
            .env_remove("LISTEN")
            .env_remove("CARGO_TARGET_DIR");
        cmd
    };
    install();
    let mut server = run(&["mcp", "--allow-writes"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = server.stdin.take().unwrap();
    let mut from = BufReader::new(server.stdout.take().unwrap());
    let mut tool = |name: &str, arguments: Value| {
        let params = json!({"name": name, "arguments": arguments});
        writeln!(to, "{}", req(1, "tools/call", params)).unwrap();
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        giong_json::parse(&line).unwrap()["result"]["structuredContent"].clone()
    };
    let started = tool("dev", json!({"background": true}));
    let before = tool("dev_status", json!({}));
    install();
    let status = tool("dev", json!({"action": "status"}));
    let after = tool("dev_status", json!({}));
    let stopped = tool("dev", json!({"action": "stop"}));
    // Before any assert can end the test with the runner still there.
    let _ = run(&["dev", "stop"]).output();
    drop(to);
    let _ = server.wait();
    assert_eq!(started["data"]["state"], "serving", "{started:#}");
    assert_eq!(before["running"], true, "{before:#}");
    assert_eq!(status["data"]["state"], "serving", "{status:#}");
    assert_eq!(after["running"], true, "{after:#}");
    assert_eq!(stopped["data"]["stopped"][0]["kind"], "dev", "{stopped:#}");
}
