//! Providers' own APIs as engines ([`Engine::OpenAi`], [`Engine::Anthropic`]):
//! how each takes its key, and the marks for its prompt cache
//! ([`Backend::cache_hints`](crate::Backend::cache_hints)).
//!
//! The hints are the one place where the gateway changes a request's body
//! beyond its `model`, so they are made as edits to the bytes the client
//! sent ([`scan::Edit`]): everything else reaches the provider as it came,
//! and a request the client marked for the cache itself is not touched.
//!
//! Anthropic caches what precedes a block with a `cache_control`, at most
//! four per request, or, with a `cache_control` at the top level of the
//! request, what precedes its last block (which only pays when the next
//! request repeats all of it, as the next turn of a conversation does).
//! It charges a prompt written to the cache more than one it only reads,
//! so the gateway marks what it has seen repeat ([`Seen`]): the tools and
//! system prompt from the second request that has them, and a request
//! that goes on from one sent before. OpenAI caches by itself, and takes a
//! `prompt_cache_key` that says which requests share a prefix.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use giong_http::client::RequestBuilder;
use giong_json::Value;

use crate::config::Engine;
use crate::error::{Error, ErrorKind};
use crate::route;
use crate::scan::{self, Edit, Scanned};

/// The `anthropic-version` sent for a client that named none: the first
/// stable one, which every later one is compatible with by default.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Which headers carry a backend's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyForm {
    /// `Authorization: Bearer` and `x-api-key`: an engine someone runs
    /// reads one or the other.
    Both,
    /// `Authorization: Bearer` alone.
    Bearer,
    /// `x-api-key` alone.
    XApiKey,
}

impl KeyForm {
    /// How `engine` takes its key on `path`: Anthropic's own API reads
    /// `x-api-key` on the Messages API and its model list, and a bearer
    /// token on its OpenAI compatibility endpoint; OpenAI's a bearer token.
    pub(crate) fn of(engine: Engine, path: &str) -> KeyForm {
        match engine {
            Engine::OpenAi => KeyForm::Bearer,
            Engine::Anthropic if openai_path(path) => KeyForm::Bearer,
            Engine::Anthropic => KeyForm::XApiKey,
            _ => KeyForm::Both,
        }
    }

    /// `req` with `key` in this form's headers.
    pub(crate) fn put(self, req: RequestBuilder, key: &str) -> RequestBuilder {
        match self {
            KeyForm::Both => req
                .header("authorization", format!("Bearer {key}"))
                .header("x-api-key", key),
            KeyForm::Bearer => req.header("authorization", format!("Bearer {key}")),
            KeyForm::XApiKey => req.header("x-api-key", key),
        }
    }
}

/// Whether `path` is of the OpenAI API (the Anthropic API's are
/// `/v1/messages`, `/v1/messages/count_tokens` and the model list).
fn openai_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/chat/completions" | "/v1/completions" | "/v1/embeddings" | "/v1/responses"
    )
}

/// Whether a request to `engine` on `path` needs an `anthropic-version`
/// header: Anthropic's own API refuses one without.
pub(crate) fn needs_version(engine: Engine, path: &str) -> bool {
    engine == Engine::Anthropic && !openai_path(path)
}

/// `GIONG-E4419`: the provider at `url` answered `401` to the backend's
/// key. Its answer is not passed on: it is about the gateway's key, not
/// the client's, and may quote a part of it.
pub(crate) fn key_refused(model: &str, engine: Engine, url: &str, has_key: bool) -> Error {
    let key = if has_key {
        "refused the backend's API key"
    } else {
        "asked for an API key and the backend has none"
    };
    Error::new(
        ErrorKind::UpstreamKeyRefused,
        format!(
            "model \"{model}\": {} at {url} {key} (it answered 401)",
            engine.name()
        ),
    )
}

/// What a block is marked with: the default cache lifetime (5 minutes at
/// the time of writing).
const MARK: &[u8] = br#","cache_control":{"type":"ephemeral"}"#;

