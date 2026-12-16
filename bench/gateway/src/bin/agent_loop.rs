//! One agent session after another, each TURNS turns of tool use, sent one at
//! a time as a coding agent sends them: every turn carries the system
//! prompt, the tool definitions and the whole conversation so far, and asks
//! for a streamed answer; the next turn goes out once the answer has ended.
//!
//! agent_loop ADDR API SESSIONS TURNS SYSTEM_KB RESULT_KB
//!
//! API is `anthropic` (`/v1/messages`, `tool_use` and `tool_result` blocks)
//! or `openai` (`/v1/chat/completions`, `tool_calls` and `tool` messages).
//! Each turn adds one tool call and its result of RESULT_KB KiB, so the last
//! turn's request is about SYSTEM_KB + TURNS * RESULT_KB KiB. One
//! connection per session. Prints `key=value`: sessions, errors, the wall
//! time of a whole session (`wall_*`) and of one turn (`turn_*`), in
//! microseconds.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const TOOLS: [(&str, &str); 4] = [
    ("read_file", "Read a file of the repository."),
    ("edit_file", "Replace text in a file of the repository."),
    (
        "run",
        "Run a shell command in the repository and return its output.",
    ),
    ("search", "Search the repository for a regular expression."),
];

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let addr = a[1].clone();
    let anthropic = match a[2].as_str() {
        "anthropic" => true,
        "openai" => false,
        other => panic!("API is anthropic or openai, not {other}"),
    };
    let sessions: usize = a[3].parse().unwrap();
    let turns: usize = a[4].parse().unwrap();
    let system = words(0x5157, a[5].parse::<usize>().unwrap() * 1024);
    let result_kb: usize = a[6].parse().unwrap();
    let path = if anthropic {
        "/v1/messages"
    } else {
        "/v1/chat/completions"
    };
    let tools = TOOLS
        .iter()
        .map(|(name, what)| {
            let schema = r#"{"type":"object","properties":{"path":{"type":"string"},"text":{"type":"string"}},"required":["path"]}"#;
            if anthropic {
                format!(r#"{{"name":"{name}","description":"{what}","input_schema":{schema}}}"#)
            } else {
                format!(
                    r#"{{"type":"function","function":{{"name":"{name}","description":"{what}","parameters":{schema}}}}}"#
                )
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let mut buf = vec![0u8; 256 * 1024];
    let (mut walls, mut turn_times, mut errors) = (Vec::new(), Vec::new(), 0u64);
    for session in 0..sessions {
        let Ok(mut c) = TcpStream::connect(&addr) else {
            errors += 1;
            continue;
        };
        c.set_nodelay(true).unwrap();
        let task = format!("session {session}: fix the failing test in the parser");
        let mut messages: Vec<String> = if anthropic {
            vec![format!(r#"{{"role":"user","content":"{task}"}}"#)]
        } else {
            vec![
                format!(r#"{{"role":"system","content":"{system}"}}"#),
                format!(r#"{{"role":"user","content":"{task}"}}"#),
            ]
        };
        let started = Instant::now();
        let mut ok = true;
        for turn in 0..turns {
            let body = if anthropic {
                format!(
                    r#"{{"model":"m","max_tokens":1024,"stream":true,"system":"{system}","tools":[{tools}],"messages":[{}]}}"#,
                    messages.join(",")
                )
            } else {
                format!(
                    r#"{{"model":"m","max_tokens":1024,"stream":true,"tools":[{tools}],"messages":[{}]}}"#,
                    messages.join(",")
                )
            };
            let req = format!(
                "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nanthropic-version: 2023-06-01\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let sent = Instant::now();
            if c.write_all(req.as_bytes()).is_err() || !read_answer(&mut c, &mut buf) {
                ok = false;
                break;
            }
            turn_times.push(micros(sent.elapsed()));
            // The answer the engine gave is not read: the agent's next turn is
            // the same whatever it was, so every target gets the same bodies.
            let (tool, _) = TOOLS[turn % TOOLS.len()];
            let id = format!("call_{session}_{turn}");
            let result = words((session as u64) << 32 | turn as u64, result_kb * 1024);
            if anthropic {
                messages.push(format!(
                    r#"{{"role":"assistant","content":[{{"type":"text","text":"Looking at it."}},{{"type":"tool_use","id":"{id}","name":"{tool}","input":{{"path":"src/parser.rs"}}}}]}}"#
                ));
                messages.push(format!(
                    r#"{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","content":"{result}"}}]}}"#
                ));
            } else {
                messages.push(format!(
                    r#"{{"role":"assistant","content":"Looking at it.","tool_calls":[{{"id":"{id}","type":"function","function":{{"name":"{tool}","arguments":"{{\"path\":\"src/parser.rs\"}}"}}}}]}}"#
                ));
                messages.push(format!(
                    r#"{{"role":"tool","tool_call_id":"{id}","content":"{result}"}}"#
                ));
            }
        }
        if ok {
            walls.push(micros(started.elapsed()));
        } else {
            errors += 1;
        }
    }
    print!("sessions={} errors={errors}", walls.len());
    pct("wall", &mut walls);
    pct("turn", &mut turn_times);
    println!();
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

/// Reads one chunked answer to its last chunk (as `load.rs` does).
fn read_answer(c: &mut TcpStream, buf: &mut [u8]) -> bool {
    let mut have = 0;
    let head_end = loop {
        match c.read(&mut buf[have..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => have += n,
        }
        if let Some(i) = buf[..have].windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if have == buf.len() {
            return false;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 200") || !head.contains("transfer-encoding: chunked") {
        return false;
    }
    let mut rest: Vec<u8> = buf[head_end..have].to_vec();
    let mut pos = 0;
    loop {
        if let Some(nl) = rest[pos..].windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&rest[pos..pos + nl]).unwrap_or("x");
            let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16) else {
                return false;
            };
            let need = pos + nl + 2 + size + 2;
            if rest.len() >= need {
                if size == 0 {
                    return true;
                }
                pos = need;
                continue;
            }
        }
        match c.read(buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => rest.extend_from_slice(&buf[..n]),
        }
    }
}
