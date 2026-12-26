//! HTTP requests as steps (feature `http`): [`Run::http`] sends a request
//! through a giong-http [`Client`] with the step's key in an
//! `Idempotency-Key` header and records the response.

use giong_http::client::{Client, ErrorKind, RequestBuilder};

use crate::value::{sealed, HTTP};
use crate::{Code, Error, Failure, Journal, Retry, Run};

/// The name of the header that carries the step's key.
pub const IDEMPOTENCY_KEY: &str = "Idempotency-Key";

/// A response an HTTP step recorded: what [`Run::http`] returns, live or on
/// replay.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpResponse {
    /// The status code, 404 and 500 included: any status is a response.
    pub status: u16,
    /// The header fields, in the order they came: names in lower case,
    /// values as the bytes the server sent.
    pub headers: Vec<(String, Vec<u8>)>,
    /// The body, decompressed.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The first value of the header `name` (compared without case), if it
    /// is UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| std::str::from_utf8(v).ok())
    }

    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

impl sealed::Value for HttpResponse {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.push(HTTP);
        out.extend_from_slice(&self.status.to_le_bytes());
        out.extend_from_slice(&(self.headers.len() as u32).to_le_bytes());
        for (name, value) in &self.headers {
            for part in [name.as_bytes(), value] {
                out.extend_from_slice(&(part.len() as u32).to_le_bytes());
                out.extend_from_slice(part);
            }
        }
        out.extend_from_slice(&self.body);
        Ok(())
    }

    fn decode(b: &[u8]) -> Result<Self, Error> {
        let bad = || {
            Error::new(
                Code::DurableDecode,
                format!("a value of {} bytes that is not an HTTP response", b.len()),
                "the step was recorded by something other than Run::http: its name was used for \
                 another kind of step. Give one of the two another name, behind Run::version.",
            )
        };
        let mut rest = b;
        let mut take = |n: usize| -> Result<&[u8], Error> {
            if rest.len() < n {
                return Err(bad());
            }
            let (head, tail) = rest.split_at(n);
            rest = tail;
            Ok(head)
        };
        if take(1)? != [HTTP] {
            return Err(bad());
        }
        let u32_at = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap()) as usize;
        let status = u16::from_le_bytes(take(2)?.try_into().unwrap());
        let count = u32_at(take(4)?);
        let mut headers = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            let len = u32_at(take(4)?);
            let name = String::from_utf8(take(len)?.to_vec()).map_err(|_| bad())?;
            let len = u32_at(take(4)?);
            let value = take(len)?.to_vec();
            headers.push((name, value));
        }
        let body = rest.to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// Whether a server that answers `status` may answer otherwise when it is
/// asked again: it was busy, or away, or something before it was.
fn is_passing(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502..=504)
}

impl<J: Journal> Run<J> {
    /// Sends `method url` through `client` as the step `name`, or on replay
    /// returns the response it recorded.
    ///
    /// `build` adds what the request needs (a body, headers) to the request
    /// builder. The request carries the step's key (see [`step`](Run::step))
    /// in an `Idempotency-Key` header, unless `build` adds one of its own:
    /// when it is sent again, after a failure or a crash, it has the same
    /// key, so a server that honours the header acts once.
    ///
    /// ```ignore
    /// let r = run.http("charge", &client, "POST", &url, |r| r.body(order.to_json())).await?;
    /// if !r.is_success() {
    ///     return Err(Failure::new(format!("the bank declined: {}", r.status)));
    /// }
    /// ```
    ///
    /// The request is sent again, as [`step`](Run::step) runs again, when it
    /// gets no response, or one that says the server cannot answer now: 408,
    /// 425, 429, 500, 502, 503 or 504. Any other response is the step's
    /// result at once, and so is the last of those when the attempts run
    /// out. Without any response by then the step fails with `GIONG-E0707`,
    /// now and on every replay.
    ///
    /// Do not send it again with another `http` step: that one has another
    /// key, and the server may act twice. Give the step more attempts with
    /// [`http_with`](Self::http_with).
    ///
    /// The method and the URL are not recorded: they may change while
    /// workflows are under way.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn http(
        &mut self,
        name: &str,
        client: &Client,
        method: &str,
        url: &str,
        build: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<HttpResponse, Error> {
        self.http_with(name, Retry::new(), client, method, url, build)
            .await
    }

    /// [`http`](Self::http), tried as `retry` says.
    ///
    /// Not cancel safe: see [`Run`].
    pub async fn http_with(
        &mut self,
        name: &str,
        retry: Retry,
        client: &Client,
        method: &str,
        url: &str,
        build: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<HttpResponse, Error> {
        let sent = self
            .tried(name, retry, async |key, last| {
                let request = build(client.request(method, url));
                let request = request.header_if_absent(IDEMPOTENCY_KEY, key);
                let response = request.send().await.map_err(|e| {
                    if e.kind() == ErrorKind::Request {
                        // The request is wrong, and stays wrong.
                        return Failure::permanent(e);
                    }
                    Failure::from(e)
                })?;
                if is_passing(response.status()) && !last {
                    return Err(Failure::new(response.status()));
                }
                Ok(HttpResponse {
                    status: response.status(),
                    headers: response
                        .headers()
                        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_vec()))
                        .collect(),
                    body: response.body().to_vec(),
                })
            })
            .await;
        // The only error a step returns is that it failed.
        sent.map_err(|e| {
            Error::new(
                Code::DurableRequest,
                e.message(),
                "the failure is recorded: the workflow decides what to do about it. The server \
                 may have acted all the same, if the answer was lost: ask it with the step's \
                 Idempotency-Key.",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::sealed::Value;

    #[test]
    fn a_header_is_found_whatever_its_case_and_a_2xx_is_a_success() {
        let mut r = HttpResponse {
            status: 200,
            headers: vec![("location".to_owned(), b"/a".to_vec())],
            body: Vec::new(),
        };
        assert_eq!(r.header("Location"), Some("/a"));
        for (status, success) in [(199, false), (200, true), (299, true), (300, false)] {
            r.status = status;
            assert_eq!(r.is_success(), success, "{status}");
        }
    }

    #[test]
    fn a_server_that_may_answer_later_is_asked_again() {
        let passing: Vec<u16> = (100..600).filter(|&s| is_passing(s)).collect();
        assert_eq!(passing, [408, 425, 429, 500, 502, 503, 504]);
    }

    #[test]
    fn responses_come_back_and_cut_ones_are_refused() {
        let r = HttpResponse {
            status: 404,
            headers: vec![
                ("a".to_owned(), b"1".to_vec()),
                ("a".to_owned(), vec![0xff]),
            ],
            body: b"none".to_vec(),
        };
        let mut b = Vec::new();
        r.encode(&mut b).unwrap();
        assert_eq!(HttpResponse::decode(&b).unwrap(), r);
        for cut in 0..b.len() - r.body.len() {
            let e = HttpResponse::decode(&b[..cut]).unwrap_err();
            assert_eq!(e.code(), Code::DurableDecode, "{cut}");
        }
        // Nor is a value of another type a response, whatever it holds.
        b[0] = HTTP + 1;
        HttpResponse::decode(&b).unwrap_err();
    }
}
