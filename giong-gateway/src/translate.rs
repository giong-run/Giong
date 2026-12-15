//! Translation for an Anthropic client in front of an engine that speaks
//! only OpenAI's Chat Completions API (MLX, plain OpenAI-compatible
//! servers): the request from Messages to Chat Completions, the answer back,
//! whole or streamed.
//!
//! What the other side has no form for is refused with `GIONG-E4409`,
//! naming it, never dropped, with one exception: hints that change nothing
//! in the answer (`cache_control`) are left out. The other direction is not
//! needed: every engine the gateway knows speaks OpenAI's API.

use std::fmt;

use giong_json::{json, Map, Value};

use crate::error::{Error, ErrorKind};

/// The most a streamed answer may hold in one event, or in bytes that do not
/// yet end a line: 16 MiB. An engine sends events of a few hundred bytes.
const MAX_EVENT: usize = 16 << 20;

fn bad(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::BadRequest, detail)
}

fn untranslatable(detail: impl Into<String>) -> Error {
    Error::new(
        ErrorKind::Untranslatable,
        format!(
            "{}, which OpenAI's Chat Completions API has no form for",
            detail.into()
        ),
    )
}

fn engine(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::EngineFailed, detail)
}

/// Where in a request a field is, written out only when an error names it.
#[derive(Debug, Clone, Copy)]
enum At {
    Request,
    System,
    Metadata,
    ToolChoice,
    Thinking,
    Message(usize),
    Block(usize, usize),
    /// The content of a tool result.
    Result(usize, usize),
    Tool(usize),
}

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            At::Request => f.write_str("the request"),
            At::System => f.write_str("\"system\""),
            At::Metadata => f.write_str("\"metadata\""),
            At::ToolChoice => f.write_str("\"tool_choice\""),
            At::Thinking => f.write_str("\"thinking\""),
            At::Message(i) => write!(f, "message {i}"),
            At::Block(i, j) => write!(f, "block {j} of message {i}"),
            At::Result(i, j) => write!(f, "the content of block {j} of message {i}"),
            At::Tool(i) => write!(f, "tool {i}"),
        }
    }
}

/// Fails with the first key of `object` that is not in `allowed`.
fn only(object: &Map, allowed: &[&str], at: At) -> Result<(), Error> {
    match object.keys().find(|k| !allowed.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) => Err(untranslatable(format!("{at} has \"{k}\""))),
    }
}

fn into_object(v: Value, at: At) -> Result<Map, Error> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err(bad(format!("{at} is not an object"))),
    }
}

/// Takes the string `key` out of `m`.
fn take_string(m: &mut Map, key: &str, at: At) -> Result<String, Error> {
    match m.remove(key) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(bad(format!("{at}'s \"{key}\" is not a string"))),
    }
}

/// Takes the object `key` out of `m`.
fn take_object(m: &mut Map, key: &str, at: At) -> Result<Map, Error> {
    match m.remove(key) {
        Some(Value::Object(o)) => Ok(o),
        _ => Err(bad(format!("{at}'s \"{key}\" is not an object"))),
    }
}

/// An object of `pairs`, in their order.
fn object<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    let mut m = Map::with_capacity(N);
    for (k, v) in pairs {
        m.insert(k, v);
    }
    Value::Object(m)
}

