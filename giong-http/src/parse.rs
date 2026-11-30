//! Request head parsing. Strict by design: anything ambiguous is rejected,
//! because ambiguity between a proxy and this server is how request smuggling
//! works.

use std::ops::Range;

/// A parsed request head. All ranges are relative to the start of the head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) method: Range<usize>,
    pub(crate) target: Range<usize>,
    /// The `x` in `HTTP/1.x`.
    pub(crate) minor: u8,
    /// The header lines, without the request line and the final empty line.
    pub(crate) headers: Range<usize>,
    /// Length of the whole head, including the terminating empty line.
    pub(crate) len: usize,
    pub(crate) content_length: Option<u64>,
    pub(crate) chunked: bool,
    /// `Connection: close` was sent.
    pub(crate) close: bool,
    /// `Connection: keep-alive` was sent.
    pub(crate) keep_alive: bool,
    pub(crate) expect_continue: bool,
    /// The request came over HTTP/2 (the head was rebuilt from its
    /// header fields; see `h2::request`).
    pub(crate) h2: bool,
    /// With `h2`: the request came over HTTP/3, whose field rules are those
    /// of HTTP/2 (RFC 9114, section 4.2).
    pub(crate) h3: bool,
}

/// Position just past the `\r\n\r\n` that ends a head, searching from `from`.
pub(crate) fn find_head_end(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(off) = find_byte(buf.get(i..)?, b'\n') {
        let nl = i + off;
        if nl >= 3 && &buf[nl - 3..nl] == b"\r\n\r" {
            return Some(nl + 1);
        }
        i = nl + 1;
    }
    None
}

/// The position of the first `needle` in `bytes`, looked for eight bytes at
/// a time: every byte of every head goes through here (`\n` for its end,
/// `:` after each field name), and a browser's head is most of a kilobyte.
#[inline]
fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let mut i = 0;
    while let Some(chunk) = bytes.get(i..i + 8) {
        // Bytes equal to `needle` become zero. The lowest flagged byte is
        // the first zero byte (a flag above it can be a borrow's, never one
        // below), and in little-endian order it is the first in memory.
        let word = u64::from_le_bytes(chunk.try_into().ok()?) ^ (ONES * u64::from(needle));
        let zero = word.wrapping_sub(ONES) & !word & HIGH;
        if zero != 0 {
            return Some(i + zero.trailing_zeros() as usize / 8);
        }
        i += 8;
    }
    bytes[i..]
        .iter()
        .position(|&b| b == needle)
        .map(|off| i + off)
}

pub(crate) fn is_token(b: u8) -> bool {
    TOKEN[b as usize]
}

/// `tchar` (RFC 9110 section 5.6.2) for every byte. A table lookup costs a
/// third of the comparisons the pattern compiles to, on every byte of every
/// header name the server and the client parse.
const TOKEN: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0;
    while b < 256 {
        table[b] = matches!(b as u8,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' |
            b'^' | b'_' | b'`' | b'|' | b'~' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z');
        b += 1;
    }
    table
};

pub(crate) fn is_token_str(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(|&b| is_token(b))
}

/// Header values: visible ASCII, space, tab and obs-text. No other controls.
/// Eight bytes at a time (HTTP/2 and HTTP/3 fields, the careful path of
/// HTTP/1.1): only a word with a control in it is looked at byte by byte.
pub(crate) fn is_field_value(s: &[u8]) -> bool {
    let byte_ok = |&b: &u8| b == b'\t' || (b >= 0x20 && b != 0x7f);
    let mut words = s.chunks_exact(8);
    for word in &mut words {
        let bytes: [u8; 8] = word.try_into().expect("eight bytes");
        if has_control(u64::from_ne_bytes(bytes)) && !word.iter().all(byte_ok) {
            return false;
        }
    }
    words.remainder().iter().all(byte_ok)
}

pub(crate) fn trim(mut s: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = s {
        s = rest;
    }
    s
}

/// Whether one of the eight bytes of `word` is a control (below 0x20: CR,
/// LF and tab among them) or DEL: a byte a field value cannot have, or one
/// that ends it or needs a closer look. The classic "has a byte less than
/// n" test (exact for n <= 128: without such a byte, no subtraction
/// borrows), and "has a zero byte" for DEL; obs-text (0x80 and up) is
/// neither.
#[inline]
fn has_control(word: u64) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let below = word.wrapping_sub(ONES * 0x20) & !word;
    let del = word ^ (ONES * 0x7f);
    let is_del = del.wrapping_sub(ONES) & !del;
    (below | is_del) & HIGH != 0
}

/// A header line read by [`quick_field`]. Ranges are relative to the
/// start of the head.
pub(crate) struct QuickField {
    pub(crate) name: Range<usize>,
    pub(crate) value: Range<usize>,
    /// Where the next line starts.
    pub(crate) next: usize,
}

