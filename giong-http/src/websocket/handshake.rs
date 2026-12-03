//! The opening handshake (RFC 6455, section 4) and the negotiation of
//! permessage-deflate (RFC 7692, section 7).

use giong::error::Code;

use super::sha1::{accept_key, base64_decode};
use super::{Compression, Config, Origins};
use crate::{Request, Response, Version};

/// What a valid upgrade request agreed to.
#[derive(Debug)]
pub(crate) struct Agreed {
    /// `Sec-WebSocket-Accept`.
    pub(crate) accept: String,
    /// The subprotocol chosen, if any.
    pub(crate) protocol: Option<String>,
    /// permessage-deflate, if agreed.
    pub(crate) deflate: Option<Deflate>,
}

/// permessage-deflate as agreed: whether each side keeps its window from
/// one message to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Deflate {
    /// The server keeps its compression window (no
    /// `server_no_context_takeover`).
    pub(crate) server_takeover: bool,
    /// The client keeps its window (no `client_no_context_takeover`).
    pub(crate) client_takeover: bool,
    /// The server's matches reach back at most `1 << server_window`
    /// bytes: 15 unless the client asked for less
    /// (`server_max_window_bits`).
    pub(crate) server_window: u8,
}

impl Deflate {
    /// The `Sec-WebSocket-Extensions` value that states it.
    pub(crate) fn header(&self) -> String {
        let mut h = String::from("permessage-deflate");
        if !self.server_takeover {
            h.push_str("; server_no_context_takeover");
        }
        if !self.client_takeover {
            h.push_str("; client_no_context_takeover");
        }
        if self.server_window < 15 {
            h.push_str("; server_max_window_bits=");
            h.push_str(&self.server_window.to_string());
        }
        h
    }
}

/// Whether `value`, a comma-separated list, holds `token` (ASCII case
/// ignored).
fn has_token(value: &[u8], token: &str) -> bool {
    value
        .split(|&b| b == b',')
        .any(|t| t.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
}

/// Every value of the header `name`, as one comma-separated list.
fn all_values<'a>(req: &'a Request, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
    req.headers()
        .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
        .flat_map(|(_, v)| v.split(|&b| b == b','))
        .map(<[u8]>::trim_ascii)
        .filter(|t| !t.is_empty())
}

/// Whether `req` asks to become a WebSocket: `GET` with `Upgrade:
/// websocket` and `Connection: upgrade`.
pub(crate) fn is_upgrade(req: &Request) -> bool {
    req.method() == "GET"
        && req.version() == Version::Http11
        && req
            .headers()
            .any(|(n, v)| n.eq_ignore_ascii_case("upgrade") && has_token(v, "websocket"))
        && req
            .headers()
            .any(|(n, v)| n.eq_ignore_ascii_case("connection") && has_token(v, "upgrade"))
}

/// A refusal: the response, with the code's message in its body.
fn refuse(status: u16, message: &str, fix: &str) -> Response {
    let err =
        giong::error::Error::new(Code::WebSocketHandshake, message.to_owned(), fix.to_owned());
    let resp = Response::new(status).body(format!("{err}\n"));
    resp.header("Content-Type", "text/plain; charset=utf-8")
}