/// A Messages request, translated: the body for `/v1/chat/completions`.
/// The parsed request is taken apart rather than copied: its strings move
/// into the new body.
pub(crate) fn request(body: &[u8], engine_model: Option<&str>) -> Result<Vec<u8>, Error> {
    let request = giong_json::parse_bytes(body).map_err(|e| bad(e.to_string()))?;
    let mut top = into_object(request, At::Request)?;
    only(
        &top,
        &[
            "model",
            "messages",
            "system",
            "max_tokens",
            "metadata",
            "stop_sequences",
            "stream",
            "temperature",
            "top_p",
            "top_k",
            "tools",
            "tool_choice",
            "thinking",
        ],
        At::Request,
    )?;
    let mut out = Map::with_capacity(16);
    let model = take_string(&mut top, "model", At::Request)?;
    out.insert(
        "model",
        engine_model.map_or(Value::String(model), Value::from),
    );

    let Some(Value::Array(turns)) = top.remove("messages") else {
        return Err(bad("the request's \"messages\" is not an array"));
    };
    let mut messages = Vec::with_capacity(turns.len() + 1);
    if let Some(system) = top.remove("system") {
        messages.push(object([
            ("role", Value::from("system")),
            ("content", Value::String(text_of(system, At::System)?)),
        ]));
    }
    for (i, turn) in turns.into_iter().enumerate() {
        message(turn, i, &mut messages)?;
    }
    out.insert("messages", Value::Array(messages));

    for (from, to) in [
        ("max_tokens", "max_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("top_k", "top_k"),
        ("stop_sequences", "stop"),
    ] {
        if let Some(v) = top.remove(from) {
            out.insert(to, v);
        }
    }
    if let Some(stream) = top.remove("stream") {
        let on = stream
            .as_bool()
            .ok_or_else(|| bad("the request's \"stream\" is not true or false"))?;
        out.insert("stream", Value::from(on));
        if on {
            // The usage comes in a last chunk, for message_delta.
            out.insert("stream_options", json!({ "include_usage": true }));
        }
    }
    if let Some(metadata) = top.remove("metadata") {
        let mut m = into_object(metadata, At::Metadata)?;
        only(&m, &["user_id"], At::Metadata)?;
        if m.get("user_id").is_some_and(|v| !v.is_null()) {
            out.insert(
                "user",
                Value::String(take_string(&mut m, "user_id", At::Metadata)?),
            );
        }
    }
    if let Some(tools) = top.remove("tools") {
        let Value::Array(tools) = tools else {
            return Err(bad("the request's \"tools\" is not an array"));
        };
        let tools = tools
            .into_iter()
            .enumerate()
            .map(|(i, t)| tool(t, i))
            .collect::<Result<Vec<_>, _>>()?;
        out.insert("tools", Value::Array(tools));
    }
    if let Some(choice) = top.remove("tool_choice") {
        let mut c = into_object(choice, At::ToolChoice)?;
        only(
            &c,
            &["type", "name", "disable_parallel_tool_use"],
            At::ToolChoice,
        )?;
        let chosen = match take_string(&mut c, "type", At::ToolChoice)?.as_str() {
            "auto" => Value::from("auto"),
            "any" => Value::from("required"),
            "none" => Value::from("none"),
            "tool" => {
                let name = take_string(&mut c, "name", At::ToolChoice)?;
                object([
                    ("type", Value::from("function")),
                    ("function", object([("name", Value::String(name))])),
                ])
            }
            other => return Err(untranslatable(format!("\"tool_choice\" is \"{other}\""))),
        };
        out.insert("tool_choice", chosen);
        if c.get("disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
            out.insert("parallel_tool_calls", Value::from(false));
        }
    }
    if let Some(thinking) = top.remove("thinking") {
        let mut t = into_object(thinking, At::Thinking)?;
        only(&t, &["type", "budget_tokens"], At::Thinking)?;
        // The chat template's switch, which llama.cpp, vLLM, SGLang and
        // mlx_lm read; a budget has no form there.
        let on = match take_string(&mut t, "type", At::Thinking)?.as_str() {
            "enabled" | "adaptive" => true,
            "disabled" => false,
            other => return Err(untranslatable(format!("\"thinking\" is \"{other}\""))),
        };
        out.insert("chat_template_kwargs", json!({ "enable_thinking": on }));
    }
    Ok(giong_json::to_vec(&Value::Object(out)))
}

/// The text of `system` or of a tool result: a string, or text blocks.
fn text_of(v: Value, at: At) -> Result<String, Error> {
    let blocks = match v {
        Value::String(s) => return Ok(s),
        Value::Array(blocks) => blocks,
        _ => return Err(bad(format!("{at} is neither a string nor blocks"))),
    };
    let mut text = String::new();
    for block in blocks {
        let mut b = into_object(block, at)?;
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                only(&b, &["type", "text", "cache_control"], at)?;
                let t = take_string(&mut b, "text", at)?;
                if text.is_empty() {
                    text = t;
                } else {
                    text.push_str("\n\n");
                    text.push_str(&t);
                }
            }
            Some(other) => return Err(untranslatable(format!("{at} has a \"{other}\" block"))),
            None => return Err(bad(format!("a block of {at} has no \"type\""))),
        }
    }
    Ok(text)
}