/// Reads the header line at `head[pos..]` in one pass over its bytes, if
/// it is well formed: a token, a colon, a value of visible ASCII, spaces,
/// tabs and obs-text, and CRLF. `None` for anything else, the empty line
/// included: the caller then reads it with its careful checks, which say
/// what is wrong (the client's `checked_field`). Every byte of every
/// response head goes through here, where the checks one after the other
/// went over each byte three times.
pub(crate) fn quick_field(head: &[u8], pos: usize) -> Option<QuickField> {
    let line = head.get(pos..)?;
    // The colon first, then the name before it: a CR or LF on the way is
    // not a token byte either.
    let colon = find_byte(line, b':')?;
    if colon == 0 || !line[..colon].iter().all(|&b| is_token(b)) {
        return None;
    }
    let mut i = colon + 1;
    while matches!(line.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    let value_start = i;
    // Eight bytes at a time while none of them needs a look: a long value
    // (a user agent, a cookie) is mostly visible ASCII and spaces.
    while let Some(chunk) = line.get(i..i + 8) {
        if has_control(u64::from_ne_bytes(chunk.try_into().ok()?)) {
            break;
        }
        i += 8;
    }
    loop {
        match *line.get(i)? {
            b'\r' => break,
            b'\t' => i += 1,
            b if b < 0x20 || b == 0x7f => return None,
            _ => i += 1,
        }
    }
    if line.get(i + 1) != Some(&b'\n') {
        return None;
    }
    // Without the spaces and tabs before the CR.
    let mut value_end = i;
    while value_end > value_start && matches!(line[value_end - 1], b' ' | b'\t') {
        value_end -= 1;
    }
    Some(QuickField {
        name: pos..pos + colon,
        value: pos + value_start..pos + value_end,
        next: pos + i + 2,
    })
}

/// Splits a request target in absolute form, `scheme://authority[rest]`,
/// into its scheme, its authority (up to the first `/`, `?` or `#`) and the
/// rest, which may be empty. `None` if the target does not start with a
/// scheme (RFC 3986, section 3.1) and `://`.
pub(crate) fn split_absolute(target: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let colon = target.iter().position(|&b| b == b':')?;
    let scheme = &target[..colon];
    if !scheme.first()?.is_ascii_alphabetic()
        || !scheme
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let rest = target[colon + 1..].strip_prefix(b"//")?;
    let end = rest
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    Some((scheme, &rest[..end], &rest[end..]))
}

/// Bytes of a host name (`reg-name`, RFC 3986 section 3.2.2): unreserved
/// characters, sub-delimiters and `%` (which must start a percent-encoded
/// byte).
const HOST_BYTES: [bool; 256] = {
    let mut t = [false; 256];
    let mut b = 0;
    while b < 256 {
        t[b] = (b as u8).is_ascii_alphanumeric();
        b += 1;
    }
    let others = b"-._~!$&'()*+,;=%";
    let mut i = 0;
    while i < others.len() {
        t[others[i] as usize] = true;
        i += 1;
    }
    t
};

/// Whether `value` can be a `Host` header or an `:authority`: `uri-host
/// [ ":" port ]` (RFC 9110, section 7.2), or empty. RFC 9112 (section 3.2)
/// has a server answer any other `Host` with 400. A user name (`a@b`), a
/// path or anything after a bracketed address would let a proxy in front
/// and a handler that builds URLs from `Host` read two different hosts.
pub(crate) fn valid_host(value: &[u8]) -> bool {
    if let Some(rest) = value.strip_prefix(b"[") {
        return valid_ip_literal(rest);
    }
    // One pass, every request: a name, then maybe `:` and a port.
    let mut i = 0;
    while let Some(&b) = value.get(i) {
        if b == b'%' {
            if pct_encoded(&value[i..]) == 0 {
                return false;
            }
            i += 3;
        } else if HOST_BYTES[b as usize] {
            i += 1;
        } else if b == b':' {
            return value[i + 1..].iter().all(u8::is_ascii_digit);
        } else {
            return false;
        }
    }
    true
}

/// The length of the `%XX` at the start of `s`, or 0 if it is not one.
fn pct_encoded(s: &[u8]) -> usize {
    match s {
        [b'%', a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => 3,
        _ => 0,
    }
}

/// What follows the `[` of a `Host`: an IPv6 address (with a zone, RFC
/// 6874) or an IPvFuture, `]`, then maybe `:` and a port.
fn valid_ip_literal(rest: &[u8]) -> bool {
    let Some(end) = rest.iter().position(|&b| b == b']') else {
        return false;
    };
    let port = match &rest[end + 1..] {
        [] => &[][..],
        [b':', port @ ..] => port,
        _ => return false,
    };
    let inside = &rest[..end];
    let mut i = 0;
    while let Some(&b) = inside.get(i) {
        match b {
            b'%' if pct_encoded(&inside[i..]) == 3 => i += 3,
            b'%' => return false,
            b':' => i += 1,
            _ if HOST_BYTES[b as usize] => i += 1,
            _ => return false,
        }
    }
    end > 0 && port.iter().all(u8::is_ascii_digit)
}

/// Whether a `Host` header and the authority of a request (an absolute
/// target's over HTTP/1.1, `:authority` over HTTP/2) name the same host.
/// Host names are case-insensitive, and nothing else is normalised: a port
/// given on one side only, even the default one, is a difference.
pub(crate) fn same_authority(host: &[u8], authority: &[u8]) -> bool {
    host.eq_ignore_ascii_case(authority)
}

/// Splits a block of header lines into `(name, value)` pairs. The block must
/// have passed [`parse_head`].
pub(crate) fn header_lines(block: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    block
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let colon = line.iter().position(|&b| b == b':')?;
            Some((&line[..colon], trim(&line[colon + 1..])))
        })
}