/// Checks an upgrade request against `config`: what it agrees to, or the
/// response that refuses it.
pub(crate) fn check(req: &Request, config: &Config) -> Result<Agreed, Response> {
    if req.version() != Version::Http11 {
        return Err(refuse(
            400,
            "a WebSocket upgrade must come over HTTP/1.1",
            "open the WebSocket with an HTTP/1.1 GET request",
        ));
    }
    if req.method() != "GET" {
        return Err(refuse(
            400,
            "a WebSocket upgrade must be a GET request",
            "open the WebSocket with a GET request",
        ));
    }
    if !is_upgrade(req) {
        return Err(refuse(
            400,
            "the request lacks `Upgrade: websocket` or `Connection: Upgrade`",
            "send both headers, or serve this path without `websocket::upgrade`",
        ));
    }
    if !req.body().is_empty() {
        return Err(refuse(
            400,
            "a WebSocket upgrade request has a body",
            "send the upgrade request without a body",
        ));
    }
    if req.header("sec-websocket-version").map(<[u8]>::trim_ascii) != Some(b"13") {
        let resp = refuse(
            426,
            "the request's Sec-WebSocket-Version is not 13",
            "use a WebSocket client that speaks RFC 6455 (version 13)",
        );
        return Err(resp.header("Sec-WebSocket-Version", "13"));
    }
    let key = req
        .header("sec-websocket-key")
        .map(<[u8]>::trim_ascii)
        .unwrap_or(b"");
    if base64_decode(key).map(|k| k.len()) != Some(16) {
        return Err(refuse(
            400,
            "the request's Sec-WebSocket-Key is not 16 bytes in base64",
            "send a random 16-byte key in base64, as RFC 6455 says",
        ));
    }
    if let Some(origin) = req.header("origin") {
        if !origin_allowed(origin, req.header("host"), &config.origins) {
            return Err(refuse(
                403,
                "the request's Origin is not allowed to open a WebSocket here",
                "add the origin with websocket::Config::allow_origin, or allow every origin \
                 with Config::any_origin if the endpoint checks credentials of its own",
            ));
        }
    }
    let protocol = choose_protocol(req, &config.protocols);
    let deflate = match config.compression {
        Compression::Off => None,
        mode => negotiate_deflate(req, mode),
    };
    Ok(Agreed {
        accept: accept_key(key),
        protocol,
        deflate,
    })
}

/// The first of the server's subprotocols, in its order, that the client
/// offers.
fn choose_protocol(req: &Request, ours: &[String]) -> Option<String> {
    ours.iter()
        .find(|p| all_values(req, "sec-websocket-protocol").any(|t| t == p.as_bytes()))
        .cloned()
}

/// Whether a browser on `origin` may open the socket. With
/// [`Origins::SameHost`], the origin's host and port must be the
/// request's `Host`.
fn origin_allowed(origin: &[u8], host: Option<&[u8]>, origins: &Origins) -> bool {
    match origins {
        Origins::Any => true,
        Origins::List(list) => list
            .iter()
            .any(|o| o.as_bytes().eq_ignore_ascii_case(origin.trim_ascii())),
        Origins::SameHost => {
            let origin = origin.trim_ascii();
            let rest = if let Some(r) = strip_prefix_ci(origin, b"https://") {
                r
            } else if let Some(r) = strip_prefix_ci(origin, b"http://") {
                r
            } else {
                return false;
            };
            match host {
                Some(host) => rest.eq_ignore_ascii_case(host.trim_ascii()),
                None => false,
            }
        }
    }
}

fn strip_prefix_ci<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// The parameters of one permessage-deflate offer, or `None` if the offer
/// must be declined (RFC 7692, section 5: an unknown parameter, a value
/// that is not allowed, a parameter twice).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) server_no_context_takeover: bool,
    pub(crate) client_no_context_takeover: bool,
    /// `server_max_window_bits`, if given.
    pub(crate) server_max_window_bits: Option<u8>,
    /// `client_max_window_bits`: absent, given without a value (`Some(None)`)
    /// or with one.
    pub(crate) client_max_window_bits: Option<Option<u8>>,
}

/// Parses the parameters after `permessage-deflate` in one offer (or in a
/// server's answer).
pub(crate) fn parse_offer(params: &[&[u8]]) -> Option<Offer> {
    let mut o = Offer::default();
    for p in params {
        let (name, value) = match p.iter().position(|&b| b == b'=') {
            Some(i) => (p[..i].trim_ascii(), Some(unquote(p[i + 1..].trim_ascii()))),
            None => (p.trim_ascii(), None),
        };
        let bits = |v: Option<&[u8]>| -> Option<u8> {
            let v = v?;
            // 8 to 15, decimal, no leading zero.
            match v {
                [d @ b'8'..=b'9'] => Some(d - b'0'),
                [b'1', d @ b'0'..=b'5'] => Some(10 + d - b'0'),
                _ => None,
            }
        };
        match name.to_ascii_lowercase().as_slice() {
            b"server_no_context_takeover" if value.is_none() && !o.server_no_context_takeover => {
                o.server_no_context_takeover = true
            }
            b"client_no_context_takeover" if value.is_none() && !o.client_no_context_takeover => {
                o.client_no_context_takeover = true
            }
            b"server_max_window_bits" if o.server_max_window_bits.is_none() => {
                o.server_max_window_bits = Some(bits(value)?)
            }
            b"client_max_window_bits" if o.client_max_window_bits.is_none() => {
                o.client_max_window_bits = Some(match value {
                    None => None,
                    v => Some(bits(v)?),
                })
            }
            _ => return None,
        }
    }
    Some(o)
}