/// One Messages turn, as one or more Chat Completions messages.
fn message(turn: Value, i: usize, out: &mut Vec<Value>) -> Result<(), Error> {
    let at = At::Message(i);
    let mut t = into_object(turn, at)?;
    only(&t, &["role", "content"], at)?;
    let role = take_string(&mut t, "role", at)?;
    let user = match role.as_str() {
        "user" => true,
        "assistant" => false,
        _ => return Err(bad(format!("{at} has the role \"{role}\""))),
    };
    let blocks = match t.remove("content") {
        Some(Value::String(s)) => {
            out.push(object([
                ("role", Value::String(role)),
                ("content", Value::String(s)),
            ]));
            return Ok(());
        }
        Some(Value::Array(blocks)) => blocks,
        Some(_) => {
            return Err(bad(format!(
                "{at}'s \"content\" is neither a string nor blocks"
            )))
        }
        None => return Err(bad(format!("{at} has no \"content\""))),
    };
    // User: tool results become tool messages, ahead of the rest of the
    // turn (Messages puts them first). Assistant: text, reasoning and tool
    // calls make one message.
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for (j, block) in blocks.into_iter().enumerate() {
        let at = At::Block(i, j);
        let mut b = into_object(block, at)?;
        let kind = take_string(&mut b, "type", at)?;
        match (user, kind.as_str()) {
            (_, "text") => {
                only(&b, &["text", "cache_control", "citations"], at)?;
                if b.get("citations").is_some_and(|c| !c.is_null()) {
                    return Err(untranslatable(format!("{at} has citations")));
                }
                let s = take_string(&mut b, "text", at)?;
                if user {
                    parts.push(object([
                        ("type", Value::from("text")),
                        ("text", Value::String(s)),
                    ]));
                } else if text.is_empty() {
                    text = s;
                } else {
                    text.push_str("\n\n");
                    text.push_str(&s);
                }
            }
            (true, "image") => {
                only(&b, &["source", "cache_control"], at)?;
                let mut source = take_object(&mut b, "source", at)?;
                let url = match source.get("type").and_then(Value::as_str) {
                    Some("base64") => {
                        only(&source, &["type", "media_type", "data"], at)?;
                        let media_type = take_string(&mut source, "media_type", at)?;
                        let data = take_string(&mut source, "data", at)?;
                        let mut url = String::with_capacity(data.len() + media_type.len() + 13);
                        url.push_str("data:");
                        url.push_str(&media_type);
                        url.push_str(";base64,");
                        url.push_str(&data);
                        url
                    }
                    Some("url") => {
                        only(&source, &["type", "url"], at)?;
                        take_string(&mut source, "url", at)?
                    }
                    Some(other) => {
                        return Err(untranslatable(format!("{at} is an image from \"{other}\"")))
                    }
                    None => return Err(bad(format!("{at}'s \"source\" has no \"type\""))),
                };
                parts.push(object([
                    ("type", Value::from("image_url")),
                    ("image_url", object([("url", Value::String(url))])),
                ]));
            }
            (true, "tool_result") => {
                only(
                    &b,
                    &["tool_use_id", "content", "is_error", "cache_control"],
                    at,
                )?;
                if !parts.is_empty() {
                    return Err(bad(format!(
                        "{at} is a tool result after other blocks: they come first"
                    )));
                }
                let id = take_string(&mut b, "tool_use_id", at)?;
                let mut result = match b.remove("content") {
                    None => String::new(),
                    Some(c) => text_of(c, At::Result(i, j))?,
                };
                // Chat Completions has no flag for a failed tool: the
                // model reads it in the text, as it would a person's note.
                if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                    result.insert_str(0, "Error: ");
                }
                out.push(object([
                    ("role", Value::from("tool")),
                    ("tool_call_id", Value::String(id)),
                    ("content", Value::String(result)),
                ]));
            }
            (false, "tool_use") => {
                only(&b, &["id", "name", "input", "cache_control"], at)?;
                let input = match b.remove("input") {
                    Some(input @ Value::Object(_)) => giong_json::to_string(&input),
                    _ => return Err(bad(format!("{at}'s \"input\" is not an object"))),
                };
                let id = take_string(&mut b, "id", at)?;
                let name = take_string(&mut b, "name", at)?;
                calls.push(object([
                    ("id", Value::String(id)),
                    ("type", Value::from("function")),
                    (
                        "function",
                        object([
                            ("name", Value::String(name)),
                            ("arguments", Value::String(input)),
                        ]),
                    ),
                ]));
            }
            (false, "thinking") => {
                only(&b, &["thinking", "signature"], at)?;
                reasoning.push_str(&take_string(&mut b, "thinking", at)?);
            }
            (_, other) => {
                return Err(untranslatable(format!(
                    "{at} is a \"{other}\" block from the {role}"
                )))
            }
        }
    }
    if user {
        if parts.len() == 1 && parts[0]["type"] == "text" {
            let text = parts.pop().unwrap()["text"].take();
            out.push(object([("role", Value::from("user")), ("content", text)]));
        } else if !parts.is_empty() {
            out.push(object([
                ("role", Value::from("user")),
                ("content", Value::Array(parts)),
            ]));
        }
        return Ok(());
    }
    let mut m = Map::with_capacity(4);
    m.insert("role", Value::from("assistant"));
    m.insert(
        "content",
        if text.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        },
    );
    if !reasoning.is_empty() {
        m.insert("reasoning_content", Value::String(reasoning));
    }
    if !calls.is_empty() {
        m.insert("tool_calls", Value::Array(calls));
    }
    out.push(Value::Object(m));
    Ok(())
}