/// The edits that mark the request `body` for `engine`'s prompt cache on
/// `path`, added to `edits`; none when the client marked it itself, or
/// when there is nothing to mark.
pub(crate) fn hints(
    engine: Engine,
    path: &str,
    body: &[u8],
    scanned: &Scanned,
    edits: &mut Vec<Edit>,
) {
    static SENT: OnceLock<Seen> = OnceLock::new();
    hints_seen(
        engine,
        path,
        body,
        scanned,
        edits,
        SENT.get_or_init(|| Seen::new(SEEN_SLOTS)),
    );
}

/// [`hints`] with the record of what was sent before given by the caller.
pub(crate) fn hints_seen(
    engine: Engine,
    path: &str,
    body: &[u8],
    scanned: &Scanned,
    edits: &mut Vec<Edit>,
    seen: &Seen,
) {
    match (engine, path) {
        (Engine::Anthropic, "/v1/messages") => anthropic(body, scanned, edits, seen),
        (Engine::OpenAi, "/v1/chat/completions") => openai(body, scanned, edits),
        _ => {}
    }
}

/// How many digests the gateway's record of what it sent holds (128 KiB,
/// allocated with the first request a backend with hints gets).
const SEEN_SLOTS: usize = 1 << 14;

/// What this gateway has sent to Anthropic, as digests: of each request's
/// tools and system prompt, and of each request's conversation. Anthropic
/// charges a prompt written to its cache more than one it only reads, so
/// a prompt is marked only once the gateway has seen it before: one that
/// is never sent again is never written.
///
/// A fixed table shared by the workers, two places for each digest. A
/// digest pushed out by others is noted again the next time it is sent,
/// and marked the time after.
pub(crate) struct Seen {
    /// Keys the digests, so that no one outside can make two prompts meet.
    key: u64,
    slots: Box<[AtomicU64]>,
}

