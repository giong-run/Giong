//! The request scanner: one pass over a request body that checks it is a
//! JSON object, strictly, and finds the top-level fields the gateway
//! routes on (`model`, `stream`, and where the prompt is) without building
//! a document.
//!
//! The engine gets the body's bytes as they are (only `model`'s value may
//! be swapped, [`replace_model`]), so the scanner must judge a body as a
//! strict parser does: a body one reads one way and another reads another
//! way is how requests are smuggled past a gateway. It accepts what
//! giong-json accepts, with the same depth limit; the fuzz target `scan`
//! checks the two agree. It refuses a key repeated at the top level (the
//! engine might read the other `model`), and leaves repeats deeper down to
//! the engine, which reads them for itself.

use std::ops::Range;

/// The deepest nesting of arrays and objects accepted: giong-json's default.
pub(crate) const MAX_DEPTH: usize = 128;

/// What the scanner found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scanned {
    /// The value of the top-level `model` string, escapes decoded.
    pub(crate) model: Option<String>,
    /// Where the `model` string is in the body, quotes included.
    pub(crate) model_span: Option<Range<usize>>,
    /// The top-level `stream`: `true`, or `false` when it is `false`,
    /// `null` or absent.
    pub(crate) stream: bool,
    /// Where the values of the top-level fields that make up the prompt
    /// are in the body, in the order an engine puts them in its prompt:
    /// `system` (or `instructions`, for responses), `tools`, then
    /// `messages` (or `prompt` or `input`, for completions, embeddings and
    /// responses). Routing hashes these bytes to send a
    /// conversation back to the engine that holds its cache.
    pub(crate) prompt: [Option<Range<usize>>; 3],
    /// Whether the body has a top-level `cache_control` or
    /// `prompt_cache_key` (escapes decoded): the client set the provider's
    /// prompt cache up itself.
    pub(crate) cache_set: bool,
    /// Whether the first of `prompt` is an `instructions` and not a
    /// `system`: it starts the prompt for routing, but it is not a field
    /// of the Messages API, so nothing is marked in it.
    pub(crate) instructions: bool,
}

/// Why a body was refused, and about where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanError {
    pub(crate) detail: &'static str,
    pub(crate) at: usize,
}

type Result<T> = std::result::Result<T, ScanError>;

fn fail<T>(detail: &'static str, at: usize) -> Result<T> {
    Err(ScanError { detail, at })
}

/// Scans `body`, which must hold one JSON object and nothing else.
pub(crate) fn scan(body: &[u8]) -> Result<Scanned> {
    if let Err(e) = std::str::from_utf8(body) {
        return fail("the body is not UTF-8", e.valid_up_to());
    }
    let mut s = Scanner { b: body, pos: 0 };
    s.ws();
    if s.peek() != Some(b'{') {
        return fail("the body is not a JSON object", s.pos);
    }
    s.pos += 1;
    let mut out = Scanned {
        model: None,
        model_span: None,
        stream: false,
        prompt: [None, None, None],
        cache_set: false,
        instructions: false,
    };
    // The top-level keys so far, decoded, to refuse repeats.
    let mut keys: Vec<String> = Vec::new();
    s.ws();
    if s.peek() == Some(b'}') {
        s.pos += 1;
    } else {
        loop {
            s.ws();
            let key_at = s.pos;
            if s.peek() != Some(b'"') {
                return fail("expected a key in quotes", s.pos);
            }
            let key = s.string(true)?.unwrap_or_default();
            if keys.contains(&key) {
                return fail("a top-level key is repeated", key_at);
            }
            s.ws();
            if s.peek() != Some(b':') {
                return fail("expected ':' after a key", s.pos);
            }
            s.pos += 1;
            s.ws();
            match key.as_str() {
                "model" => {
                    let start = s.pos;
                    if s.peek() != Some(b'"') {
                        return fail("\"model\" is not a string", s.pos);
                    }
                    out.model = s.string(true)?;
                    out.model_span = Some(start..s.pos);
                }
                "stream" => {
                    let at = s.pos;
                    out.stream = match s.peek() {
                        Some(b't') => {
                            s.literal(b"true")?;
                            true
                        }
                        Some(b'f') => {
                            s.literal(b"false")?;
                            false
                        }
                        Some(b'n') => {
                            s.literal(b"null")?;
                            false
                        }
                        _ => return fail("\"stream\" is not true or false", at),
                    };
                }
                _ => {
                    let start = s.pos;
                    s.value(1)?;
                    let slot = match key.as_str() {
                        "system" => Some(0),
                        // The Responses API's name for it. A body with
                        // both is a Messages request with a field of its
                        // own: its `system` is the prompt's start.
                        "instructions" if out.prompt[0].is_none() => {
                            out.instructions = true;
                            Some(0)
                        }
                        "tools" => Some(1),
                        "messages" | "prompt" | "input" => Some(2),
                        "cache_control" | "prompt_cache_key" => {
                            out.cache_set = true;
                            None
                        }
                        _ => None,
                    };
                    // A body with both `messages` and `prompt` is the
                    // engine's to refuse; the first one routes.
                    if let Some(i) = slot {
                        if key == "system" && out.instructions {
                            out.instructions = false;
                            out.prompt[0] = None;
                        }
                        if out.prompt[i].is_none() {
                            out.prompt[i] = Some(start..s.pos);
                        }
                    }
                }
            }
            keys.push(key);
            s.ws();
            match s.peek() {
                Some(b',') => s.pos += 1,
                Some(b'}') => {
                    s.pos += 1;
                    break;
                }
                None => return fail("the body ends inside the object", s.pos),
                _ => return fail("expected ',' or '}'", s.pos),
            }
        }
    }
    s.ws();
    if s.pos != body.len() {
        return fail("bytes follow the object", s.pos);
    }
    Ok(out)
}