fn tool(t: Value, i: usize) -> Result<Value, Error> {
    let at = At::Tool(i);
    let mut t = into_object(t, at)?;
    if let Some(kind) = t
        .get("type")
        .and_then(Value::as_str)
        .filter(|k| *k != "custom")
    {
        return Err(untranslatable(format!(
            "{at} is the server tool \"{kind}\""
        )));
    }
    only(
        &t,
        &[
            "type",
            "name",
            "description",
            "input_schema",
            "cache_control",
        ],
        at,
    )?;
    let mut function = Map::with_capacity(3);
    function.insert("name", Value::String(take_string(&mut t, "name", at)?));
    if t.contains_key("description") {
        function.insert(
            "description",
            Value::String(take_string(&mut t, "description", at)?),
        );
    }
    let schema = take_object(&mut t, "input_schema", at)?;
    function.insert("parameters", Value::Object(schema));
    Ok(object([
        ("type", Value::from("function")),
        ("function", Value::Object(function)),
    ]))
}

/// Messages' `stop_reason` for Chat Completions' `finish_reason`.
fn stop_reason(finish: &str) -> &'static str {
    match finish {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

/// An id in Messages' form.
fn message_id(id: Option<&str>) -> String {
    match id {
        Some(id) if id.starts_with("msg_") => id.to_owned(),
        Some(id) if !id.is_empty() => format!("msg_{id}"),
        _ => "msg_giong".to_owned(),
    }
}

/// OpenAI's usage in Anthropic's form. OpenAI's `prompt_tokens` counts the
/// tokens read from the prompt cache too; Anthropic's `input_tokens` does
/// not (they are `cache_read_input_tokens`), so they are taken out of it.
fn usage(u: &Value) -> Value {
    let mut m = Map::new();
    let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
    let cached = u
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64);
    m.insert(
        "input_tokens",
        Value::from(prompt.saturating_sub(cached.unwrap_or(0))),
    );
    m.insert(
        "output_tokens",
        Value::from(u["completion_tokens"].as_u64().unwrap_or(0)),
    );
    if let Some(cached) = cached {
        m.insert("cache_read_input_tokens", Value::from(cached));
    }
    Value::Object(m)
}

/// A whole Chat Completions answer, as a Messages one; `model` is the name
/// the client asked for.
pub(crate) fn response(body: &[u8], model: &str) -> Result<Vec<u8>, Error> {
    let answer = giong_json::parse_bytes(body)
        .map_err(|e| engine(format!("the engine's answer is not JSON: {e}")))?;
    let Some(choice) = answer.pointer("/choices/0") else {
        return Err(engine("the engine's answer has no choices"));
    };
    let message = &choice["message"];
    let mut content = Vec::new();
    for key in ["reasoning_content", "reasoning"] {
        if let Some(r) = message[key].as_str().filter(|r| !r.is_empty()) {
            content.push(json!({ "type": "thinking", "thinking": r, "signature": "" }));
            break;
        }
    }
    if let Some(text) = message["content"].as_str().filter(|t| !t.is_empty()) {
        content.push(json!({ "type": "text", "text": text }));
    }
    if let Some(calls) = message["tool_calls"].as_array() {
        for call in calls {
            let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
            let input = giong_json::parse(if arguments.is_empty() { "{}" } else { arguments })
                .ok()
                .filter(Value::is_object)
                .ok_or_else(|| {
                    engine(format!(
                        "the engine called a tool with arguments that are not a JSON object: {arguments}"
                    ))
                })?;
            content.push(json!({
                "type": "tool_use",
                "id": (call["id"].as_str().unwrap_or("toolu_giong")),
                "name": (call["function"]["name"].as_str().unwrap_or("")),
                "input": input,
            }));
        }
    }
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");
    let out = json!({
        "id": (message_id(answer["id"].as_str())),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": (Value::Array(content)),
        "stop_reason": (stop_reason(finish)),
        "stop_sequence": null,
        "usage": (usage(&answer["usage"])),
    });
    Ok(giong_json::to_vec(&out))
}