/// Reads a request line in one pass over its bytes, if it is the common
/// kind: a method of at most 32 token bytes, a target of visible ASCII but
/// `#`, `HTTP/1.1` or `HTTP/1.0`, single spaces and CRLF. Returns where the
/// two spaces and the LF are and the minor version, as [`request_line`]
/// would, which reads anything else, and says what is wrong with it.
fn quick_request_line(head: &[u8]) -> Option<(usize, usize, usize, u8)> {
    let mut i = 0;
    while TOKEN[*head.get(i)? as usize] {
        i += 1;
    }
    if i == 0 || i > 32 || head[i] != b' ' {
        return None;
    }
    let sp1 = i;
    i += 1;
    while TARGET[*head.get(i)? as usize] {
        i += 1;
    }
    if i == sp1 + 1 || head[i] != b' ' {
        return None;
    }
    let sp2 = i;
    let minor = match head.get(sp2 + 1..sp2 + 11)? {
        b"HTTP/1.1\r\n" => 1,
        b"HTTP/1.0\r\n" => 0,
        _ => return None,
    };
    Some((sp1, sp2, sp2 + 10, minor))
}

/// Bytes of a request target: visible ASCII, so that it is always valid
/// UTF-8, but `#`: no fragment, which a client never sends (RFC 9112,
/// section 3.2) and which a proxy and the handler could read differently.
const TARGET: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0x21;
    while b <= 0x7e {
        table[b] = b != b'#' as usize;
        b += 1;
    }
    table
};