/// `body` with the string at `span` (quotes included) replaced by `model`
/// as a JSON string.
pub(crate) fn replace_model(body: &[u8], span: Range<usize>, model: &str) -> Vec<u8> {
    let mut quoted = String::with_capacity(model.len() + 2);
    giong_json::write_str(&mut quoted, model);
    let mut out = Vec::with_capacity(body.len() - span.len() + quoted.len());
    out.extend_from_slice(&body[..span.start]);
    out.extend_from_slice(quoted.as_bytes());
    out.extend_from_slice(&body[span.end..]);
    out
}

/// Where the items of the array at `span` are in `body`, a body [`scan`]
/// accepted; `None` when the value there is not an array.
pub(crate) fn items(body: &[u8], span: Range<usize>) -> Option<Vec<Range<usize>>> {
    let mut s = Scanner {
        b: body.get(..span.end)?,
        pos: span.start,
    };
    if s.peek() != Some(b'[') {
        return None;
    }
    s.pos += 1;
    let mut out = Vec::new();
    loop {
        s.ws();
        if s.peek() == Some(b']') {
            break;
        }
        let start = s.pos;
        s.value(2).ok()?;
        out.push(start..s.pos);
        s.ws();
        if s.peek() != Some(b',') {
            break;
        }
        s.pos += 1;
    }
    Some(out)
}

/// One change to a body: the bytes at `at` (none, for an insertion) give
/// way to `with`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub(crate) at: Range<usize>,
    pub(crate) with: Vec<u8>,
}

/// `body` with `edits` made, which must not overlap; two insertions at
/// one place go in in the order given.
pub(crate) fn apply(body: &[u8], mut edits: Vec<Edit>) -> Vec<u8> {
    edits.sort_by_key(|e| e.at.start);
    let grown: usize = edits.iter().map(|e| e.with.len()).sum();
    let mut out = Vec::with_capacity(body.len() + grown);
    let mut at = 0;
    for e in &edits {
        out.extend_from_slice(&body[at..e.at.start]);
        out.extend_from_slice(&e.with);
        at = e.at.end;
    }
    out.extend_from_slice(&body[at..]);
    out
}