fn unquote(v: &[u8]) -> &[u8] {
    match v {
        [b'"', inner @ .., b'"'] => inner,
        v => v,
    }
}

/// Splits a `Sec-WebSocket-Extensions` list into extensions, each a name
/// and its parameters.
pub(crate) fn extensions<'a>(
    values: impl Iterator<Item = &'a [u8]>,
) -> Vec<(&'a [u8], Vec<&'a [u8]>)> {
    let mut out = Vec::new();
    for value in values {
        for ext in value.split(|&b| b == b',') {
            let mut parts = ext.split(|&b| b == b';').map(<[u8]>::trim_ascii);
            let Some(name) = parts.next().filter(|n| !n.is_empty()) else {
                continue;
            };
            out.push((name, parts.filter(|p| !p.is_empty()).collect()));
        }
    }
    out
}

/// The first permessage-deflate offer giong can take, as agreed under
/// `mode`.
///
/// An offer limiting the server's window (`server_max_window_bits`) is
/// taken, and the compressor keeps its matches inside it. Any client
/// window is fine: the decoder's window is 32 KiB. [`Compression::Shared`]
/// asks both sides not to keep their windows (both
/// `*_no_context_takeover`, which a server may add to any offer), so that
/// one compressor and one decoder per worker serve every connection.
fn negotiate_deflate(req: &Request, mode: Compression) -> Option<Deflate> {
    let values: Vec<&[u8]> = req
        .headers()
        .filter(|(n, _)| n.eq_ignore_ascii_case("sec-websocket-extensions"))
        .map(|(_, v)| v)
        .collect();
    for (name, params) in extensions(values.into_iter()) {
        if !name.eq_ignore_ascii_case(b"permessage-deflate") {
            continue;
        }
        let Some(offer) = parse_offer(&params) else {
            continue;
        };
        let server_window = offer.server_max_window_bits.unwrap_or(15);
        return Some(match mode {
            Compression::Shared => Deflate {
                server_takeover: false,
                client_takeover: false,
                server_window,
            },
            _ => Deflate {
                server_takeover: !offer.server_no_context_takeover,
                client_takeover: !offer.client_no_context_takeover,
                server_window,
            },
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with_key(key: &str, extra: &str) -> Request {
        let raw = format!(
            "GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: \
             keep-alive, Upgrade\r\nSec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n{extra}\r\n"
        );
        Request::from_bytes(raw.as_bytes()).expect("a valid request")
    }

    fn request(extra: &str) -> Request {
        request_with_key("dGhlIHNhbXBsZSBub25jZQ==", extra)
    }

    #[test]
    fn the_rfc_example_is_accepted() {
        let agreed = check(&request(""), &Config::new()).unwrap();
        assert_eq!(agreed.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(agreed.protocol, None);
        assert_eq!(agreed.deflate, None);
    }

    #[test]
    fn bad_requests_are_refused_with_their_status() {
        let cfg = Config::new();
        let no_version = Request::from_bytes(
            b"GET / HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .unwrap();
        let resp = check(&no_version, &cfg).unwrap_err();
        assert_eq!(resp.status(), 426);
        assert_eq!(resp.get_header("Sec-WebSocket-Version"), Some("13"));
        let short_key = request_with_key("c2hvcnQ=", "");
        assert_eq!(check(&short_key, &cfg).unwrap_err().status(), 400);
        let plain = Request::from_bytes(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        let resp = check(&plain, &cfg).unwrap_err();
        assert_eq!(resp.status(), 400);
        assert!(std::str::from_utf8(resp.body_bytes())
            .unwrap()
            .starts_with("GIONG-E1125"));
    }

    #[test]
    fn origins() {
        let cfg = Config::new();
        assert!(check(&request("Origin: https://example.com\r\n"), &cfg).is_ok());
        assert!(check(&request("Origin: http://EXAMPLE.com\r\n"), &cfg).is_ok());
        assert_eq!(
            check(&request("Origin: https://evil.example\r\n"), &cfg)
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(
            check(&request("Origin: null\r\n"), &cfg)
                .unwrap_err()
                .status(),
            403
        );
        let any = Config::new().any_origin();
        assert!(check(&request("Origin: https://evil.example\r\n"), &any).is_ok());
        let listed = Config::new().allow_origin("https://app.example");
        assert!(check(&request("Origin: https://app.example\r\n"), &listed).is_ok());
        assert!(check(&request("Origin: https://example.com\r\n"), &listed).is_err());
    }

    #[test]
    fn subprotocols_follow_the_servers_order() {
        let cfg = Config::new().protocols(["graphql-ws", "chat"]);
        let a = check(
            &request("Sec-WebSocket-Protocol: chat, graphql-ws\r\n"),
            &cfg,
        )
        .unwrap();
        assert_eq!(a.protocol.as_deref(), Some("graphql-ws"));
        let b = check(&request("Sec-WebSocket-Protocol: chat\r\n"), &cfg).unwrap();
        assert_eq!(b.protocol.as_deref(), Some("chat"));
        let c = check(&request("Sec-WebSocket-Protocol: mqtt\r\n"), &cfg).unwrap();
        assert_eq!(c.protocol, None);
    }

    #[test]
    fn deflate_offers() {
        assert_eq!(
            parse_offer(&[b"client_max_window_bits", b"server_max_window_bits=10"]),
            Some(Offer {
                server_max_window_bits: Some(10),
                client_max_window_bits: Some(None),
                ..Offer::default()
            })
        );
        assert_eq!(
            parse_offer(&[b"server_max_window_bits=\"15\""])
                .unwrap()
                .server_max_window_bits,
            Some(15)
        );
        assert_eq!(parse_offer(&[b"server_max_window_bits=16"]), None);
        assert_eq!(parse_offer(&[b"server_max_window_bits=08"]), None);
        assert_eq!(parse_offer(&[b"server_max_window_bits"]), None);
        assert_eq!(
            parse_offer(&[b"client_no_context_takeover", b"client_no_context_takeover"]),
            None
        );
        assert_eq!(parse_offer(&[b"x_unknown"]), None);
        assert_eq!(parse_offer(&[b"server_no_context_takeover=1"]), None);

        let off = Config::new();
        let shared = Config::new().compression(Compression::Shared);
        let dedicated = Config::new().compression(Compression::Dedicated);
        let offer = "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n";
        assert_eq!(check(&request(offer), &off).unwrap().deflate, None);
        let s = check(&request(offer), &shared).unwrap().deflate.unwrap();
        assert_eq!(
            s.header(),
            "permessage-deflate; server_no_context_takeover; client_no_context_takeover"
        );
        let d = check(&request(offer), &dedicated).unwrap().deflate.unwrap();
        assert_eq!(d.header(), "permessage-deflate");
        // A small server window is taken, and stated in the answer.
        let two = "Sec-WebSocket-Extensions: permessage-deflate; server_max_window_bits=9, \
                   permessage-deflate; client_no_context_takeover\r\n";
        let d = check(&request(two), &dedicated).unwrap().deflate.unwrap();
        assert_eq!(d.header(), "permessage-deflate; server_max_window_bits=9");
        let s = check(&request(two), &shared).unwrap().deflate.unwrap();
        assert_eq!(
            s.header(),
            "permessage-deflate; server_no_context_takeover; client_no_context_takeover; \
             server_max_window_bits=9"
        );
        let other = "Sec-WebSocket-Extensions: x-webkit-deflate-frame\r\n";
        assert_eq!(check(&request(other), &dedicated).unwrap().deflate, None);
    }
}
