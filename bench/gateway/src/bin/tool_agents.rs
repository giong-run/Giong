//! Agents that call tools, for long sessions: each turn sends the whole
//! conversation so far, as a coding agent does.
//!
//! tool_agents addr=HOST:PORT agents=12 turns=30 system_kb=2 result_kb=1
//!             tool_ms=500-5000 tokens=48 seed=1 salt=run system=own
//!             logit_bias=FILE
//!
//! `system=shared` gives every agent the same system prompt (agents of one
//! product); `own`, the default, one each.
//!
//! Each agent runs in its own thread on its own connection. A turn sends the
//! system prompt, the tools and the whole conversation so far to
//! `/v1/chat/completions` with `"tool_choice":"required"` and a streamed
//! answer: llama.cpp then holds the model to a grammar of tool calls. A
//! model of random weights needs a push to begin a call and to end after one:
//! `logit_bias` names a file with the request's `"logit_bias"` object
//! (bench/gateway's tool_bias.py writes it, for the chat template
//! qwen3-tools.jinja). Its answers then end with
//! `"finish_reason":"tool_calls"`, as a coding agent's model does; the
//! printed `tool_turns` counts those that did. The tools'
//! arguments are an enum, so a call is a few tokens long. The agent then
//! "runs the tool" for a time drawn evenly from `tool_ms` (a range, or one
//! number) and sends the next turn with the call and a
//! result of `result_kb` KiB added. The call added is a fixed one, not the
//! one the engine made, so every target is sent the same bodies; the engine's
//! cache of the conversation up to that call is what the next turn can use.
//!
//! Prints one `key=value` line: agents, turns done, turns whose answer called
//! a tool, errors, the time to first token of turns after the first
//! (`ttft_*`, where a kept cache shows), the whole turn (`turn_*`) and the
//! job completion time of an agent (`jct_*`), in microseconds.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TOOLS: [&str; 3] = ["read_file", "run_tests", "edit_file"];

struct Agent {
    ok: bool,
    jct: u32,
    ttft: Vec<u32>,
    turns: Vec<u32>,
    tool_turns: u64,
}