struct Scanner<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.pos += 1;
        }
    }

    fn literal(&mut self, word: &'static [u8]) -> Result<()> {
        if self.b[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(())
        } else if word.starts_with(&self.b[self.pos..]) {
            fail("the body ends inside a literal", self.b.len())
        } else {
            fail("not a JSON value", self.pos)
        }
    }

    /// Skips one value whose container, if it is one, opens at `depth + 1`.
    /// Iterative: a deep body costs a small stack of its own, not the
    /// thread's.
    fn value(&mut self, depth: usize) -> Result<()> {
        // `true` for an object, `false` for an array, innermost last.
        let mut open: Vec<bool> = Vec::new();
        loop {
            // A value.
            self.ws();
            match self.peek() {
                Some(c @ (b'{' | b'[')) => {
                    if depth + open.len() >= MAX_DEPTH {
                        return fail("arrays and objects nest deeper than 128", self.pos);
                    }
                    self.pos += 1;
                    self.ws();
                    let object = c == b'{';
                    let close = if object { b'}' } else { b']' };
                    if self.peek() == Some(close) {
                        self.pos += 1;
                    } else {
                        open.push(object);
                        if object {
                            self.key()?;
                        }
                        continue;
                    }
                }
                Some(b'"') => {
                    self.string(false)?;
                }
                Some(b'-' | b'0'..=b'9') => self.number()?,
                Some(b't') => self.literal(b"true")?,
                Some(b'f') => self.literal(b"false")?,
                Some(b'n') => self.literal(b"null")?,
                None => return fail("the body ends where a value should be", self.pos),
                _ => return fail("not a JSON value", self.pos),
            }
            // After a value: close containers, or go on to the next item.
            loop {
                let Some(&object) = open.last() else {
                    return Ok(());
                };
                self.ws();
                let close = if object { b'}' } else { b']' };
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                        if object {
                            self.ws();
                            self.key()?;
                        }
                        break;
                    }
                    Some(c) if c == close => {
                        self.pos += 1;
                        open.pop();
                    }
                    None => return fail("the body ends inside an array or object", self.pos),
                    _ => return fail("expected ',' or the end of the array or object", self.pos),
                }
            }
        }
    }

    /// A key and its colon, inside a nested object.
    fn key(&mut self) -> Result<()> {
        if self.peek() != Some(b'"') {
            return fail("expected a key in quotes", self.pos);
        }
        self.string(false)?;
        self.ws();
        if self.peek() != Some(b':') {
            return fail("expected ':' after a key", self.pos);
        }
        self.pos += 1;
        Ok(())
    }

    /// A string at `self.pos` (its opening quote); with `decode`, its
    /// value. The body is known to be UTF-8.
    fn string(&mut self, decode: bool) -> Result<Option<String>> {
        let b = self.b;
        self.pos += 1;
        let start = self.pos;
        let mut out = decode.then(String::new);
        let mut run = start;
        loop {
            // Eight bytes at a time up to the first byte that ends the run
            // (the lowest byte the word test flags is always a real one).
            while let Some(word) = b.get(self.pos..self.pos + 8) {
                let m = special(u64::from_le_bytes(word.try_into().expect("8 bytes")));
                if m != 0 {
                    self.pos += (m.trailing_zeros() / 8) as usize;
                    break;
                }
                self.pos += 8;
            }
            let Some(&c) = b.get(self.pos) else {
                return fail("the body ends inside a string", self.pos);
            };
            match c {
                b'"' => {
                    if let Some(out) = &mut out {
                        push(out, &b[run..self.pos]);
                    }
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    if let Some(out) = &mut out {
                        push(out, &b[run..self.pos]);
                    }
                    let at = self.pos;
                    let ch = match b.get(self.pos + 1) {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => {
                            let hi = self.hex4(self.pos + 2)?;
                            if (0xDC00..0xE000).contains(&hi) {
                                return fail("a UTF-16 low surrogate escape has no high one", at);
                            }
                            if (0xD800..0xDC00).contains(&hi) {
                                if b.get(self.pos + 6) != Some(&b'\\')
                                    || b.get(self.pos + 7) != Some(&b'u')
                                {
                                    if self.pos + 6 >= b.len() {
                                        return fail("the body ends inside a string", b.len());
                                    }
                                    return fail(
                                        "a UTF-16 high surrogate escape has no low one",
                                        at,
                                    );
                                }
                                let lo = self.hex4(self.pos + 8)?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return fail(
                                        "a UTF-16 high surrogate escape has no low one",
                                        at,
                                    );
                                }
                                self.pos += 6;
                                let c = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                char::from_u32(c).expect("a surrogate pair is a char")
                            } else {
                                char::from_u32(hi).expect("not a surrogate")
                            }
                        }
                        None => return fail("the body ends inside a string", b.len()),
                        _ => return fail("an unknown escape in a string", at),
                    };
                    self.pos += if b[self.pos + 1] == b'u' { 6 } else { 2 };
                    if let Some(out) = &mut out {
                        out.push(ch);
                    }
                    run = self.pos;
                }
                0..=0x1f => return fail("a control character in a string", self.pos),
                _ => self.pos += 1,
            }
        }
    }

    /// Four hex digits at `at`.
    fn hex4(&self, at: usize) -> Result<u32> {
        let mut v = 0;
        for i in 0..4 {
            let Some(&c) = self.b.get(at + i) else {
                return fail("the body ends inside a string", self.b.len());
            };
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return fail("a \\u escape needs four hex digits", at - 2),
            };
            v = v * 16 + u32::from(d);
        }
        Ok(v)
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        self.pos - start
    }

    /// A number as RFC 8259 writes them.
    fn number(&mut self) -> Result<()> {
        let at = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if let Some(b'0'..=b'9') = self.peek() {
                    return fail("a number has a leading zero", at);
                }
            }
            Some(b'1'..=b'9') => {
                self.digits();
            }
            None => return fail("the body ends inside a number", self.pos),
            _ => return fail("a number needs a digit", at),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.digits() == 0 {
                return self.number_end(at, "a number needs a digit after '.'");
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.pos += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return self.number_end(at, "a number needs a digit in its exponent");
            }
        }
        Ok(())
    }

    fn number_end(&self, at: usize, detail: &'static str) -> Result<()> {
        if self.pos == self.b.len() {
            fail("the body ends inside a number", self.pos)
        } else {
            fail(detail, at)
        }
    }
}