impl Seen {
    /// A record of `slots` digests (a power of two, at least two).
    pub(crate) fn new(slots: usize) -> Seen {
        assert!(slots.is_power_of_two() && slots >= 2);
        Seen {
            key: route::random_key(),
            slots: (0..slots).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn places(&self, digest: u64) -> (u64, usize, usize) {
        let mask = self.slots.len() - 1;
        let d = digest | 1; // 0 is an empty place
        let first = (d >> 1) as usize & mask;
        let second = (d >> 33) as usize & mask;
        (d, first, if second == first { first ^ 1 } else { second })
    }

    /// Whether `digest` was noted before.
    fn has(&self, digest: u64) -> bool {
        let (d, first, second) = self.places(digest);
        self.slots[first].load(Ordering::Relaxed) == d
            || self.slots[second].load(Ordering::Relaxed) == d
    }

    /// Notes `digest`; whether it was noted before.
    fn note(&self, digest: u64) -> bool {
        if self.has(digest) {
            return true;
        }
        let (d, first, second) = self.places(digest);
        let place = if self.slots[first].load(Ordering::Relaxed) == 0 {
            first
        } else if self.slots[second].load(Ordering::Relaxed) == 0 || d >> 63 == 1 {
            second
        } else {
            first
        };
        self.slots[place].store(d, Ordering::Relaxed);
        false
    }
}

/// A translated request (`body`, made by the gateway for an engine that
/// speaks only OpenAI's API) with OpenAI's hint.
pub(crate) fn hint_translated(body: Vec<u8>) -> Vec<u8> {
    let Ok(scanned) = scan::scan(&body) else {
        return body;
    };
    let mut edits = Vec::new();
    openai(&body, &scanned, &mut edits);
    if edits.is_empty() {
        body
    } else {
        scan::apply(&body, edits)
    }
}

/// Whether `body` has the JSON string `"word"` anywhere, as a key or as a
/// whole value. A quote inside a string is written `\"`, so the bytes
/// `"word"` are never a part of a longer string. A key written with
/// escapes is not found: the scanner reads those at the top level
/// ([`Scanned::cache_set`]), and each object that gets a mark is read
/// first ([`mark_object`]).
fn has_string(body: &[u8], word: &str) -> bool {
    let mut quoted = Vec::with_capacity(word.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(word.as_bytes());
    quoted.push(b'"');
    body.windows(quoted.len())
        .any(|w| w[0] == b'"' && w == quoted)
}

/// Where the body's closing brace is.
fn end_of_object(body: &[u8]) -> Option<usize> {
    body.iter().rposition(|&c| c == b'}')
}

/// The mark, to go in before the closing brace of the object at `item`,
/// when `block`, the same object read, has a member and no `cache_control`
/// of its own (written with escapes, or the search above had found it).
fn mark_object(item: &Range<usize>, block: &Value) -> Option<Edit> {
    let members = block.as_object()?;
    if members.is_empty() || members.contains_key("cache_control") {
        return None;
    }
    let at = item.end - 1;
    Some(Edit {
        at: at..at,
        with: MARK.to_vec(),
    })
}

/// Anthropic's Messages API. The request's stable part ends with its
/// `system` (tools come before it in the prompt), so its last block is
/// marked, or without a `system` the last tool; and from the second turn
/// on, the request itself, which caches up to its last block for the turn
/// after it. A first turn is not marked whole: the request may be the only
/// one with that prompt, and a prompt written to the cache costs more
/// than one that is not.
fn anthropic(body: &[u8], scanned: &Scanned, edits: &mut Vec<Edit>, seen: &Seen) {
    if scanned.cache_set || has_string(body, "cache_control") {
        return;
    }
    let [system, tools, messages] = &scanned.prompt;
    // An `instructions` starts the prompt for routing only: the Messages
    // API has no such field, and the gateway marks none it does not know.
    let system = if scanned.instructions { &None } else { system };
    // The tools and the system prompt, in the order Anthropic reads them:
    // marked from the second request that has them.
    let shared = route::digest(seen.key, body, &[tools.clone(), system.clone()]);
    let marked = system
        .as_ref()
        .and_then(|span| mark_system(body, span))
        .or_else(|| {
            let last = scan::items(body, tools.clone()?)?.pop()?;
            let tool = giong_json::parse_bytes(body.get(last.clone())?).ok()?;
            mark_object(&last, &tool)
        });
    if let Some(mark) = marked {
        if seen.note(shared) {
            edits.push(mark);
        }
    }
    // The conversation: marked when it goes on from a request sent before
    // (its messages start with all of that request's, and more follow). A
    // request whose last message alone is new each time, after examples
    // that stay, is not: its mark would write the whole prompt anew every
    // time.
    let turns = messages
        .as_ref()
        .and_then(|span| scan::items(body, span.clone()))
        .unwrap_or_default();
    let mut chain = !shared;
    let mut goes_on = false;
    for (n, turn) in turns.iter().enumerate() {
        chain = route::chain(chain, &body[turn.clone()]);
        if n + 1 < turns.len() {
            goes_on |= seen.has(chain);
        } else {
            seen.note(chain);
        }
    }
    if goes_on {
        if let Some(at) = end_of_object(body) {
            edits.push(Edit {
                at: at..at,
                with: MARK.to_vec(),
            });
        }
    }
}

/// The edit that marks the `system` at `span`: a string becomes one text
/// block with the mark, an array gets the mark in its last block. An empty
/// text cannot be cached (and Anthropic refuses an empty block), so it is
/// left alone.
fn mark_system(body: &[u8], span: &Range<usize>) -> Option<Edit> {
    let value = body.get(span.clone())?;
    match value.first()? {
        b'"' => {
            let text = giong_json::parse_bytes(value).ok()?;
            if text.as_str()?.trim().is_empty() {
                return None;
            }
            let mut with = Vec::with_capacity(value.len() + 64);
            with.extend_from_slice(br#"[{"type":"text","text":"#);
            with.extend_from_slice(value);
            with.extend_from_slice(MARK);
            with.extend_from_slice(b"}]");
            Some(Edit {
                at: span.clone(),
                with,
            })
        }
        b'[' => {
            let last = scan::items(body, span.clone())?.pop()?;
            let block = giong_json::parse_bytes(body.get(last.clone())?).ok()?;
            let text = block.get("text").and_then(|t| t.as_str())?;
            if block.get("type").and_then(|t| t.as_str()) != Some("text") || text.trim().is_empty()
            {
                return None;
            }
            mark_object(&last, &block)
        }
        _ => None,
    }
}

/// The key the prompt cache key is hashed with: fixed, so that every
/// gateway and every start of one gives a prefix the same key.
const CACHE_KEY: u64 = 0x6769_6f6e_672d_6b65;

/// OpenAI's Chat Completions: a `prompt_cache_key` made from what the
/// requests of one application share, its tools and its leading system
/// and developer messages. A request with neither has no stable prefix
/// the gateway can tell, and gets none.
fn openai(body: &[u8], scanned: &Scanned, edits: &mut Vec<Edit>) {
    if scanned.cache_set {
        return;
    }
    let [_, tools, messages] = &scanned.prompt;
    let mut parts: Vec<Option<Range<usize>>> = vec![tools.clone()];
    let leading = messages
        .as_ref()
        .and_then(|span| scan::items(body, span.clone()))
        .unwrap_or_default();
    for item in leading {
        let role = giong_json::parse_bytes(&body[item.clone()])
            .ok()
            .and_then(|m| m.get("role").and_then(|r| r.as_str()).map(str::to_owned));
        if !matches!(role.as_deref(), Some("system" | "developer")) {
            break;
        }
        parts.push(Some(item));
    }
    if parts.iter().all(Option::is_none) {
        return;
    }
    let Some(at) = end_of_object(body) else {
        return;
    };
    let key = route::digest(CACHE_KEY, body, &parts);
    edits.push(Edit {
        at: at..at,
        with: format!(",\"prompt_cache_key\":\"giong-{key:016x}\"").into_bytes(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `body` after the hints of `engine` on `path`, and whether it changed,
    /// for a gateway that sent the same body once before.
    fn hinted(engine: Engine, path: &str, body: &str) -> (Value, bool) {
        hinted_after(engine, path, &[body], body)
    }

    /// The same for a gateway that sent `earlier` before, in that order.
    fn hinted_after(engine: Engine, path: &str, earlier: &[&str], body: &str) -> (Value, bool) {
        // A fixed key: with a random one, the digests of two earlier requests
        // now and then push out the one a test asks for.
        let seen = Seen {
            key: 1,
            ..Seen::new(SEEN_SLOTS)
        };
        for sent in earlier {
            let scanned = scan::scan(sent.as_bytes()).expect("the test's body scans");
            hints_seen(
                engine,
                path,
                sent.as_bytes(),
                &scanned,
                &mut Vec::new(),
                &seen,
            );
        }
        let scanned = scan::scan(body.as_bytes()).expect("the test's body scans");
        let mut edits = Vec::new();
        hints_seen(engine, path, body.as_bytes(), &scanned, &mut edits, &seen);
        let changed = !edits.is_empty();
        let out = scan::apply(body.as_bytes(), edits);
        // What goes to the provider is still a body the gateway accepts.
        scan::scan(&out).expect("the hinted body scans");
        (
            giong_json::parse_bytes(&out).expect("the hinted body is JSON"),
            changed,
        )
    }

    fn anthropic(body: &str) -> (Value, bool) {
        hinted(Engine::Anthropic, "/v1/messages", body)
    }

    fn openai(body: &str) -> (Value, bool) {
        hinted(Engine::OpenAi, "/v1/chat/completions", body)
    }

    fn json(text: &str) -> Value {
        giong_json::parse_bytes(text.as_bytes()).expect("the test's JSON")
    }

    const EPHEMERAL: &str = r#"{"type":"ephemeral"}"#;

    #[test]
    fn a_system_string_becomes_a_marked_block() {
        let (out, changed) = anthropic(
            r#"{"model":"m","system":"You are \"terse\".","messages":[{"role":"user","content":"hi"}]}"#,
        );
        assert!(changed);
        assert_eq!(
            out.get("system"),
            Some(&json(
                r#"[{"type":"text","text":"You are \"terse\".","cache_control":{"type":"ephemeral"}}]"#
            ))
        );
        // A first turn: the request itself is not marked.
        assert_eq!(out.get("cache_control"), None);
        assert_eq!(
            out.get("messages"),
            Some(&json(r#"[{"role":"user","content":"hi"}]"#))
        );
    }

    #[test]
    fn the_last_system_block_is_marked_and_a_second_turn_marks_the_request() {
        let turn = |messages: &str| {
            format!(
                r#"{{"model":"m","max_tokens":9,
                "system":[{{"type":"text","text":"a"}}, {{"type":"text","text":"b"}} ],
                "tools":[{{"name":"t","input_schema":{{}}}}],
                "messages":[{messages}] }}"#
            )
        };
        let first = turn(r#"{"role":"user","content":"1"}"#);
        let second = turn(
            r#"{"role":"user","content":"1"},{"role":"assistant","content":"2"},
               {"role":"user","content":"3"}"#,
        );
        let (out, _) = hinted_after(Engine::Anthropic, "/v1/messages", &[&first], &second);
        assert_eq!(
            out.get("system"),
            Some(&json(
                r#"[{"type":"text","text":"a"},{"type":"text","text":"b","cache_control":{"type":"ephemeral"}}]"#
            ))
        );
        // The system's mark covers the tools before it.
        assert_eq!(
            out.get("tools"),
            Some(&json(r#"[{"name":"t","input_schema":{}}]"#))
        );
        assert_eq!(out.get("cache_control"), Some(&json(EPHEMERAL)));
        assert_eq!(out.get("max_tokens"), Some(&json("9")));
    }

    #[test]
    fn a_prompt_is_marked_only_once_it_was_sent_before() {
        let ask = |system: &str, messages: &str| {
            format!(r#"{{"model":"m","system":"{system}","messages":[{messages}]}}"#)
        };
        let anthropic = |earlier: &[&str], body: &str| {
            hinted_after(Engine::Anthropic, "/v1/messages", earlier, body)
        };
        let one = ask("s", r#"{"role":"user","content":"1"}"#);
        let other = ask("s", r#"{"role":"user","content":"other"}"#);
        let two = ask(
            "s",
            r#"{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"}"#,
        );

        // The first request with a system prompt goes on as it came: a
        // prompt that is never sent again is never written to the cache.
        let (out, changed) = anthropic(&[], &one);
        assert!(!changed);
        assert_eq!(out, json(&one));
        // So does a conversation's later turn that this gateway sees first.
        assert!(!anthropic(&[], &two).1);
        // Another system prompt's requests do not count.
        let elsewhere = ask("t", r#"{"role":"user","content":"1"}"#);
        assert!(!anthropic(&[&elsewhere], &one).1);

        // The second request with the system prompt has it marked, and
        // not the request: another question starts another conversation.
        let (out, changed) = anthropic(&[&one], &other);
        assert!(changed);
        assert!(out.get("system").unwrap().as_array().is_some());
        assert_eq!(out.get("cache_control"), None);
        // The same request again is not a conversation going on either.
        assert_eq!(anthropic(&[&one], &one).0.get("cache_control"), None);

        // The next turn of a request sent before is marked as a whole.
        let (out, _) = anthropic(&[&one], &two);
        assert_eq!(out.get("cache_control"), Some(&json(EPHEMERAL)));
        // Examples that stay with a last message of its own each time:
        // no request goes on from another, so none is marked as a whole.
        let shot = |q: &str| {
            ask(
                "s",
                &format!(
                    r#"{{"role":"user","content":"1"}},{{"role":"assistant","content":"2"}},{{"role":"user","content":"{q}"}}"#
                ),
            )
        };
        let (out, changed) = anthropic(&[&shot("a"), &shot("b")], &shot("c"));
        assert!(changed, "the system prompt is marked");
        assert_eq!(out.get("cache_control"), None);
        // The same conversation under another system prompt is another.
        let moved = ask(
            "t",
            r#"{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"}"#,
        );
        assert_eq!(anthropic(&[&one], &moved).0.get("cache_control"), None);
    }

    #[test]
    fn what_was_sent_is_remembered_within_a_fixed_table() {
        let seen = Seen::new(4);
        assert!(!seen.has(7));
        assert!(!seen.note(7));
        assert!(seen.has(7) && seen.note(7));
        // More digests than places: the table stays its size, and a
        // digest pushed out is noted anew.
        for d in 100..200u64 {
            seen.note(d.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        assert_eq!(seen.slots.len(), 4);
        let last = 199u64.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        assert!(seen.has(last));
        if !seen.has(7) {
            assert!(!seen.note(7));
            assert!(seen.note(7));
        }
        // 0 and 1 are one digest (0 marks an empty place): still found.
        let seen = Seen::new(2);
        assert!(!seen.note(0));
        assert!(seen.note(0));
    }

    #[test]
    fn without_a_system_the_last_tool_is_marked() {
        for system in ["", r#""system":"  ","#, r#""system":[],"#] {
            let body = format!(
                r#"{{"model":"m",{system}"tools":[{{"name":"a"}},{{"name":"b","input_schema":{{}}}}],
                    "messages":[{{"role":"user","content":"hi"}}]}}"#
            );
            let (out, _) = anthropic(&body);
            assert_eq!(
                out.get("tools"),
                Some(&json(
                    r#"[{"name":"a"},{"name":"b","input_schema":{},"cache_control":{"type":"ephemeral"}}]"#
                )),
                "{body}"
            );
        }
    }

    #[test]
    fn a_request_the_client_marked_is_left_alone() {
        for body in [
            r#"{"model":"m","cache_control":{"type":"ephemeral"},"system":"s","messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"}]}"#,
            r#"{"model":"m","system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"}]}"#,
            r#"{"model":"m","system":"s","messages":[{"role":"user","content":[{"type":"text","text":"1","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":"2"}]}"#,
        ] {
            let (out, changed) = anthropic(body);
            assert!(!changed, "{body}");
            assert_eq!(out, json(body));
        }
    }

    #[test]
    fn the_words_in_a_text_are_not_a_mark() {
        // The text says "cache_control" in quotes: in JSON, \"cache_control\".
        let (out, changed) = anthropic(
            r#"{"model":"m","system":"Explain \"cache_control\" to me.","messages":[{"role":"user","content":"hi"}]}"#,
        );
        assert!(changed);
        assert!(out.get("system").is_some_and(|s| s.as_array().is_some()));
    }

    #[test]
    fn a_mark_written_with_escapes_is_still_the_client_s() {
        for body in [
            // At the top level, in the last system block, in the last tool.
            r#"{"model":"m","cache\u005fcontrol":{"type":"ephemeral"},"system":"s","messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"}]}"#,
            r#"{"model":"m","system":[{"type":"text","text":"s","cache\u005fcontrol":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"1"}]}"#,
            r#"{"model":"m","tools":[{"name":"t","cache\u005fcontrol":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"1"}]}"#,
        ] {
            let (out, changed) = anthropic(body);
            assert!(!changed, "{body}");
            assert_eq!(out, json(body));
        }
        let (_, changed) = openai(
            r#"{"model":"m","prompt\u005fcache_key":"mine","messages":[{"role":"system","content":"s"}]}"#,
        );
        assert!(!changed);
    }

    #[test]
    fn nothing_to_mark_changes_nothing() {
        for body in [
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"model":"m","system":"","tools":[],"messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"model":"m","system":[{"type":"text","text":""}],"messages":"x"}"#,
            r#"{"model":"m","system":7,"tools":[{}],"messages":[]}"#,
        ] {
            let (out, changed) = anthropic(body);
            assert!(!changed, "{body}");
            assert_eq!(out, json(body));
        }
    }

    #[test]
    fn an_instructions_field_is_not_a_system_prompt_to_mark() {
        // `instructions` is the Responses API's; in a Messages request it
        // is a field the gateway knows nothing of, and stays as sent.
        let body = r#"{"model":"m","instructions":"Be brief.","messages":[{"role":"user","content":"hi"}]}"#;
        let (out, changed) = hinted(Engine::Anthropic, "/v1/messages", body);
        assert!(!changed, "{out}");
        // With tools, the last tool is marked, as without a `system`.
        let body = r#"{"model":"m","instructions":"Be brief.","tools":[{"name":"f","input_schema":{}}],"messages":[]}"#;
        let (out, changed) = hinted(Engine::Anthropic, "/v1/messages", body);
        assert!(changed);
        assert_eq!(out["instructions"], "Be brief.");
        assert_eq!(out["tools"][0]["cache_control"]["type"], "ephemeral");
        // Beside a `system`, the `system` is marked.
        let body = r#"{"model":"m","instructions":"Be brief.","system":"Be kind.","messages":[]}"#;
        let (out, changed) = hinted(Engine::Anthropic, "/v1/messages", body);
        assert!(changed);
        assert_eq!(out["instructions"], "Be brief.");
        assert_eq!(out["system"][0]["text"], "Be kind.");
    }

    #[test]
    fn only_the_messages_api_and_chat_completions_get_hints() {
        let body = r#"{"model":"m","system":"s","messages":[{"role":"user","content":"hi"}]}"#;
        for (engine, path) in [
            (Engine::Anthropic, "/v1/messages/count_tokens"),
            (Engine::Anthropic, "/v1/chat/completions"),
            (Engine::OpenAi, "/v1/completions"),
            (Engine::OpenAi, "/v1/embeddings"),
            (Engine::OpenAi, "/v1/responses"),
            (Engine::LlamaCpp, "/v1/messages"),
        ] {
            assert!(!hinted(engine, path, body).1, "{engine:?} {path}");
        }
    }

    #[test]
    fn a_cache_key_names_the_tools_and_the_leading_system_messages() {
        let request = |system: &str, user: &str| {
            format!(
                r#"{{"model":"m","tools":[{{"type":"function","function":{{"name":"t"}}}}],
                    "messages":[{{"role":"developer","content":"{system}"}},
                                {{"role":"user","content":"{user}"}}]}}"#
            )
        };
        let key = |body: &str| {
            let (out, changed) = openai(body);
            assert!(changed, "{body}");
            out.get("prompt_cache_key")
                .and_then(|k| k.as_str())
                .expect("a key")
                .to_owned()
        };
        let a = key(&request("Be brief.", "one"));
        assert!(a.starts_with("giong-") && a.len() == 22, "{a}");
        // The conversation does not change the key; the system prompt does.
        assert_eq!(a, key(&request("Be brief.", "two")));
        assert_ne!(a, key(&request("Be long.", "one")));
        // The rest of the request is as it was.
        let (out, _) = openai(&request("Be brief.", "one"));
        let mut expected = json(&request("Be brief.", "one"));
        if let Value::Object(o) = &mut expected {
            o.insert("prompt_cache_key", Value::from(a.as_str()));
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn a_request_with_a_key_or_no_stable_prefix_gets_no_cache_key() {
        for body in [
            r#"{"model":"m","prompt_cache_key":"mine","messages":[{"role":"system","content":"s"}]}"#,
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"model":"m","messages":"x"}"#,
        ] {
            let (out, changed) = openai(body);
            assert!(!changed, "{body}");
            assert_eq!(out, json(body));
        }
    }

    #[test]
    fn a_translated_request_gets_the_cache_key() {
        let body = br#"{"model":"m","messages":[{"role":"system","content":"s"},{"role":"user","content":"hi"}]}"#;
        let out = hint_translated(body.to_vec());
        let out = giong_json::parse_bytes(&out).expect("JSON");
        assert!(out.get("prompt_cache_key").is_some());
        // Not JSON: passed on as it is.
        assert_eq!(hint_translated(b"{".to_vec()), b"{");
    }

    #[test]
    fn each_provider_gets_its_key_where_it_reads_it() {
        assert_eq!(
            KeyForm::of(Engine::OpenAi, "/v1/chat/completions"),
            KeyForm::Bearer
        );
        assert_eq!(
            KeyForm::of(Engine::Anthropic, "/v1/messages"),
            KeyForm::XApiKey
        );
        assert_eq!(
            KeyForm::of(Engine::Anthropic, "/v1/models"),
            KeyForm::XApiKey
        );
        assert_eq!(
            KeyForm::of(Engine::Anthropic, "/v1/chat/completions"),
            KeyForm::Bearer
        );
        assert_eq!(KeyForm::of(Engine::LlamaCpp, "/v1/messages"), KeyForm::Both);
        assert!(needs_version(
            Engine::Anthropic,
            "/v1/messages/count_tokens"
        ));
        assert!(!needs_version(Engine::Anthropic, "/v1/chat/completions"));
        assert!(!needs_version(Engine::Vllm, "/v1/messages"));
    }
}