fn main() {
    let mut addr = "127.0.0.1:8080".to_string();
    let (mut agents, mut turns, mut system_kb, mut result_kb) = (12usize, 30usize, 2usize, 1usize);
    let (mut tool_ms, mut tokens, mut seed) = ((500u64, 5000u64), 48u32, 1u64);
    let mut salt = String::from("run");
    let mut shared_system = false;
    let mut bias = String::new();
    for a in std::env::args().skip(1) {
        let (k, v) = a.split_once('=').expect("arguments are key=value");
        match k {
            "addr" => addr = v.to_string(),
            "agents" => agents = v.parse().unwrap(),
            "turns" => turns = v.parse().unwrap(),
            "system_kb" => system_kb = v.parse().unwrap(),
            "result_kb" => result_kb = v.parse().unwrap(),
            "tool_ms" => {
                tool_ms = match v.split_once('-') {
                    Some((lo, hi)) => (lo.parse().unwrap(), hi.parse().unwrap()),
                    None => (v.parse().unwrap(), v.parse().unwrap()),
                }
            }
            "tokens" => tokens = v.parse().unwrap(),
            "seed" => seed = v.parse().unwrap(),
            "salt" => salt = v.to_string(),
            "system" => shared_system = v == "shared",
            "logit_bias" => {
                let b = std::fs::read_to_string(v).expect("logit_bias file");
                bias = format!(r#""logit_bias":{},"#, b.trim());
            }
            other => panic!("unknown argument {other}"),
        }
    }
    let tools = TOOLS
        .iter()
        .map(|name| {
            format!(
                r#"{{"type":"function","function":{{"name":"{name}","description":"A tool of the repository.","parameters":{{"type":"object","properties":{{"path":{{"type":"string","enum":["src/lib.rs","src/parser.rs","tests/parse.rs"]}}}},"required":["path"]}}}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let (tx, rx) = mpsc::channel();
    for agent in 0..agents {
        let (tx, addr, tools, salt) = (tx.clone(), addr.clone(), tools.clone(), salt.clone());
        let bias = bias.clone();
        std::thread::spawn(move || {
            // Each agent has its own system prompt, unless they share one.
            let own = if shared_system { 0 } else { agent as u64 };
            let system = words(seed << 32 | own, system_kb * 1024);
            let first = format!("{salt} agent {agent}: the parser test fails, fix it");
            tx.send(run(
                &addr,
                &tools,
                &bias,
                &system,
                &first,
                agent,
                turns,
                result_kb,
                tool_ms,
                tokens,
                // The same tool times for every target of a round.
                (seed ^ (agent as u64 + 1)).wrapping_mul(0x9e37_79b9_7f4a_7c15),
            ))
            .unwrap();
        });
    }
    drop(tx);
    let (mut jct, mut ttft, mut turn, mut tool_turns, mut errors) =
        (Vec::new(), Vec::new(), Vec::new(), 0u64, 0u64);
    for a in rx {
        tool_turns += a.tool_turns;
        ttft.extend(a.ttft);
        turn.extend(a.turns);
        if a.ok {
            jct.push(a.jct);
        } else {
            errors += 1;
        }
    }
    print!(
        "agents={} turns={} tool_turns={tool_turns} errors={errors}",
        jct.len(),
        turn.len()
    );
    pct("ttft", &mut ttft);
    pct("turn", &mut turn);
    pct("jct", &mut jct);
    println!();
}

#[allow(clippy::too_many_arguments)]
fn run(
    addr: &str,
    tools: &str,
    bias: &str,
    system: &str,
    first: &str,
    agent: usize,
    turns: usize,
    result_kb: usize,
    tool_ms: (u64, u64),
    tokens: u32,
    mut rng: u64,
) -> Agent {
    let mut out = Agent {
        ok: false,
        jct: 0,
        ttft: Vec::new(),
        turns: Vec::new(),
        tool_turns: 0,
    };
    let mut c: Option<TcpStream> = None;
    let mut messages = vec![
        format!(r#"{{"role":"system","content":"{system}"}}"#),
        format!(r#"{{"role":"user","content":"{first}"}}"#),
    ];
    let mut buf = vec![0u8; 64 * 1024];
    let started = Instant::now();
    for t in 0..turns {
        let body = format!(
            r#"{{"model":"m","max_tokens":{tokens},"stream":true,{bias}"tool_choice":"required","tools":[{tools}],"messages":[{}]}}"#,
            messages.join(",")
        );
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer bench\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if c.is_none() {
            let Ok(s) = TcpStream::connect(addr) else {
                return out;
            };
            s.set_nodelay(true).unwrap();
            c = Some(s);
        }
        let s = c.as_mut().unwrap();
        let sent = Instant::now();
        if s.write_all(req.as_bytes()).is_err() {
            return out;
        }
        let Ok(answer) = read_answer(s, &mut buf, sent) else {
            return out;
        };
        if !answer.keep {
            c = None;
        }
        if t > 0 {
            if let Some(first) = answer.first {
                out.ttft.push(first);
            }
        }
        out.turns.push(micros(sent.elapsed()));
        out.tool_turns += u64::from(answer.tool_call);
        // The tool runs while the engine's slot sits idle (or is held).
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let span = tool_ms.1 - tool_ms.0 + 1;
        std::thread::sleep(Duration::from_millis(tool_ms.0 + (rng >> 33) % span));
        let tool = TOOLS[t % TOOLS.len()];
        let id = format!("call_{agent}_{t}");
        let result = words((agent as u64) << 40 | t as u64, result_kb * 1024);
        messages.push(format!(
            r#"{{"role":"assistant","content":"","tool_calls":[{{"id":"{id}","type":"function","function":{{"name":"{tool}","arguments":"{{\"path\":\"src/parser.rs\"}}"}}}}]}}"#
        ));
        messages.push(format!(
            r#"{{"role":"tool","tool_call_id":"{id}","content":"{result}"}}"#
        ));
    }
    out.ok = true;
    out.jct = micros(started.elapsed());
    out
}

struct Answer {
    keep: bool,
    /// Microseconds to the first event that carries a token of the call.
    first: Option<u32>,
    tool_call: bool,
}

/// Reads one streamed answer to its end.
fn read_answer(c: &mut TcpStream, buf: &mut [u8], sent: Instant) -> Result<Answer, ()> {
    let mut raw: Vec<u8> = Vec::new();
    let head_end = loop {
        match c.read(buf) {
            Ok(0) | Err(_) => return Err(()),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 200") {
        return Err(());
    }
    let keep = !head.contains("connection: close");
    let chunked = head.contains("transfer-encoding: chunked");
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    let mut answer = Answer {
        keep,
        first: None,
        tool_call: false,
    };
    let mut part: Vec<u8> = Vec::new();
    let mut rest = raw[head_end..].to_vec();
    let mut pos = 0;
    let mut got = 0usize;
    loop {
        let mut feed = |data: &[u8], answer: &mut Answer| {
            part.extend_from_slice(data);
            let mut start = 0;
            while let Some(nl) = part[start..].iter().position(|&b| b == b'\n') {
                let line = &part[start..start + nl];
                if line.starts_with(b"data:") {
                    if answer.first.is_none() && has(line, b"\"arguments\"") {
                        answer.first = Some(micros(sent.elapsed()));
                    }
                    if has(line, b"\"finish_reason\":\"tool_calls\"") {
                        answer.tool_call = true;
                    }
                }
                start += nl + 1;
            }
            part.drain(..start);
        };
        if chunked {
            loop {
                let Some(nl) = rest[pos..].windows(2).position(|w| w == b"\r\n") else {
                    break;
                };
                let line = std::str::from_utf8(&rest[pos..pos + nl]).unwrap_or("x");
                let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16)
                else {
                    return Err(());
                };
                let need = pos + nl + 2 + size + 2;
                if rest.len() < need {
                    break;
                }
                feed(&rest[pos + nl + 2..pos + nl + 2 + size], &mut answer);
                pos = need;
                if size == 0 {
                    return Ok(answer);
                }
            }
        } else {
            feed(&rest[pos..], &mut answer);
            got += rest.len() - pos;
            pos = rest.len();
            if length.is_some_and(|l| got >= l) {
                return Ok(answer);
            }
        }
        if pos > 0 {
            rest.drain(..pos);
            pos = 0;
        }
        match c.read(buf) {
            Ok(0) | Err(_) if !chunked && length.is_none() => {
                answer.keep = false;
                return Ok(answer);
            }
            Ok(0) | Err(_) => return Err(()),
            Ok(n) => rest.extend_from_slice(&buf[..n]),
        }
    }
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// `len` bytes of lower-case words from `seed`: text with no character
/// JSON would escape.
fn words(seed: u64, len: usize) -> String {
    let mut s = String::with_capacity(len);
    let mut x = seed | 1;
    while s.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        for i in 0..(3 + x % 6) {
            s.push(char::from(b'a' + ((x >> (8 * i)) % 26) as u8));
        }
        s.push(' ');
    }
    s.truncate(len);
    s
}

fn pct(name: &str, v: &mut [u32]) {
    if v.is_empty() {
        return;
    }
    v.sort_unstable();
    let at = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
    let mean = v.iter().map(|&x| u64::from(x)).sum::<u64>() / v.len() as u64;
    print!(
        " {name}_mean={mean} {name}_p50={} {name}_p90={} {name}_p99={} {name}_max={}",
        at(0.50),
        at(0.90),
        at(0.99),
        v[v.len() - 1]
    );
}

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}