/// The bytes of `w` that are a quote, a backslash or a control character
/// (below 0x20), the bytes that end a run of plain string bytes, flagged by
/// their top bit; 0 when there is none. The usual "has a zero byte" test on
/// each of the three: a borrow may also flag a byte above a real one, but
/// the lowest flagged byte is always a real one.
#[inline]
fn special(w: u64) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let zero = |v: u64| v.wrapping_sub(LO) & !v & HI;
    let quote = zero(w ^ (LO * u64::from(b'"')));
    let backslash = zero(w ^ (LO * u64::from(b'\\')));
    let control = w.wrapping_sub(LO * 0x20) & !w & HI;
    quote | backslash | control
}

fn push(out: &mut String, bytes: &[u8]) {
    // The body was checked to be UTF-8, and runs end before a quote or a
    // backslash, which are ASCII: each run is whole characters.
    out.push_str(std::str::from_utf8(bytes).expect("UTF-8 checked before"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: &str) -> Scanned {
        scan(body.as_bytes()).unwrap_or_else(|e| panic!("{body}: {e:?}"))
    }

    #[test]
    fn finds_model_and_stream() {
        let s =
            ok(r#"{"model":"qwen3","stream":true,"messages":[{"role":"user","content":"hi"}]}"#);
        assert_eq!(s.model.as_deref(), Some("qwen3"));
        assert!(s.stream);
        assert_eq!(s.model_span, Some(9..16));
        let s = ok(r#" { "messages" : [] , "model" : "a\"bé" } "#);
        assert_eq!(s.model.as_deref(), Some("a\"bé"));
        assert!(!s.stream);
        assert!(!ok(r#"{"stream":null,"model":"m"}"#).stream);
        assert_eq!(ok("{}").model, None);
    }

    #[test]
    fn finds_where_the_prompt_is() {
        let body = r#"{"messages":[1], "model":"m","tools" :[2],"system":"s","x":{}}"#;
        let s = ok(body);
        let at = |r: &Option<Range<usize>>| r.clone().map(|r| &body[r]);
        assert_eq!(at(&s.prompt[0]), Some(r#""s""#));
        assert_eq!(at(&s.prompt[1]), Some("[2]"));
        assert_eq!(at(&s.prompt[2]), Some("[1]"));
        let s = ok(r#"{"prompt":"p","input":"i"}"#);
        assert_eq!(s.prompt[2], Some(10..13));
        assert_eq!(ok("{}").prompt, [None, None, None]);
        // The Responses API: `instructions`, then `input`.
        let found = |body: &'static str| {
            let s = ok(body);
            s.prompt.map(|r| r.map(|r| &body[r]))
        };
        assert_eq!(
            found(r#"{"input":"i","instructions":"n","tools":[3]}"#),
            [Some(r#""n""#), Some("[3]"), Some(r#""i""#)]
        );
        // Beside a `system`, `instructions` is a field like any other.
        for body in [
            r#"{"instructions":"n","system":"s"}"#,
            r#"{"system":"s","instructions":"n"}"#,
        ] {
            assert_eq!(found(body)[0], Some(r#""s""#), "{body}");
        }
    }

    #[test]
    fn a_key_written_with_escapes_is_the_same_key() {
        let s = ok(r#"{"model":"m"}"#);
        assert_eq!(s.model.as_deref(), Some("m"));
        let e = scan(br#"{"model":"a","model":"b"}"#).unwrap_err();
        assert_eq!(e.detail, "a top-level key is repeated");
    }

    #[test]
    fn refuses_what_a_strict_parser_refuses() {
        // Valid JSON, but not a request the gateway can route.
        for bad in ["[]", r#"{"model":1}"#, r#"{"stream":"yes","model":"m"}"#] {
            assert!(scan(bad.as_bytes()).is_err(), "accepted {bad:?}");
        }
        for bad in [
            "",
            r#"{"model":"m",}"#,
            r#"{"model":"m"} x"#,
            r#"{"a":01}"#,
            r#"{"a":1.}"#,
            r#"{"a":1e}"#,
            r#"{"a":"\x"}"#,
            r#"{"a":"\ud800"}"#,
            r#"{"a":"\udc00"}"#,
            "{\"a\":\"\u{1}\"}",
            r#"{"a":[1,]}"#,
            r#"{"a":{"b"}}"#,
            r#"{"a":tru}"#,
            r#"{"a":nul"#,
            r#"{"a" 1}"#,
        ] {
            assert!(scan(bad.as_bytes()).is_err(), "accepted {bad:?}");
            assert!(
                giong_json::parse(bad).is_err(),
                "giong-json accepts {bad:?}"
            );
        }
        assert!(scan(b"{\"a\":\"\xff\"}").is_err());
    }

    #[test]
    fn depth_limit_is_giong_json_s() {
        let deep = |n: usize| format!("{{\"a\":{}1{}}}", "[".repeat(n), "]".repeat(n));
        // The top object is one level: 127 arrays inside it make 128.
        assert!(scan(deep(127).as_bytes()).is_ok());
        assert!(giong_json::parse(&deep(127)).is_ok());
        assert!(scan(deep(128).as_bytes()).is_err());
        assert!(giong_json::parse(&deep(128)).is_err());
    }

    #[test]
    fn the_word_test_finds_every_byte_that_ends_a_run() {
        for b in 0..=255u8 {
            for at in 0..8 {
                let mut w = [b'a'; 8];
                w[at] = b;
                let expect = b == b'"' || b == b'\\' || b < 0x20;
                let m = special(u64::from_le_bytes(w));
                assert_eq!(m != 0, expect, "byte {b:#x} at {at}");
                if expect {
                    assert_eq!(m.trailing_zeros() / 8, at as u32, "byte {b:#x} at {at}");
                }
            }
        }
        // Plain ASCII and UTF-8 multibyte text is not special.
        assert_eq!(special(u64::from_le_bytes(*b"caf\xc3\xa9 ok")), 0);
        // Two special bytes: the first is found.
        let m = special(u64::from_le_bytes(*b"ab\x00\x01\"cd\\"));
        assert_eq!(m.trailing_zeros() / 8, 2);
    }

    #[test]
    fn finds_the_items_of_an_array() {
        let body = br#"{"a": [ {"x": [1, 2]} , "s,]" ,3 ], "b": [], "c": 1}"#;
        let at = |needle: &str| {
            let i = body
                .windows(needle.len())
                .position(|w| w == needle.as_bytes());
            let i = i.unwrap();
            i..i + needle.len()
        };
        let a = at(r#"[ {"x": [1, 2]} , "s,]" ,3 ]"#);
        let found: Vec<&[u8]> = items(body, a)
            .unwrap()
            .into_iter()
            .map(|r| &body[r])
            .collect();
        assert_eq!(found, [&br#"{"x": [1, 2]}"#[..], br#""s,]""#, b"3"]);
        assert_eq!(items(body, at("[]")), Some(vec![]));
        assert_eq!(items(body, at("1}")), None);
    }

    #[test]
    fn edits_go_in_by_position() {
        let body = b"0123456789";
        let edits = vec![
            Edit {
                at: 8..8,
                with: b"<b>".to_vec(),
            },
            Edit {
                at: 2..4,
                with: b"x".to_vec(),
            },
            Edit {
                at: 8..8,
                with: b"<c>".to_vec(),
            },
        ];
        assert_eq!(apply(body, edits), b"01x4567<b><c>89");
        assert_eq!(apply(body, Vec::new()), body);
    }

    #[test]
    fn replaces_the_model_only() {
        let body = br#"{"model":"alias","messages":[]}"#;
        let s = scan(body).unwrap();
        let out = replace_model(body, s.model_span.unwrap(), "real \"one\"");
        assert_eq!(out, br#"{"model":"real \"one\"","messages":[]}"#);
        assert_eq!(scan(&out).unwrap().model.as_deref(), Some("real \"one\""));
    }
}

#[cfg(test)]
mod speed {
    #[test]
    #[ignore]
    fn time_a_scan() {
        let body = std::fs::read(std::env::var("BODY").unwrap()).unwrap();
        let n = 20_000;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(super::scan(std::hint::black_box(&body)).unwrap());
        }
        let per = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(giong_json::parse_bytes(std::hint::black_box(&body)).unwrap());
        }
        let json = t.elapsed() / n;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(std::str::from_utf8(std::hint::black_box(&body)).is_ok());
        }
        let utf8 = t.elapsed() / n;
        eprintln!(
            "scan {per:?} giong_json::parse_bytes {json:?} from_utf8 {utf8:?} ({} bytes)",
            body.len()
        );
    }
}
