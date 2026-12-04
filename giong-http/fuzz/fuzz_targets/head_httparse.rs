//! Differential: giong-http's request-head parser against httparse. Two
//! HTTP/1.1 parsers that disagree on where a request ends, or on its
//! framing, are what request smuggling needs (a proxy reads one request,
//! the server behind it another).
//!
//! giong-http may refuse what httparse takes (it is the stricter parser,
//! on purpose). What giong-http takes, httparse must take too, end at the
//! same byte, and read the same method, target, version and fields; and the
//! framing giong-http picks (`Content-Length`, chunked) must be the one
//! RFC 9112 section 6.3 gives for those fields.
#![no_main]

use giong_http::fuzzing::head_parts;
use libfuzzer_sys::fuzz_target;

fn trim(v: &[u8]) -> &[u8] {
    let start = v
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(v.len());
    let end = v
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map_or(start, |i| i + 1);
    &v[start..end.max(start)]
}

fuzz_target!(|data: &[u8]| {
    let Some(Ok(ours)) = head_parts(data) else {
        return;
    };
    let mut fields = [httparse::EMPTY_HEADER; 512];
    let mut theirs = httparse::Request::new(&mut fields);
    let status = match theirs.parse(data) {
        Ok(s) => s,
        Err(httparse::Error::TooManyHeaders) if ours.headers.len() > 512 => return,
        Err(e) => panic!(
            "giong-http takes a head httparse refuses ({e}): {:?}",
            String::from_utf8_lossy(data)
        ),
    };
    let httparse::Status::Complete(len) = status else {
        panic!("httparse sees no end: {:?}", String::from_utf8_lossy(data));
    };
    let end = data.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(len, end, "the head ends at a different byte");
    assert_eq!(theirs.method.unwrap().as_bytes(), &ours.method[..]);
    assert_eq!(theirs.path.unwrap().as_bytes(), &ours.target[..]);
    assert_eq!(theirs.version, Some(ours.minor));
    assert_eq!(theirs.headers.len(), ours.headers.len(), "field count");
    for (t, (name, value)) in theirs.headers.iter().zip(&ours.headers) {
        assert_eq!(t.name.as_bytes(), &name[..]);
        assert_eq!(trim(t.value), trim(value), "the value of {}", t.name);
    }

    // RFC 9112, 6.3: Transfer-Encoding overrides Content-Length; a request
    // whose last transfer coding is not chunked has no length to read.
    let codings: Vec<Vec<u8>> = theirs
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
        .flat_map(|h| h.value.split(|&b| b == b','))
        .map(|c| trim(c).to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    if !codings.is_empty() {
        assert_eq!(codings.last().map(|c| &c[..]), Some(&b"chunked"[..]));
        assert!(ours.chunked && ours.content_length.is_none());
        return;
    }
    assert!(!ours.chunked);
    let lengths: Vec<&[u8]> = theirs
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("content-length"))
        .flat_map(|h| h.value.split(|&b| b == b','))
        .map(trim)
        .collect();
    // Equal decimal values may repeat (RFC 9110, 8.6): `5` and `05` are one
    // length. Anything but digits, or two lengths, is a smuggling vector.
    let lengths: Vec<u64> = lengths
        .iter()
        .map(|l| {
            assert!(
                !l.is_empty() && l.iter().all(u8::is_ascii_digit),
                "a length of {l:?} taken"
            );
            std::str::from_utf8(l).unwrap().parse().unwrap()
        })
        .collect();
    match lengths.first() {
        None => assert_eq!(ours.content_length, None),
        Some(&first) => {
            assert!(
                lengths.iter().all(|&l| l == first),
                "differing lengths taken"
            );
            assert_eq!(ours.content_length, Some(first));
        }
    }
});