/// The request line, read with every check: where its two spaces and its LF
/// are, and the minor version.
fn request_line(head: &[u8]) -> Result<(usize, usize, usize, u8), u16> {
    let line_end = head
        .iter()
        .position(|&b| b == b'\n')
        .filter(|&i| i > 0 && head[i - 1] == b'\r')
        .ok_or(400u16)?;
    let line = &head[..line_end - 1];

    // request-line = method SP request-target SP HTTP-version
    let sp1 = line.iter().position(|&b| b == b' ').ok_or(400u16)?;
    let sp2 = sp1
        + 1
        + line[sp1 + 1..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or(400u16)?;
    let (method, target, version) = (&line[..sp1], &line[sp1 + 1..sp2], &line[sp2 + 1..]);
    if !is_token_str(method) || method.len() > 32 {
        return Err(400);
    }
    if target.is_empty() || !target.iter().all(|&b| TARGET[b as usize]) {
        return Err(400);
    }
    // The version first: the rules below are HTTP/1.x's, and another
    // version (`PRI * HTTP/2.0`, the HTTP/2 preface) is answered with 505
    // whatever its target.
    let minor = match version {
        b"HTTP/1.1" => 1,
        b"HTTP/1.0" => 0,
        [b'H', b'T', b'T', b'P', b'/', major, b'.', minor]
            if major.is_ascii_digit() && minor.is_ascii_digit() =>
        {
            return Err(505)
        }
        _ => return Err(400),
    };
    Ok((sp1, sp2, line_end, minor))
}

/// Parses a complete head (`head` ends with the empty line). On failure returns
/// the status code to answer with.
pub(crate) fn parse_head(head: &[u8]) -> Result<Head, u16> {
    debug_assert!(head.ends_with(b"\r\n\r\n"));
    let (sp1, sp2, line_end, minor) = match quick_request_line(head) {
        Some(parts) => parts,
        None => request_line(head)?,
    };
    let (method, target) = (&head[..sp1], &head[sp1 + 1..sp2]);
    // The target is a path (origin form), `*` for OPTIONS, `host:port` for
    // CONNECT, or a whole URL (absolute form, RFC 9112 section 3.2.2), as
    // a client sends to a proxy. A server must take the host from such a
    // URL and ignore `Host`, but handlers read `Host`: a proxy in front
    // that routes on the URL while the handler picks the site from `Host`
    // could be made to disagree. So the URL must be `http` or `https` and
    // name the same host as `Host`, as `:authority` must over HTTP/2.
    let authority = match target {
        [b'/', ..] => None,
        b"*" if method == b"OPTIONS" => None,
        _ if method == b"CONNECT" => None,
        _ => {
            let (scheme, authority, _) = split_absolute(target).ok_or(400u16)?;
            let http =
                scheme.eq_ignore_ascii_case(b"http") || scheme.eq_ignore_ascii_case(b"https");
            // No user name or password either (RFC 9110, section 4.2.4).
            if !http || authority.is_empty() || authority.contains(&b'@') {
                return Err(400);
            }
            Some(authority)
        }
    };

    let headers = line_end + 1..head.len() - 2;
    let mut parsed = Head {
        method: 0..sp1,
        target: sp1 + 1..sp2,
        minor,
        headers: headers.clone(),
        len: head.len(),
        content_length: None,
        chunked: false,
        close: false,
        keep_alive: false,
        expect_continue: false,
        h2: false,
        h3: false,
    };
    let mut hosts = 0;
    let mut host: Option<&[u8]> = None;
    let mut transfer_encoding = false;

    let mut pos = headers.start;
    while pos < headers.end {
        // The common line in one pass; anything else with every check.
        let (name, value, checked) = match quick_field(head, pos) {
            Some(field) if field.next <= headers.end => {
                pos = field.next;
                (&head[field.name], &head[field.value], true)
            }
            _ => {
                let rest = &head[pos..headers.end];
                // Every line ends in CRLF; a bare LF or CR anywhere is an
                // error.
                let nl = rest.iter().position(|&b| b == b'\n').ok_or(400u16)?;
                if nl == 0 || rest[nl - 1] != b'\r' {
                    return Err(400);
                }
                let line = &rest[..nl - 1];
                pos += nl + 1;
                // No obsolete line folding, no whitespace around the name.
                let colon = line.iter().position(|&b| b == b':').ok_or(400u16)?;
                let (name, value) = (&line[..colon], trim(&line[colon + 1..]));
                if !is_token_str(name) {
                    return Err(400);
                }
                (name, value, false)
            }
        };
        // `Host` has a stricter syntax than a field value, which it implies.
        if name.eq_ignore_ascii_case(b"host") {
            if !valid_host(value) {
                return Err(400);
            }
            hosts += 1;
            host = Some(value);
            continue;
        }
        if !checked && !is_field_value(value) {
            return Err(400);
        }

        if name.eq_ignore_ascii_case(b"content-length") {
            if value.is_empty() || value.len() > 19 || !value.iter().all(u8::is_ascii_digit) {
                return Err(400);
            }
            let n = value
                .iter()
                .fold(0u64, |acc, &b| acc * 10 + (b - b'0') as u64);
            if parsed.content_length.is_some_and(|prev| prev != n) {
                return Err(400);
            }
            parsed.content_length = Some(n);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            if transfer_encoding || minor == 0 {
                return Err(400);
            }
            if !value.eq_ignore_ascii_case(b"chunked") {
                return Err(501);
            }
            transfer_encoding = true;
            parsed.chunked = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            for token in value.split(|&b| b == b',').map(trim) {
                if token.eq_ignore_ascii_case(b"close") {
                    parsed.close = true;
                } else if token.eq_ignore_ascii_case(b"keep-alive") {
                    parsed.keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case(b"expect") {
            if !value.eq_ignore_ascii_case(b"100-continue") {
                return Err(417);
            }
            parsed.expect_continue = true;
        }
    }

    // A message with both framings is the classic smuggling vector.
    if parsed.chunked && parsed.content_length.is_some() {
        return Err(400);
    }
    if hosts > 1 || (minor == 1 && hosts == 0) {
        return Err(400);
    }
    // An HTTP/1.0 request in absolute form without `Host` is refused too:
    // the handler would see no host where the proxy saw one.
    if let Some(authority) = authority {
        if !host.is_some_and(|host| same_authority(host, authority)) {
            return Err(400);
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `parse_head` before its one-pass fast paths, kept to check that they
    /// change no verdict.
    fn reference_parse_head(head: &[u8]) -> Result<Head, u16> {
        debug_assert!(head.ends_with(b"\r\n\r\n"));
        let line_end = head
            .iter()
            .position(|&b| b == b'\n')
            .filter(|&i| i > 0 && head[i - 1] == b'\r')
            .ok_or(400u16)?;
        let line = &head[..line_end - 1];

        // request-line = method SP request-target SP HTTP-version
        let sp1 = line.iter().position(|&b| b == b' ').ok_or(400u16)?;
        let sp2 = sp1
            + 1
            + line[sp1 + 1..]
                .iter()
                .position(|&b| b == b' ')
                .ok_or(400u16)?;
        let (method, target, version) = (&line[..sp1], &line[sp1 + 1..sp2], &line[sp2 + 1..]);
        if !is_token_str(method) || method.len() > 32 {
            return Err(400);
        }
        // Visible ASCII only, so the target is always valid UTF-8; no fragment,
        // which a client never sends (RFC 9112, section 3.2) and which a proxy
        // and the handler could read differently.
        if target.is_empty()
            || !target
                .iter()
                .all(|&b| (0x21..=0x7e).contains(&b) && b != b'#')
        {
            return Err(400);
        }
        // The version first: the rules below are HTTP/1.x's, and another
        // version (`PRI * HTTP/2.0`, the HTTP/2 preface) is answered with 505
        // whatever its target.
        let minor = match version {
            b"HTTP/1.1" => 1,
            b"HTTP/1.0" => 0,
            [b'H', b'T', b'T', b'P', b'/', major, b'.', minor]
                if major.is_ascii_digit() && minor.is_ascii_digit() =>
            {
                return Err(505)
            }
            _ => return Err(400),
        };
        // The target is a path (origin form), `*` for OPTIONS, `host:port` for
        // CONNECT, or a whole URL (absolute form, RFC 9112 section 3.2.2), as
        // a client sends to a proxy. A server must take the host from such a
        // URL and ignore `Host`, but handlers read `Host`: a proxy in front
        // that routes on the URL while the handler picks the site from `Host`
        // could be made to disagree. So the URL must be `http` or `https` and
        // name the same host as `Host`, as `:authority` must over HTTP/2.
        let authority = match target {
            [b'/', ..] => None,
            b"*" if method == b"OPTIONS" => None,
            _ if method == b"CONNECT" => None,
            _ => {
                let (scheme, authority, _) = split_absolute(target).ok_or(400u16)?;
                let http =
                    scheme.eq_ignore_ascii_case(b"http") || scheme.eq_ignore_ascii_case(b"https");
                // No user name or password either (RFC 9110, section 4.2.4).
                if !http || authority.is_empty() || authority.contains(&b'@') {
                    return Err(400);
                }
                Some(authority)
            }
        };

        let headers = line_end + 1..head.len() - 2;
        let mut parsed = Head {
            method: 0..sp1,
            target: sp1 + 1..sp2,
            minor,
            headers: headers.clone(),
            len: head.len(),
            content_length: None,
            chunked: false,
            close: false,
            keep_alive: false,
            expect_continue: false,
            h2: false,
            h3: false,
        };
        let mut hosts = 0;
        let mut host: Option<&[u8]> = None;
        let mut transfer_encoding = false;

        let mut rest = &head[headers];
        while !rest.is_empty() {
            // Every line ends in CRLF; a bare LF or CR anywhere is an error.
            let nl = rest.iter().position(|&b| b == b'\n').ok_or(400u16)?;
            if nl == 0 || rest[nl - 1] != b'\r' {
                return Err(400);
            }
            let line = &rest[..nl - 1];
            rest = &rest[nl + 1..];

            // No obsolete line folding, no whitespace around the name.
            let colon = line.iter().position(|&b| b == b':').ok_or(400u16)?;
            let (name, value) = (&line[..colon], trim(&line[colon + 1..]));
            if !is_token_str(name) {
                return Err(400);
            }
            // `Host` has a stricter syntax than a field value, which it implies.
            if name.eq_ignore_ascii_case(b"host") {
                if !valid_host(value) {
                    return Err(400);
                }
                hosts += 1;
                host = Some(value);
                continue;
            }
            if !is_field_value(value) {
                return Err(400);
            }

            if name.eq_ignore_ascii_case(b"content-length") {
                if value.is_empty() || value.len() > 19 || !value.iter().all(u8::is_ascii_digit) {
                    return Err(400);
                }
                let n = value
                    .iter()
                    .fold(0u64, |acc, &b| acc * 10 + (b - b'0') as u64);
                if parsed.content_length.is_some_and(|prev| prev != n) {
                    return Err(400);
                }
                parsed.content_length = Some(n);
            } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
                if transfer_encoding || minor == 0 {
                    return Err(400);
                }
                if !value.eq_ignore_ascii_case(b"chunked") {
                    return Err(501);
                }
                transfer_encoding = true;
                parsed.chunked = true;
            } else if name.eq_ignore_ascii_case(b"connection") {
                for token in value.split(|&b| b == b',').map(trim) {
                    if token.eq_ignore_ascii_case(b"close") {
                        parsed.close = true;
                    } else if token.eq_ignore_ascii_case(b"keep-alive") {
                        parsed.keep_alive = true;
                    }
                }
            } else if name.eq_ignore_ascii_case(b"expect") {
                if !value.eq_ignore_ascii_case(b"100-continue") {
                    return Err(417);
                }
                parsed.expect_continue = true;
            }
        }

        // A message with both framings is the classic smuggling vector.
        if parsed.chunked && parsed.content_length.is_some() {
            return Err(400);
        }
        if hosts > 1 || (minor == 1 && hosts == 0) {
            return Err(400);
        }
        // An HTTP/1.0 request in absolute form without `Host` is refused too:
        // the handler would see no host where the proxy saw one.
        if let Some(authority) = authority {
            if !host.is_some_and(|host| same_authority(host, authority)) {
                return Err(400);
            }
        }
        Ok(parsed)
    }

    /// xorshift64*.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn find_byte_finds_the_first_one() {
        for len in 0..40 {
            for nl in (0..len).map(Some).chain([None]) {
                for filler in [b'a', b'\r', 0x0b, 0x09, 0x8a, 0xff, 0x00] {
                    let mut bytes = vec![filler; len];
                    if let Some(at) = nl {
                        bytes[at] = b'\n';
                        // A second one later must not be found first.
                        if at + 1 < len {
                            bytes[len - 1] = b'\n';
                        }
                    }
                    assert_eq!(find_byte(&bytes, b'\n'), nl, "{len} {nl:?} {filler:#x}");
                }
            }
        }
    }

    #[test]
    fn is_field_value_refuses_every_control_but_tab_anywhere() {
        for len in 0..24 {
            for at in 0..len {
                for b in 0..=255u8 {
                    let mut value = vec![b'v'; len];
                    value[at] = b;
                    let ok = b == b'\t' || (b >= 0x20 && b != 0x7f);
                    assert_eq!(is_field_value(&value), ok, "{b:#x} at {at} of {len}");
                }
            }
        }
    }

    #[test]
    fn has_control_finds_every_control_and_del_at_every_position() {
        for filler in [b'a', b' ', 0x80, 0xff, 0x7e, 0x21] {
            for at in 0..8 {
                for b in 0..=255u8 {
                    let mut word = [filler; 8];
                    word[at] = b;
                    assert_eq!(
                        has_control(u64::from_ne_bytes(word)),
                        b < 0x20 || b == 0x7f,
                        "byte {b:#x} at {at} among {filler:#x}"
                    );
                }
            }
        }
    }

    /// The fast paths read the common request line and header line in one
    /// pass and leave everything else to the careful code: on any head, the
    /// verdict, and every range of a parsed head, must be what the careful
    /// code alone gives.
    #[test]
    #[cfg_attr(miri, ignore = "safe code only, and long under Miri")]
    fn the_one_pass_paths_change_no_verdict() {
        let methods: &[&[u8]] = &[
            b"GET",
            b"POST",
            b"OPTIONS",
            b"CONNECT",
            b"PRI",
            b"G\x7fT",
            b"",
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456",
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZ012345",
            b"get",
        ];
        let targets: &[&[u8]] = &[
            b"/",
            b"/json",
            b"/a?b=c#d",
            b"*",
            b"http://h/p",
            b"HTTPS://h:1/",
            b"h:443",
            b"",
            b"/caf\xc3\xa9",
            b"/a b",
            b"ftp://h/",
            b"http://u@h/",
        ];
        let versions: &[&[u8]] = &[
            b"HTTP/1.1",
            b"HTTP/1.0",
            b"HTTP/2.0",
            b"HTTP/1.1 ",
            b"http/1.1",
            b"HTTP/1.10",
            b"HTTP/1",
        ];
        let fields: &[&[u8]] = &[
            b"Host: h",
            b"Host: h:1",
            b"host:h",
            b"Host:  h  ",
            b"Host: u@h",
            b"Host: [::1]:8",
            b"Content-Length: 5",
            b"Content-Length: 5, 5",
            b"content-length:7",
            b"Transfer-Encoding: chunked",
            b"Transfer-Encoding: gzip",
            b"Connection: close, Keep-Alive",
            b"Expect: 100-continue",
            b"Expect: x",
            b"X-A: \x80\xff",
            b"X-A: a\tb ",
            b"X-A:",
            b"X-A: \x7f",
            b"X-A: a\x01",
            b" X-A: b",
            b"X A: b",
            b": b",
            b"X-A",
            b"X-A: a\rb",
            b"X-A: a\nb",
            b"X-\x80: b",
            b"User-Agent: Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101 Firefox/146.0",
            b"Cookie: a=0123456789abcdef; b=\x80\xff\x80\xff\x80\xff\x80\xff;  ",
            b"X-Long: 0123456789abcdef0123456789abcdef\t ",
            b"X-Long: 0123456789abcdef\t0123456789abcdef",
            b"X-Long: 0123456789abcde\x01f0123456789abcdef",
            b"X-Long: 0123456789abcdef0123456\x7f89abcdef",
            b"X-Long: 0123456789abcdef01234567\r89abcdef",
            b"X-Long: 01234567        ",
        ];
        let separators: &[&[u8]] = &[b" ", b" ", b" ", b"  ", b"\t"];
        let ends: &[&[u8]] = &[b"\r\n", b"\r\n", b"\r\n", b"\n", b"\r"];
        let interesting = b"\r\n :\t#\0\x7f\x80\xffHTTP/1.10a@[]%";
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut checked, mut parsed) = (0, 0);
        for case in 0..200_000 {
            let mut head = Vec::new();
            // Mostly the first entry of each list (well formed), so that
            // many heads parse; otherwise any entry.
            let pick = |rng: &mut Rng, from: &[&[u8]]| {
                let i = if rng.below(4) != 0 {
                    rng.below(from.len().min(2))
                } else {
                    rng.below(from.len())
                };
                from[i].to_vec()
            };
            head.extend(pick(&mut rng, methods));
            head.extend(pick(&mut rng, separators));
            head.extend(pick(&mut rng, targets));
            head.extend(pick(&mut rng, separators));
            head.extend(pick(&mut rng, versions));
            head.extend(pick(&mut rng, ends));
            let lines = rng.below(5);
            let host_at = if rng.below(5) != 0 {
                rng.below(lines + 1)
            } else {
                usize::MAX
            };
            for line in 0..=lines {
                if line == host_at {
                    head.extend(pick(&mut rng, &fields[..6]));
                    head.extend(pick(&mut rng, ends));
                }
                if line < lines {
                    head.extend(fields[6 + rng.below(fields.len() - 6)]);
                    head.extend(pick(&mut rng, ends));
                }
            }
            // A few random bytes changed, added or removed, some of the time.
            if rng.below(3) == 0 {
                for _ in 0..1 + rng.below(3) {
                    let at = rng.below(head.len() + 1);
                    match rng.below(3) {
                        0 if at < head.len() => {
                            head[at] = interesting[rng.below(interesting.len())]
                        }
                        1 => head.insert(at, interesting[rng.below(interesting.len())]),
                        _ if at < head.len() => drop(head.remove(at)),
                        _ => {}
                    }
                }
            }
            head.extend_from_slice(b"\r\n");
            if !head.ends_with(b"\r\n\r\n") {
                continue;
            }
            let verdict = parse_head(&head);
            assert_eq!(
                verdict,
                reference_parse_head(&head),
                "case {case}: {:?}",
                String::from_utf8_lossy(&head)
            );
            checked += 1;
            parsed += usize::from(verdict.is_ok());
        }
        // Enough of both verdicts to mean something.
        assert!(
            checked > 100_000 && parsed > 10_000,
            "{checked} heads, {parsed} parsed"
        );
    }

    fn parse(s: &str) -> Result<Head, u16> {
        parse_head(s.as_bytes())
    }

    #[test]
    fn a_host_is_a_host_and_a_port() {
        for good in [
            "",
            "example.com",
            "Example.COM:8080",
            "a:",
            "127.0.0.1:80",
            "[::1]",
            "[::1]:8443",
            "[fe80::1%25eth0]",
            "[v1.x]",
            "a_b.example",
            "caf%C3%A9.example",
            "xn--caf-dma.example",
        ] {
            assert!(valid_host(good.as_bytes()), "{good:?} was refused");
        }
        for bad in [
            "user@example.com",
            "a/b",
            "a?b",
            "a#b",
            "a b",
            "a:b",
            "a:80:80",
            "[::1]evil.com",
            "[::1",
            "[]",
            "[::1]:8x",
            "a%2",
            "a%zz",
            "caf\u{e9}.example",
            "a\\b",
        ] {
            assert!(!valid_host(bad.as_bytes()), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_host_or_target_that_no_client_sends_is_refused() {
        for head in [
            "GET / HTTP/1.1\r\nHost: user@example.com\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: [::1]evil.com\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a/b\r\n\r\n",
            "GET /a#b HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET http://a/b#c HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            assert_eq!(parse(head).err(), Some(400), "{head:?}");
        }
        assert!(parse("GET / HTTP/1.1\r\nHost: \r\n\r\n").is_ok());
        assert!(parse("GET / HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n").is_ok());
    }

    #[test]
    fn finds_the_end_of_a_head_from_any_offset() {
        let buf = b"GET / HTTP/1.1\r\nHost: x\r\n\r\nrest";
        assert_eq!(find_head_end(buf, 0), Some(27));
        for from in 0..=26 {
            assert_eq!(find_head_end(buf, from.min(23)), Some(27), "from {from}");
        }
        assert_eq!(find_head_end(&buf[..26], 0), None);
        assert_eq!(find_head_end(b"\n\n\r\n", 0), None);
        assert_eq!(find_head_end(b"", 0), None);
        assert_eq!(find_head_end(b"abc", 7), None);
    }

    #[test]
    fn parses_a_typical_request() {
        let s = "POST /a/b?x=1 HTTP/1.1\r\nHost: example.com\r\nContent-Length: 12\r\nConnection: Keep-Alive, Upgrade\r\n\r\n";
        let h = parse(s).unwrap();
        assert_eq!(&s[h.method.clone()], "POST");
        assert_eq!(&s[h.target.clone()], "/a/b?x=1");
        assert_eq!(h.minor, 1);
        assert_eq!(h.len, s.len());
        assert_eq!(h.content_length, Some(12));
        assert!(h.keep_alive && !h.close && !h.chunked && !h.expect_continue);
        let lines: Vec<_> = header_lines(&s.as_bytes()[h.headers.clone()]).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], (&b"Host"[..], &b"example.com"[..]));
    }

    #[test]
    fn recognises_framing_and_connection_headers() {
        let h = parse("PUT / HTTP/1.1\r\nhost: x\r\nTRANSFER-ENCODING: Chunked\r\nconnection: close\r\nExpect: 100-Continue\r\n\r\n").unwrap();
        assert!(h.chunked && h.close && h.expect_continue);
        assert_eq!(h.content_length, None);
        let h = parse("GET / HTTP/1.0\r\n\r\n").unwrap();
        assert_eq!(h.minor, 0);
        // Repeating the same length is allowed, a different one is not.
        assert!(parse(
            "GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\n"
        )
        .is_ok());
    }

    #[test]
    fn rejects_malformed_and_ambiguous_heads() {
        let cases: &[(&str, u16)] = &[
            ("GET /\r\n\r\n", 400),
            ("GET  / HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("GET / HTTP/1.1 \r\nHost: x\r\n\r\n", 400),
            ("GET / HTTP/2.0\r\nHost: x\r\n\r\n", 505),
            ("PRI * HTTP/2.0\r\n\r\n", 505),
            ("GET / FTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("G@T / HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("GET /a\tb HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            ("GET /\u{e9} HTTP/1.1\r\nHost: x\r\n\r\n", 400),
            // Host is mandatory in HTTP/1.1 and must be unique.
            ("GET / HTTP/1.1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n", 400),
            // Header syntax.
            ("GET / HTTP/1.1\r\nHost: x\r\nNoColon\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nBad Name: 1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nName : 1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\n folded: 1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\n: empty\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nA: b\0c\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\nA: b\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nA: b\rc\r\n\r\n", 400),
            // Body framing.
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 1, 1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: -1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: +1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: \r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999999999999999\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip, chunked\r\n\r\n", 501),
            ("GET / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nHost: x\r\nExpect: something\r\n\r\n", 417),
        ];
        for (input, status) in cases {
            assert_eq!(parse(input), Err(*status), "{input:?}");
        }
    }

    #[test]
    fn an_absolute_target_must_name_the_host_of_the_host_header() {
        let accepted = [
            "GET http://example.com/a?b=1 HTTP/1.1\r\nHost: example.com\r\n\r\n",
            // Schemes and host names are case-insensitive.
            "GET HTTPS://Example.COM/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET Http://example.com/ HTTP/1.1\r\nHost: EXAMPLE.com\r\n\r\n",
            // A port is part of the authority, on both sides.
            "GET http://example.com:8080/a HTTP/1.1\r\nHost: example.com:8080\r\n\r\n",
            "GET http://[::1]:8080/a HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n",
            // No path, or a query straight after the authority.
            "GET http://example.com HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET http://example.com?q=/x HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET http://example.com/ HTTP/1.0\r\nHost: example.com\r\n\r\n",
            // The other forms of target, for the methods that use them.
            "OPTIONS * HTTP/1.1\r\nHost: x\r\n\r\n",
            "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
        ];
        for input in accepted {
            assert!(parse(input).is_ok(), "{input:?} was refused");
        }
        let refused = [
            // RFC 9112, section 3.2.2: the target's authority is the host,
            // so a Host that names another one is a disagreement.
            "GET http://internal.example/admin HTTP/1.1\r\nHost: public.example\r\n\r\n",
            "GET http://example.com:8080/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET http://example.com/ HTTP/1.1\r\nHost: example.com:80\r\n\r\n",
            "GET http://example.com/ HTTP/1.0\r\n\r\n",
            // Only http and https.
            "GET foo://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET ftp://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET httpx://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET ws://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            // No user name or password (RFC 9110, section 4.2.4), even
            // when Host repeats them.
            "GET http://user@example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n",
            "GET http://u:p@example.com/ HTTP/1.1\r\nHost: u:p@example.com\r\n\r\n",
            // No authority, or not a target at all.
            "GET http:///a HTTP/1.1\r\nHost: \r\n\r\n",
            "GET http:/a HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET a/b HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET ?q HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
            "GET * HTTP/1.1\r\nHost: x\r\n\r\n",
        ];
        for input in refused {
            assert_eq!(parse(input), Err(400), "{input:?}");
        }
    }
}