/// An engine's error answer (Chat Completions' `error` object, or text), as
/// a Messages error with the same status.
pub(crate) fn error(status: u16, body: &[u8]) -> Vec<u8> {
    let parsed = giong_json::parse_bytes(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error"))
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(4096)]).into_owned());
    let kind = match status {
        400 | 413 | 422 => "invalid_request_error",
        401 | 403 => "authentication_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        503 => "overloaded_error",
        _ => "api_error",
    };
    giong_json::to_vec(&json!({
        "type": "error",
        "error": { "type": kind, "message": (format!("the engine answered {status}: {message}")) },
    }))
}

/// The block of a Messages stream that is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Thinking,
    Text,
    /// A tool call, by its index among the engine's tool calls.
    Tool(u64),
}

/// A streamed Chat Completions answer turned into Messages events as it
/// arrives. The engine's bytes may break anywhere: what does not yet end a
/// line waits for the next piece.
pub(crate) struct Stream {
    model: String,
    pending: Vec<u8>,
    data: String,
    started: bool,
    block: Block,
    /// The index of the next Messages content block.
    next: usize,
    stop: Option<&'static str>,
    usage: Option<Value>,
    done: bool,
}

impl Stream {
    pub(crate) fn new(model: &str) -> Stream {
        Stream {
            model: model.to_owned(),
            pending: Vec::new(),
            data: String::new(),
            started: false,
            block: Block::None,
            next: 0,
            stop: None,
            usage: None,
            done: false,
        }
    }

    /// Takes the next piece of the engine's answer; appends the events it
    /// completes to `out`.
    pub(crate) fn feed(&mut self, piece: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        if self.done {
            return Ok(());
        }
        self.pending.extend_from_slice(piece);
        let mut start = 0;
        while let Some(end) = self.pending[start..].iter().position(|&b| b == b'\n') {
            let line_end = start + end;
            let mut line = &self.pending[start..line_end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            let line = std::str::from_utf8(line)
                .map_err(|_| engine("the engine's stream is not UTF-8"))?
                .to_owned();
            start = line_end + 1;
            self.line(&line, out)?;
            if self.done {
                self.pending.clear();
                return Ok(());
            }
        }
        self.pending.drain(..start);
        if self.pending.len() > MAX_EVENT || self.data.len() > MAX_EVENT {
            return Err(engine(format!(
                "the engine sent an event of more than {MAX_EVENT} bytes"
            )));
        }
        Ok(())
    }

    /// The engine's answer has ended: appends the last events, or fails if
    /// the answer broke off before its end.
    pub(crate) fn finish(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        // An event the engine did not end with a blank line counts if it is
        // whole; one cut off halfway means the answer broke off.
        let broken = |_| {
            Error::new(
                ErrorKind::StreamBroken,
                "the engine's stream ended in the middle of an event",
            )
        };
        if !self.done && !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
            self.line(line.trim_end_matches('\r'), out)
                .map_err(broken)?;
        }
        if !self.done && !self.data.is_empty() {
            self.line("", out).map_err(broken)?;
        }
        if self.done {
            return Ok(());
        }
        if self.stop.is_none() {
            return Err(Error::new(
                ErrorKind::StreamBroken,
                "the engine's stream ended before its answer did",
            ));
        }
        self.end(out);
        Ok(())
    }

