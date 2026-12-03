//! Writing values as JSON text.

use crate::Value;

/// What each byte becomes inside a string: 0 copies it, `u` writes
/// `\u00XX`, any other byte is the letter after the backslash.
const ESCAPE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 0x20 {
        t[i] = b'u';
        i += 1;
    }
    t[0x08] = b'b';
    t[0x09] = b't';
    t[0x0a] = b'n';
    t[0x0c] = b'f';
    t[0x0d] = b'r';
    t[b'"' as usize] = b'"';
    t[b'\\' as usize] = b'\\';
    t
};

/// The position of the first `"`, `\` or control character in `bytes` at
/// or after `at`, or `bytes.len()`: the bytes a JSON string cannot hold as
/// they are. Eight bytes at a time.
#[inline]
pub(crate) fn next_special(bytes: &[u8], mut at: usize) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    while let Some(chunk) = bytes.get(at..at + 8) {
        let w = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
        let quote = w ^ (ONES * u64::from(b'"'));
        let slash = w ^ (ONES * u64::from(b'\\'));
        // A byte is flagged when it is zero (or, for the last term, below
        // 0x20). Borrows can flag bytes above the first true one, never
        // below it, so the lowest flag is exact.
        let found = ((quote.wrapping_sub(ONES) & !quote)
            | (slash.wrapping_sub(ONES) & !slash)
            | (w.wrapping_sub(ONES * 0x20) & !w))
            & HIGH;
        if found != 0 {
            return at + (found.trailing_zeros() / 8) as usize;
        }
        at += 8;
    }
    while let Some(&b) = bytes.get(at) {
        if ESCAPE[b as usize] != 0 {
            return at;
        }
        at += 1;
    }
    at
}

/// Writes `s` as a JSON string, quotes included.
#[inline]
pub(crate) fn write_str(out: &mut String, s: &str) {
    out.reserve(s.len() + 2);
    out.push('"');
    // Most strings are short (keys, names, ids) and need no escape: one
    // table check per byte and one copy.
    if s.len() <= 24 && s.bytes().all(|b| ESCAPE[b as usize] == 0) {
        out.push_str(s);
    } else {
        write_escaped(out, s);
    }
    out.push('"');
}

/// Writes `s` escaped, without quotes.
pub(crate) fn write_escaped(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0;
    loop {
        let i = next_special(bytes, start);
        // Every byte that needs an escape is ASCII, so `i` is a char
        // boundary.
        out.push_str(&s[start..i]);
        let Some(&b) = bytes.get(i) else { break };
        out.push('\\');
        let e = ESCAPE[b as usize];
        if e == b'u' {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.push_str("u00");
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        } else {
            out.push(e as char);
        }
        start = i + 1;
    }
}

#[cfg(feature = "serde")]
/// Writes `s` as a JSON string, quotes included, into bytes.
#[inline]
pub(crate) fn write_str_bytes(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    let bytes = s.as_bytes();
    if s.len() <= 24 && bytes.iter().all(|&b| ESCAPE[b as usize] == 0) {
        out.extend_from_slice(bytes);
    } else {
        write_escaped_bytes(out, bytes);
    }
    out.push(b'"');
}

/// Writes the bytes of a `str` escaped, without quotes.
#[cfg(feature = "serde")]
pub(crate) fn write_escaped_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut start = 0;
    loop {
        let i = next_special(bytes, start);
        out.extend_from_slice(&bytes[start..i]);
        let Some(&b) = bytes.get(i) else { break };
        let e = ESCAPE[b as usize];
        if e == b'u' {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0xf) as usize],
            ]);
        } else {
            out.extend_from_slice(&[b'\\', e]);
        }
        start = i + 1;
    }
}

/// The length of `s` written as a JSON string, quotes included.
pub(crate) fn quoted_len(s: &str) -> usize {
    2 + s
        .bytes()
        .map(|b| match ESCAPE[b as usize] {
            0 => 1,
            b'u' => 6,
            _ => 2,
        })
        .sum::<usize>()
}

/// Writes `v` as compact JSON.
pub(crate) fn compact(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => n.write(out),
        Value::String(s) => write_str(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                compact(out, item);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(out, k);
                out.push(':');
                compact(out, item);
            }
            out.push('}');
        }
    }
}

/// Writes `v` indented by two spaces per level, as serde_json's
/// `to_string_pretty` does.
pub(crate) fn pretty(out: &mut String, v: &Value, depth: usize) {
    fn indent(out: &mut String, depth: usize) {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    }
    match v {
        Value::Array(a) if !a.is_empty() => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                indent(out, depth + 1);
                pretty(out, item, depth + 1);
            }
            indent(out, depth);
            out.push(']');
        }
        Value::Object(m) if !m.is_empty() => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                indent(out, depth + 1);
                write_str(out, k);
                out.push_str(": ");
                pretty(out, item, depth + 1);
            }
            indent(out, depth);
            out.push('}');
        }
        other => compact(out, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(s: &str) -> String {
        let mut out = String::new();
        write_str(&mut out, s);
        assert_eq!(out.len(), quoted_len(s));
        out
    }

    #[test]
    fn strings_escape_what_json_requires_and_nothing_else() {
        assert_eq!(quoted("plain"), r#""plain""#);
        assert_eq!(quoted("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(quoted("\n\r\t\u{8}\u{c}"), r#""\n\r\t\b\f""#);
        assert_eq!(quoted("\u{0}\u{1f}"), r#""\u0000\u001f""#);
        assert_eq!(quoted("/é€😀\u{7f}"), "\"/é€😀\u{7f}\"");
    }
}
