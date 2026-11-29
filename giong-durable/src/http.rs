//! HTTP requests as steps (feature `http`): [`Run::http`] sends a request
//! through a giong-http [`Client`] with the step's [`Run::key`] in an
//! `Idempotency-Key` header, records the response, and on replay returns
//! the recorded response without sending anything.
//!
//! Why requests, and not every I/O completion: a workflow that crashed
//! cannot go on from the middle of a connection. Its sockets, TLS sessions
//! and open transactions died with the process, and code that resumed
//! after replaying their completions would go on using connections that no
//! longer exist. A request on a pooled client opens, uses and gives back
//! its connection within the step, so a step boundary is a point where
//! nothing live crosses, and replay can stop there and go on for real.

use giong_http::client::{Client, RequestBuilder};

use crate::{Code, Error, Journal, Run, Value};

/// The name of the header that carries the step's key.
pub const IDEMPOTENCY_KEY: &str = "Idempotency-Key";

/// A response an HTTP step recorded: what [`Run::http`] returns, live or on
/// replay.
#[derive(Clone, Debug, PartialEq, Eq)]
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

impl Value for HttpResponse {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.status.to_le_bytes());
        out.extend_from_slice(&(self.headers.len() as u32).to_le_bytes());
        for (name, value) in &self.headers {
            for part in [name.as_bytes(), value] {
                out.extend_from_slice(&(part.len() as u32).to_le_bytes());
                out.extend_from_slice(part);
            }
        }
        out.extend_from_slice(&self.body);
    }

    fn decode(b: &[u8]) -> Result<Self, Error> {
        let bad = || {
            Error::new(
                Code::DurableDecode,
                format!(
                    "a recorded value of {} bytes is not an HTTP response",
                    b.len()
                ),
                "the step was recorded by something other than Run::http (its name was \
                 reused); give one of the two steps another name.",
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

impl<J: Journal> Run<J> {
    /// Sends `method url` through `client` as the next step, or on replay
    /// returns the response it recorded.
    ///
    /// `build` adds what the request needs (a body, headers) to the request
    /// builder. The step is named `"{method} {url}"`, and the request carries
    /// the step's [`key`](Run::key) in an `Idempotency-Key` header: a crash
    /// after the server acted but before the response was recorded sends
    /// the request again on recovery, with the same key, so a server that
    /// honours the header acts once.
    ///
    /// Any response is the step's result and is recorded, whatever its
    /// status. When the request fails before a response
    /// (`GIONG-E0707`, [`Code::DurableRequest`]), nothing is recorded:
    /// calling again tries the same step again, with the same key.
    ///
    /// Not cancel safe: if the future is dropped, the request may have
    /// reached the server and the response may still become durable. Drop
    /// the `Run` too, and continue the workflow from
    /// [`Durable::recover`](crate::Durable::recover).
    pub async fn http(
        &mut self,
        client: &Client,
        method: &str,
        url: &str,
        build: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<HttpResponse, Error> {
        let name = format!("{method} {url}");
        let key = self.key();
        let sent = self
            .try_step(&name, || async {
                let request = build(client.request(method, url)).header(IDEMPOTENCY_KEY, &key);
                let response = request.send().await?;
                Ok::<_, giong_http::client::Error>(HttpResponse {
                    status: response.status(),
                    headers: response
                        .headers()
                        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_vec()))
                        .collect(),
                    body: response.body().to_vec(),
                })
            })
            .await?;
        sent.map_err(|e| {
            Error::new(
                Code::DurableRequest,
                format!(
                    "step {name:?} of workflow {} got no response: {e}",
                    self.id()
                ),
                "call Run::http again for the same step, or recover the workflow later: the \
                 request goes again with the same Idempotency-Key.",
            )
        })
    }
}