    /// One line of server-sent events.
    fn line(&mut self, line: &str, out: &mut Vec<u8>) -> Result<(), Error> {
        if line.is_empty() {
            if self.data.is_empty() {
                return Ok(());
            }
            let data = std::mem::take(&mut self.data);
            return self.event(&data, out);
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // Comments (":") and other fields (event:, id:, retry:) carry nothing
        // a Chat Completions stream needs.
        Ok(())
    }

    /// One event's data: a chunk, an error, or `[DONE]`.
    fn event(&mut self, data: &str, out: &mut Vec<u8>) -> Result<(), Error> {
        if data == "[DONE]" {
            self.end(out);
            return Ok(());
        }
        let chunk = giong_json::parse(data).map_err(|e| {
            engine(format!(
                "the engine's stream has an event that is not JSON: {e}"
            ))
        })?;
        if let Some(e) = chunk.get("error") {
            let message = e["message"]
                .as_str()
                .or_else(|| e.as_str())
                .unwrap_or("no message");
            self.start(&chunk, out);
            emit(
                out,
                "error",
                &json!({
                    "type": "error",
                    "error": { "type": "api_error", "message": (format!("the engine failed: {message}")) },
                }),
            );
            self.done = true;
            return Ok(());
        }
        self.start(&chunk, out);
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(usage(u));
        }
        let Some(choice) = chunk.pointer("/choices/0") else {
            return Ok(());
        };
        let delta = &choice["delta"];
        for key in ["reasoning_content", "reasoning"] {
            if let Some(r) = delta[key].as_str().filter(|r| !r.is_empty()) {
                if self.block != Block::Thinking {
                    self.open(
                        Block::Thinking,
                        json!({ "type": "thinking", "thinking": "", "signature": "" }),
                        out,
                    );
                }
                self.delta(json!({ "type": "thinking_delta", "thinking": r }), out);
                break;
            }
        }
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            if self.block != Block::Text {
                self.open(Block::Text, json!({ "type": "text", "text": "" }), out);
            }
            self.delta(json!({ "type": "text_delta", "text": t }), out);
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let k = call["index"].as_u64().unwrap_or(0);
                let id = call["id"].as_str();
                let name = call["function"]["name"].as_str();
                if self.block != Block::Tool(k) {
                    let Some(name) = name else {
                        return Err(engine(format!(
                            "the engine continued tool call {k} without starting it"
                        )));
                    };
                    let id = id.map_or_else(|| format!("toolu_giong_{k}"), str::to_owned);
                    self.open(
                        Block::Tool(k),
                        json!({ "type": "tool_use", "id": id, "name": name, "input": {} }),
                        out,
                    );
                }
                if let Some(args) = call["function"]["arguments"]
                    .as_str()
                    .filter(|a| !a.is_empty())
                {
                    self.delta(
                        json!({ "type": "input_json_delta", "partial_json": args }),
                        out,
                    );
                }
            }
        }
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.stop = Some(stop_reason(finish));
            self.close(out);
        }
        Ok(())
    }

    /// `message_start`, before the first event.
    fn start(&mut self, chunk: &Value, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.started = true;
        emit(
            out,
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": (message_id(chunk["id"].as_str())),
                    "type": "message",
                    "role": "assistant",
                    "model": (self.model.as_str()),
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 0, "output_tokens": 0 },
                },
            }),
        );
    }

    fn open(&mut self, block: Block, content_block: Value, out: &mut Vec<u8>) {
        self.close(out);
        self.block = block;
        emit(
            out,
            "content_block_start",
            &json!({ "type": "content_block_start", "index": (self.next), "content_block": content_block }),
        );
    }

    fn delta(&mut self, delta: Value, out: &mut Vec<u8>) {
        emit(
            out,
            "content_block_delta",
            &json!({ "type": "content_block_delta", "index": (self.next), "delta": delta }),
        );
    }

    fn close(&mut self, out: &mut Vec<u8>) {
        if self.block == Block::None {
            return;
        }
        emit(
            out,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": (self.next) }),
        );
        self.block = Block::None;
        self.next += 1;
    }

    /// `message_delta` and `message_stop`.
    fn end(&mut self, out: &mut Vec<u8>) {
        self.start(&Value::Null, out);
        self.close(out);
        let usage = self
            .usage
            .take()
            .unwrap_or_else(|| json!({ "input_tokens": 0, "output_tokens": 0 }));
        emit(
            out,
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": { "stop_reason": (self.stop.unwrap_or("end_turn")), "stop_sequence": null },
                "usage": usage,
            }),
        );
        emit(out, "message_stop", &json!({ "type": "message_stop" }));
        self.done = true;
    }
}

fn emit(out: &mut Vec<u8>, event: &str, data: &Value) {
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    out.extend_from_slice(&giong_json::to_vec(data));
    out.extend_from_slice(b"\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(v: Value) -> Result<Value, Error> {
        request(&giong_json::to_vec(&v), None).map(|b| giong_json::parse_bytes(&b).unwrap())
    }

    #[test]
    fn a_claude_code_request_becomes_chat_completions() {
        let out = req(json!({
            "model": "qwen3",
            "max_tokens": 1024,
            "stream": true,
            "metadata": { "user_id": "u1" },
            "system": [
                { "type": "text", "text": "You are an agent.", "cache_control": { "type": "ephemeral" } },
                { "type": "text", "text": "Be brief." },
            ],
            "tools": [{ "name": "read", "description": "Reads", "input_schema": { "type": "object" } }],
            "tool_choice": { "type": "auto", "disable_parallel_tool_use": true },
            "thinking": { "type": "enabled", "budget_tokens": 2000 },
            "messages": [
                { "role": "user", "content": "Fix it." },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "Look first.", "signature": "" },
                    { "type": "text", "text": "Reading." },
                    { "type": "tool_use", "id": "t1", "name": "read", "input": { "path": "a.rs" } },
                ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "fn main() {}" },
                    { "type": "tool_result", "tool_use_id": "t2", "content": [{ "type": "text", "text": "gone" }], "is_error": true },
                    { "type": "text", "text": "Go on." },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } },
                ] },
            ],
        }))
        .unwrap();
        assert_eq!(
            out,
            json!({
                "model": "qwen3",
                "messages": [
                    { "role": "system", "content": "You are an agent.\n\nBe brief." },
                    { "role": "user", "content": "Fix it." },
                    { "role": "assistant", "content": "Reading.", "reasoning_content": "Look first.",
                      "tool_calls": [{ "id": "t1", "type": "function",
                                       "function": { "name": "read", "arguments": "{\"path\":\"a.rs\"}" } }] },
                    { "role": "tool", "tool_call_id": "t1", "content": "fn main() {}" },
                    { "role": "tool", "tool_call_id": "t2", "content": "Error: gone" },
                    { "role": "user", "content": [
                        { "type": "text", "text": "Go on." },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    ] },
                ],
                "max_tokens": 1024,
                "stream": true,
                "stream_options": { "include_usage": true },
                "user": "u1",
                "tools": [{ "type": "function", "function": { "name": "read", "description": "Reads",
                                                             "parameters": { "type": "object" } } }],
                "tool_choice": "auto",
                "parallel_tool_calls": false,
                "chat_template_kwargs": { "enable_thinking": true },
            })
        );
    }

    #[test]
    fn what_has_no_form_is_refused_by_name() {
        for (v, names) in [
            (
                json!({ "model": "m", "messages": [], "container": "c" }),
                "\"container\"",
            ),
            (
                json!({ "model": "m", "messages": [], "tools": [{ "type": "web_search_20250305", "name": "web_search" }] }),
                "web_search_20250305",
            ),
            (
                json!({ "model": "m", "messages": [{ "role": "user", "content": [{ "type": "document", "source": {} }] }] }),
                "\"document\"",
            ),
            (
                json!({ "model": "m", "messages": [{ "role": "assistant", "content": [{ "type": "redacted_thinking", "data": "x" }] }] }),
                "\"redacted_thinking\"",
            ),
            (
                json!({ "model": "m", "messages": [{ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t", "content": [{ "type": "image", "source": {} }] }] }] }),
                "\"image\"",
            ),
        ] {
            let e = req(v).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Untranslatable, "{e}");
            assert!(e.detail().contains(names), "{e}");
        }
        for v in [
            json!([]),
            json!({ "model": 1, "messages": [] }),
            json!({ "model": "m", "messages": [{ "role": "system", "content": "x" }] }),
            json!({ "model": "m", "messages": [{ "role": "assistant", "content": [{ "type": "tool_use", "id": "t", "name": "n", "input": [] }] }] }),
        ] {
            assert_eq!(req(v).unwrap_err().kind(), ErrorKind::BadRequest);
        }
    }

    #[test]
    fn the_engine_model_replaces_the_client_s() {
        let out = request(
            br#"{"model":"claude-haiku","messages":[]}"#,
            Some("qwen3:8b"),
        )
        .unwrap();
        assert_eq!(giong_json::parse_bytes(&out).unwrap()["model"], "qwen3:8b");
    }

    #[test]
    fn a_whole_answer_comes_back_as_a_message() {
        let answer = br#"{"id":"chatcmpl-9","object":"chat.completion","choices":[{"index":0,
            "message":{"role":"assistant","content":"Done.","reasoning_content":"Easy.",
            "tool_calls":[{"id":"c1","type":"function","function":{"name":"read","arguments":"{\"path\":\"b\"}"}}]},
            "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":5,
            "prompt_tokens_details":{"cached_tokens":8}}}"#;
        let out = giong_json::parse_bytes(&response(answer, "claude-haiku").unwrap()).unwrap();
        assert_eq!(
            out,
            json!({
                "id": "msg_chatcmpl-9",
                "type": "message",
                "role": "assistant",
                "model": "claude-haiku",
                "content": [
                    { "type": "thinking", "thinking": "Easy.", "signature": "" },
                    { "type": "text", "text": "Done." },
                    { "type": "tool_use", "id": "c1", "name": "read", "input": { "path": "b" } },
                ],
                "stop_reason": "tool_use",
                "stop_sequence": null,
                "usage": { "input_tokens": 4, "output_tokens": 5, "cache_read_input_tokens": 8 },
            })
        );
        let bad_args = br#"{"choices":[{"message":{"tool_calls":[{"id":"c","function":{"name":"n","arguments":"{oops"}}]},"finish_reason":"tool_calls"}]}"#;
        assert_eq!(
            response(bad_args, "m").unwrap_err().kind(),
            ErrorKind::EngineFailed
        );
    }

    /// The Messages events of a stream, as (event, data).
    fn events(out: &[u8]) -> Vec<(String, Value)> {
        let text = std::str::from_utf8(out).unwrap();
        text.split("\n\n")
            .filter(|e| !e.is_empty())
            .map(|e| {
                let (event, data) = e.split_once('\n').unwrap();
                (
                    event.strip_prefix("event: ").unwrap().to_owned(),
                    giong_json::parse(data.strip_prefix("data: ").unwrap()).unwrap(),
                )
            })
            .collect()
    }

    const STREAM: &str = concat!(
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Hm\"}}]}\n\n",
        ": keep-alive\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi \"}}]}\r\n\r\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"there\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"p\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n",
    );

    #[test]
    fn a_stream_becomes_messages_events_wherever_its_bytes_break() {
        let mut whole = Vec::new();
        let mut s = Stream::new("claude-haiku");
        s.feed(STREAM.as_bytes(), &mut whole).unwrap();
        s.finish(&mut whole).unwrap();
        let e = events(&whole);
        let names: Vec<&str> = e.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(e[0].1["message"]["id"], "msg_c1");
        assert_eq!(e[0].1["message"]["model"], "claude-haiku");
        assert_eq!(e[1].1["content_block"]["type"], "thinking");
        assert_eq!(e[2].1["delta"]["thinking"], "Hm");
        assert_eq!(e[4].1["index"], 1);
        assert_eq!(e[6].1["delta"]["text"], "there");
        assert_eq!(
            e[8].1["content_block"],
            json!({ "type": "tool_use", "id": "t1", "name": "read", "input": {} })
        );
        assert_eq!(e[9].1["delta"]["partial_json"], "{\"p\":");
        assert_eq!(e[11].1["index"], 2);
        assert_eq!(e[12].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(
            e[12].1["usage"],
            json!({ "input_tokens": 7, "output_tokens": 4 })
        );

        // Every split of the bytes gives the same events.
        for size in [1, 2, 3, 7, 64] {
            let mut out = Vec::new();
            let mut s = Stream::new("claude-haiku");
            for piece in STREAM.as_bytes().chunks(size) {
                s.feed(piece, &mut out).unwrap();
            }
            s.finish(&mut out).unwrap();
            assert_eq!(out, whole, "pieces of {size}");
        }
    }

    #[test]
    fn a_stream_that_breaks_off_is_an_error_and_one_without_done_still_ends() {
        let cut = STREAM.find("finish_reason").unwrap() - 60;
        let mut out = Vec::new();
        let mut s = Stream::new("m");
        s.feed(&STREAM.as_bytes()[..cut], &mut out).unwrap();
        assert_eq!(
            s.finish(&mut out).unwrap_err().kind(),
            ErrorKind::StreamBroken
        );

        let no_done = STREAM.replace("data: [DONE]\n\n", "");
        let mut out = Vec::new();
        let mut s = Stream::new("m");
        s.feed(no_done.as_bytes(), &mut out).unwrap();
        s.finish(&mut out).unwrap();
        assert_eq!(events(&out).last().unwrap().0, "message_stop");

        let mut out = Vec::new();
        let mut s = Stream::new("m");
        s.feed(
            b"data: {\"error\":{\"message\":\"out of memory\"}}\n\n",
            &mut out,
        )
        .unwrap();
        s.finish(&mut out).unwrap();
        let e = events(&out);
        assert_eq!(e[1].0, "error");
        assert!(e[1].1["error"]["message"]
            .as_str()
            .unwrap()
            .contains("out of memory"));
    }

    #[test]
    fn an_engine_error_keeps_its_status_in_anthropic_s_form() {
        let out = giong_json::parse_bytes(&error(
            400,
            br#"{"error":{"message":"the request exceeds the context size","type":"invalid_request_error"}}"#,
        ))
        .unwrap();
        assert_eq!(out["error"]["type"], "invalid_request_error");
        assert!(out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("context size"));
        let out = giong_json::parse_bytes(&error(500, b"crashed")).unwrap();
        assert_eq!(out["error"]["type"], "api_error");
    }

    /// `BODY=file cargo test --release -p giong-gateway time_a_translation -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn time_a_translation() {
        let body = std::fs::read(std::env::var("BODY").unwrap()).unwrap();
        let n = 2000;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(giong_json::parse_bytes(&body).unwrap());
        }
        let parse = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(request(&body, None).unwrap());
        }
        println!(
            "{} bytes: parse {parse:?}, translate {:?}",
            body.len(),
            t.elapsed() / n
        );
    }
}
