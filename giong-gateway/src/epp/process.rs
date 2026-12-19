//! One request's exchange with the proxy, in the order the Endpoint Picker
//! Protocol gives it.
//!
//! The proxy opens one `Process` stream for each HTTP request and sends
//! what it sees of it: the request's headers, its body in pieces, then the
//! response's headers and body. In the protocol's streaming mode the proxy
//! keeps nothing itself: a piece of a body goes on only when the picker
//! sends it back, and the answers must come in the order headers, body,
//! trailers. So [`Exchange`] keeps the request's body until its end, picks
//! a pod from the whole prompt, answers the headers with the pod's address
//! and then gives the body back; everything after that it gives back as it
//! comes.
//!
//! [`Exchange`] decides, [`send`] writes the decision as external
//! processing messages, [`Picker`] is the gRPC service that joins the two.

use std::sync::Arc;

use giong_grpc::{Code, RequestStream, Sink, Status};

use super::pick::{Held, Pods, Refused};
use super::proto::envoy::service::ext_proc::v3 as ext;
use super::proto::google::protobuf as pb;
use crate::error::{Error, ErrorKind};
use crate::scan;

/// The metadata namespace and key under which the proxy names the
/// endpoints a request may go to.
const SUBSET_NAMESPACE: &str = "envoy.lb.subset_hint";
const SUBSET_KEY: &str = "x-gateway-destination-endpoint-subset";
/// The request header, and the key of the dynamic metadata under
/// [`DESTINATION_NAMESPACE`], that carry the endpoints picked.
const DESTINATION_KEY: &str = "x-gateway-destination-endpoint";
const DESTINATION_NAMESPACE: &str = "envoy.lb";
/// The key under [`DESTINATION_NAMESPACE`] with the endpoint that answered.
const SERVED_KEY: &str = "x-gateway-destination-endpoint-served";

/// The most bytes of a body in one message to the proxy. Envoy asks for
/// pieces of at most 64 KiB; the extension's own picker sends 62,000.
const PIECE: usize = 62_000;

/// Where a request's exchange is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing came yet.
    New,
    /// The request's headers came and are not answered: its body is kept
    /// until its end.
    Body,
    /// A pod is picked and the proxy has the answer to the headers.
    Sent,
    /// The request was refused: the proxy answers the client itself.
    Over,
}

/// A request's exchange with the proxy.
pub(crate) struct Exchange {
    pods: Arc<Pods>,
    /// The most bytes of a request's body kept to pick by its prompt.
    max_body: usize,
    phase: Phase,
    /// The endpoints the proxy allows, when it named any.
    subset: Option<Vec<String>>,
    body: Vec<u8>,
    /// The request's place on its pod, from the pick to the response's end.
    held: Option<Held>,
}

/// A piece of a body to give back to the proxy.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Echo<'a> {
    pub(crate) body: &'a [u8],
    /// Whether the body ends with this piece.
    pub(crate) end: bool,
}

/// What to answer the proxy.
#[derive(Debug)]
pub(crate) enum Reply<'a> {
    /// Nothing yet: the message is kept, or needs no answer.
    Nothing,
    /// The answer to the request's headers: the endpoints to send it to,
    /// the picked one first. Then the body kept so far, and the answer to
    /// the request's trailers when they are what ended the body.
    Picked {
        endpoints: &'a str,
        body: Option<Echo<'a>>,
        trailers: bool,
    },
    /// The request gets `status` from the proxy, with the error as its
    /// body.
    Refused { status: u16, error: Error },
    /// A piece of the request's body that came after the pick.
    RequestBody(Echo<'a>),
    /// The request's trailers, after the pick.
    RequestTrailers,
    /// The response's headers go on as they are.
    ResponseHeaders,
    /// A piece of the response's body goes on as it is.
    ResponseBody(Echo<'a>),
    /// The response's trailers go on as they are.
    ResponseTrailers,
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidProxyMessage, detail)
}

impl Exchange {
    /// The exchange of a request that goes to one of `pods`. A body longer
    /// than `max_body` is not read for its prompt.
    pub(crate) fn new(pods: Arc<Pods>, max_body: usize) -> Exchange {
        Exchange {
            pods,
            max_body,
            phase: Phase::New,
            subset: None,
            body: Vec::new(),
            held: None,
        }
    }

    /// Takes the proxy's next message and says what to answer.
    ///
    /// Waits only when a pod must be picked and every pod is at its limit.
    ///
    /// # Errors
    ///
    /// `GIONG-E4422` for a message that names nothing, a request's headers
    /// sent twice, and a request's body or trailers without its headers.
    pub(crate) async fn on<'a>(
        &'a mut self,
        message: &ext::ProcessingRequestView<'a>,
    ) -> Result<Reply<'a>, Error> {
        use ext::processing_request::RequestView as Request;

        let Some(request) = message.request() else {
            return Err(invalid(
                "a message that is none of headers, body or trailers",
            ));
        };
        if self.phase == Phase::Over {
            return Ok(Reply::Nothing);
        }
        if self.phase == Phase::Sent && !self.body.is_empty() {
            // Given back with the answer to the headers.
            self.body = Vec::new();
        }
        match request {
            Request::RequestHeaders(headers) => {
                if self.phase != Phase::New {
                    return Err(invalid("the request's headers came twice"));
                }
                self.subset = subset(message);
                if headers.end_of_stream() {
                    return Ok(self.pick(false, None, false).await);
                }
                self.phase = Phase::Body;
                Ok(Reply::Nothing)
            }
            Request::RequestBody(piece) => match self.phase {
                Phase::Body => {
                    self.body.extend_from_slice(piece.body());
                    let end = piece.end_of_stream();
                    if !end && self.body.len() <= self.max_body {
                        return Ok(Reply::Nothing);
                    }
                    // At the end the prompt is whole. Past `max_body` it is
                    // not waited for: the request goes by the pods' loads,
                    // and the rest of its body goes on as it comes.
                    Ok(self.pick(end, Some(end), false).await)
                }
                Phase::Sent => Ok(Reply::RequestBody(Echo {
                    body: piece.body(),
                    end: piece.end_of_stream(),
                })),
                _ => Err(invalid(
                    "a piece of the request's body came before its headers: the proxy must \
                     send the request's headers",
                )),
            },
            Request::RequestTrailers(_) => match self.phase {
                Phase::Body => Ok(self.pick(true, Some(false), true).await),
                Phase::Sent => Ok(Reply::RequestTrailers),
                _ => Err(invalid(
                    "the request's trailers came before its headers: the proxy must send the \
                     request's headers",
                )),
            },
            // The response may be the proxy's own (a timeout while the
            // body was coming), so it is taken in any phase.
            Request::ResponseHeaders(_) => {
                if let (Some(held), Some(served)) = (self.held.as_mut(), served(message)) {
                    held.served_by(served);
                }
                Ok(Reply::ResponseHeaders)
            }
            Request::ResponseBody(piece) => {
                let end = piece.end_of_stream();
                if end {
                    self.held = None;
                }
                Ok(Reply::ResponseBody(Echo {
                    body: piece.body(),
                    end,
                }))
            }
            Request::ResponseTrailers(_) => {
                self.held = None;
                Ok(Reply::ResponseTrailers)
            }
            Request::__Phantom(_) => Ok(Reply::Nothing),
        }
    }

    /// Picks the request's pod: by its prompt when the body kept is
    /// `whole`, by the pods' loads otherwise. `body` is whether the body
    /// kept goes back with the answer, and whether it ends there;
    /// `trailers`, whether the request's trailers are answered too.
    async fn pick(&mut self, whole: bool, body: Option<bool>, trailers: bool) -> Reply<'_> {
        // A body cut off at `max_body` has no prompt worth reading: it is
        // not looked through at all.
        let prompt = match whole.then(|| scan::scan(&self.body)) {
            Some(Ok(scanned)) => Some(self.pods.prompt(&self.body, &scanned.prompt)),
            // Not JSON, or not an object: the pod it goes to will say.
            _ => None,
        };
        match self
            .pods
            .pick(prompt.as_ref(), self.subset.as_deref())
            .await
        {
            Ok(held) => {
                self.phase = Phase::Sent;
                let held = self.held.insert(held);
                Reply::Picked {
                    endpoints: &held.endpoints,
                    body: body.map(|end| Echo {
                        body: &self.body,
                        end,
                    }),
                    trailers,
                }
            }
            Err(why) => {
                self.phase = Phase::Over;
                self.body = Vec::new();
                let (status, error) = self.refusal(why);
                Reply::Refused { status, error }
            }
        }
    }

    /// The status the protocol gives a request without a pod, and why.
    fn refusal(&self, why: Refused) -> (u16, Error) {
        match why {
            Refused::NoEndpoint if !self.pods.synced() => (
                503,
                Error::new(
                    ErrorKind::PoolUnreadable,
                    "the pool's pods were not read yet",
                ),
            ),
            Refused::NoEndpoint => {
                let detail = match &self.subset {
                    Some(allowed) => format!(
                        "none of the pool's ready pods is among the {} endpoints the proxy \
                         allows the request",
                        allowed.len()
                    ),
                    None => "the pool has no ready pod".to_string(),
                };
                (503, Error::new(ErrorKind::NoHealthyEngine, detail))
            }
            Refused::Full => (
                429,
                Error::new(
                    ErrorKind::QueueTimeout,
                    "every pod of the pool stayed at its limit of requests for as long as a \
                     request waits",
                ),
            ),
        }
    }
}

/// The endpoints the proxy allows the request, from the message's
/// metadata: a list of `ip:port`, or one string of them with commas.
/// `None` when the proxy names none; an empty list when it names the key
/// and nothing usable under it, which allows nothing.
fn subset(message: &ext::ProcessingRequestView<'_>) -> Option<Vec<String>> {
    use pb::value::KindView;

    let hint = message
        .metadata_context()?
        .filter_metadata()
        .get(&SUBSET_NAMESPACE)?;
    let value = hint.fields().get(&SUBSET_KEY)?;
    let mut allowed = Vec::new();
    let mut add = |list: &str| {
        allowed.extend(
            list.split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(str::to_string),
        );
    };
    match value.kind() {
        Some(KindView::StringValue(list)) => add(list),
        Some(KindView::ListValue(list)) => {
            for item in list.values().iter() {
                if let Some(KindView::StringValue(entry)) = item.kind() {
                    add(entry);
                }
            }
        }
        _ => {}
    }
    Some(allowed)
}

/// The endpoint that answered the request, when the proxy says.
fn served<'a>(message: &ext::ProcessingRequestView<'a>) -> Option<&'a str> {
    let lb = message
        .metadata_context()?
        .filter_metadata()
        .get(&DESTINATION_NAMESPACE)?;
    match lb.fields().get(&SERVED_KEY)?.kind() {
        Some(pb::value::KindView::StringValue(address)) => Some(address.trim()),
        _ => None,
    }
}

type Responses = Sink<ext::ProcessingResponse<'static>>;

/// Which body a piece is of.
#[derive(Clone, Copy)]
enum Side {
    Request,
    Response,
}

/// Writes `reply` to the proxy.
///
/// # Errors
///
/// The status of the stream when the proxy ended it.
pub(crate) async fn send(responses: &mut Responses, reply: Reply<'_>) -> Result<(), Status> {
    use ext::processing_response::Response;

    match reply {
        Reply::Nothing => Ok(()),
        Reply::Picked {
            endpoints,
            body,
            trailers,
        } => {
            // Envoy's external processing sets a header over the one the
            // client sent (`append` is off unless asked for), so a client
            // cannot name its own pod.
            let value = ext::HeaderValue {
                key: DESTINATION_KEY,
                raw_value: endpoints.as_bytes(),
                ..Default::default()
            };
            let set = [ext::HeaderValueOption {
                header: Some(&value),
                ..Default::default()
            }];
            let mutation = ext::HeaderMutation {
                set_headers: &set,
                ..Default::default()
            };
            let common = ext::CommonResponse {
                header_mutation: Some(&mutation),
                clear_route_cache: true,
                ..Default::default()
            };
            let headers = ext::HeadersResponse {
                response: Some(&common),
                ..Default::default()
            };
            let destination = [(
                DESTINATION_KEY,
                pb::Value {
                    kind: Some(pb::value::Kind::StringValue(endpoints)),
                    ..Default::default()
                },
            )];
            let destination = pb::Struct {
                fields: &destination,
                ..Default::default()
            };
            let namespace = [(
                DESTINATION_NAMESPACE,
                pb::Value {
                    kind: Some(pb::value::Kind::StructValue(&destination)),
                    ..Default::default()
                },
            )];
            let metadata = pb::Struct {
                fields: &namespace,
                ..Default::default()
            };
            responses
                .send(&ext::ProcessingResponse {
                    dynamic_metadata: Some(&metadata),
                    response: Some(Response::RequestHeaders(&headers)),
                    ..Default::default()
                })
                .await?;
            if let Some(echo) = body {
                send_body(responses, Side::Request, echo).await?;
            }
            if trailers {
                send_trailers(responses, Side::Request).await?;
            }
            Ok(())
        }
        Reply::Refused { status, error } => {
            let code = error.code();
            let mut body = String::with_capacity(256);
            body.push_str("{\"error\":{\"message\":");
            giong_json::write_str(&mut body, &error.to_string());
            body.push_str(",\"type\":\"");
            body.push_str(error.kind().openai_type());
            body.push_str("\",\"param\":null,\"code\":\"");
            body.push_str(&code);
            body.push_str("\"}}");
            let header = |key, value: &'static str| ext::HeaderValue {
                key,
                raw_value: value.as_bytes(),
                ..Default::default()
            };
            let values = [
                header("content-type", "application/json"),
                header("retry-after", "1"),
                ext::HeaderValue {
                    key: "giong-error",
                    raw_value: code.as_bytes(),
                    ..Default::default()
                },
            ];
            let set = values.each_ref().map(|value| ext::HeaderValueOption {
                header: Some(value),
                ..Default::default()
            });
            let headers = ext::HeaderMutation {
                set_headers: &set,
                ..Default::default()
            };
            let status = ext::HttpStatus {
                code: i32::from(status),
                ..Default::default()
            };
            let immediate = ext::ImmediateResponse {
                status: Some(&status),
                headers: Some(&headers),
                body: body.as_bytes(),
                details: &code,
                ..Default::default()
            };
            responses
                .send(&ext::ProcessingResponse {
                    response: Some(Response::ImmediateResponse(&immediate)),
                    ..Default::default()
                })
                .await
        }
        Reply::RequestBody(echo) => send_body(responses, Side::Request, echo).await,
        Reply::ResponseBody(echo) => send_body(responses, Side::Response, echo).await,
        Reply::RequestTrailers => send_trailers(responses, Side::Request).await,
        Reply::ResponseTrailers => send_trailers(responses, Side::Response).await,
        Reply::ResponseHeaders => {
            let headers = ext::HeadersResponse::default();
            responses
                .send(&ext::ProcessingResponse {
                    response: Some(Response::ResponseHeaders(&headers)),
                    ..Default::default()
                })
                .await
        }
    }
}

/// Gives a body back in pieces the proxy takes; an empty one as one empty
/// piece, which still says whether the body ends.
async fn send_body(responses: &mut Responses, side: Side, echo: Echo<'_>) -> Result<(), Status> {
    use ext::processing_response::Response;

    let mut rest = echo.body;
    loop {
        let (piece, after) = rest.split_at(rest.len().min(PIECE));
        rest = after;
        let streamed = ext::StreamedBodyResponse {
            body: piece,
            end_of_stream: echo.end && rest.is_empty(),
            ..Default::default()
        };
        let mutation = ext::BodyMutation {
            mutation: Some(ext::body_mutation::Mutation::StreamedResponse(&streamed)),
            ..Default::default()
        };
        let common = ext::CommonResponse {
            body_mutation: Some(&mutation),
            ..Default::default()
        };
        let body = ext::BodyResponse {
            response: Some(&common),
            ..Default::default()
        };
        responses
            .send(&ext::ProcessingResponse {
                response: Some(match side {
                    Side::Request => Response::RequestBody(&body),
                    Side::Response => Response::ResponseBody(&body),
                }),
                ..Default::default()
            })
            .await?;
        if rest.is_empty() {
            return Ok(());
        }
    }
}

async fn send_trailers(responses: &mut Responses, side: Side) -> Result<(), Status> {
    use ext::processing_response::Response;

    let trailers = ext::TrailersResponse::default();
    responses
        .send(&ext::ProcessingResponse {
            response: Some(match side {
                Side::Request => Response::RequestTrailers(&trailers),
                Side::Response => Response::ResponseTrailers(&trailers),
            }),
            ..Default::default()
        })
        .await
}

/// The external processing service: every stream is one request's
/// [`Exchange`].
pub(crate) struct Picker {
    pods: Arc<Pods>,
    max_body: usize,
}

impl Picker {
    /// A picker over `pods` that reads the prompt of bodies up to
    /// `max_body` bytes.
    pub(crate) fn new(pods: Arc<Pods>, max_body: usize) -> Picker {
        Picker { pods, max_body }
    }
}

/// An invalid message ends the stream with `INVALID_ARGUMENT`; what the
/// request then gets is the proxy's choice (the pool's failure mode).
fn status(error: Error) -> Status {
    Status::new(Code::InvalidArgument, error.to_string())
}

impl ext::external_processor::ExternalProcessor for Picker {
    async fn process(
        &self,
        mut requests: RequestStream<ext::ProcessingRequest<'static>>,
        mut responses: Responses,
    ) -> Result<(), Status> {
        let mut exchange = Exchange::new(self.pods.clone(), self.max_body);
        while let Some(received) = requests.message().await? {
            let message = received
                .message()
                .map_err(|e| status(invalid(e.message().to_string())))?;
            let reply = exchange.on(&message).await.map_err(status)?;
            send(&mut responses, reply).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use giong_proto::Encode;

    use super::*;

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        giong::Builder::new().workers(1).block_on(f).unwrap()
    }

    fn pods(addresses: &[&str]) -> Arc<Pods> {
        let pods = Pods::new(None, Duration::from_millis(50));
        set(&pods, addresses);
        pods
    }

    fn set(pods: &Pods, addresses: &[&str]) {
        let list: Vec<(String, u16)> = addresses.iter().map(|a| (a.to_string(), 8000)).collect();
        pods.set(&list);
    }

    /// A message of the proxy, encoded as it comes off the stream.
    fn message(request: ext::processing_request::Request<'_>) -> Vec<u8> {
        with_metadata(request, &[])
    }

    fn with_metadata(
        request: ext::processing_request::Request<'_>,
        metadata: &[(&str, pb::Struct<'_>)],
    ) -> Vec<u8> {
        let metadata = ext::Metadata {
            filter_metadata: metadata,
            ..Default::default()
        };
        ext::ProcessingRequest {
            metadata_context: (!metadata.filter_metadata.is_empty()).then_some(&metadata),
            request: Some(request),
            ..Default::default()
        }
        .encode_to_vec()
        .unwrap()
    }

    fn headers(end: bool) -> Vec<u8> {
        headers_with(end, &[])
    }

    fn headers_with(end: bool, metadata: &[(&str, pb::Struct<'_>)]) -> Vec<u8> {
        let headers = ext::HttpHeaders {
            end_of_stream: end,
            ..Default::default()
        };
        with_metadata(
            ext::processing_request::Request::RequestHeaders(&headers),
            metadata,
        )
    }

    fn body(bytes: &[u8], end: bool) -> Vec<u8> {
        let body = ext::HttpBody {
            body: bytes,
            end_of_stream: end,
            ..Default::default()
        };
        message(ext::processing_request::Request::RequestBody(&body))
    }

    fn response_body(bytes: &[u8], end: bool) -> Vec<u8> {
        let body = ext::HttpBody {
            body: bytes,
            end_of_stream: end,
            ..Default::default()
        };
        message(ext::processing_request::Request::ResponseBody(&body))
    }

    fn string(value: &str) -> pb::Value<'_> {
        pb::Value {
            kind: Some(pb::value::Kind::StringValue(value)),
            ..Default::default()
        }
    }

    /// What an exchange answers, in a form that outlives the message.
    #[derive(Debug, PartialEq, Eq)]
    enum Got {
        Nothing,
        Picked(String, Option<(Vec<u8>, bool)>, bool),
        Refused(u16, u16),
        RequestBody(Vec<u8>, bool),
        Other(&'static str),
    }

    async fn feed(exchange: &mut Exchange, bytes: &[u8]) -> Result<Got, Error> {
        let view = ext::ProcessingRequestView::decode(bytes).unwrap();
        Ok(match exchange.on(&view).await? {
            Reply::Nothing => Got::Nothing,
            Reply::Picked {
                endpoints,
                body,
                trailers,
            } => Got::Picked(
                endpoints.to_string(),
                body.map(|e| (e.body.to_vec(), e.end)),
                trailers,
            ),
            Reply::Refused { status, error } => Got::Refused(status, error.kind().number()),
            Reply::RequestBody(e) => Got::RequestBody(e.body.to_vec(), e.end),
            Reply::RequestTrailers => Got::Other("request trailers"),
            Reply::ResponseHeaders => Got::Other("response headers"),
            Reply::ResponseBody(_) => Got::Other("response body"),
            Reply::ResponseTrailers => Got::Other("response trailers"),
        })
    }

    fn first(endpoints: &str) -> &str {
        endpoints.split(',').next().unwrap()
    }

    const CHAT: &[u8] = br#"{"model":"m","messages":[{"role":"system","content":"You are a careful assistant that answers in one short paragraph and names its sources."},{"role":"user","content":"What is a prefix cache?"}]}"#;

    #[test]
    fn a_request_without_a_body_is_answered_at_its_headers() {
        run(async {
            let pods = pods(&["10.0.0.1"]);
            let mut exchange = Exchange::new(pods.clone(), 1 << 20);
            let got = feed(&mut exchange, &headers(true)).await.unwrap();
            assert_eq!(got, Got::Picked("10.0.0.1:8000".into(), None, false));
            assert_eq!(pods.loads(), [("10.0.0.1:8000".to_string(), 1)]);
            drop(exchange);
            assert_eq!(pods.loads(), [("10.0.0.1:8000".to_string(), 0)]);
        });
    }

    #[test]
    fn the_body_is_kept_to_its_end_then_goes_back_after_the_answer() {
        run(async {
            let pods = pods(&["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
            let (one, two) = CHAT.split_at(40);
            let mut picked = Vec::new();
            for _ in 0..4 {
                let mut exchange = Exchange::new(pods.clone(), 1 << 20);
                assert_eq!(
                    feed(&mut exchange, &headers(false)).await.unwrap(),
                    Got::Nothing
                );
                assert_eq!(
                    feed(&mut exchange, &body(one, false)).await.unwrap(),
                    Got::Nothing
                );
                let Got::Picked(endpoints, Some((back, true)), false) =
                    feed(&mut exchange, &body(two, true)).await.unwrap()
                else {
                    panic!("the end of the body picks");
                };
                assert_eq!(back, CHAT);
                // The picked pod first, then the two others to fall back to.
                assert_eq!(endpoints.split(',').count(), 3);
                picked.push(first(&endpoints).to_string());
            }
            // One prompt, one pod: the one whose cache holds it.
            assert!(picked.iter().all(|p| p == &picked[0]), "{picked:?}");
        });
    }

    #[test]
    fn the_proxys_subset_limits_the_pods() {
        run(async {
            let pods = pods(&["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
            let hint = |value: pb::Value<'_>| {
                let fields = [(SUBSET_KEY, value)];
                let hint = pb::Struct {
                    fields: &fields,
                    ..Default::default()
                };
                headers_with(true, &[(SUBSET_NAMESPACE, hint)])
            };
            let pick = |bytes: Vec<u8>| {
                let pods = pods.clone();
                async move {
                    let mut exchange = Exchange::new(pods, 1 << 20);
                    feed(&mut exchange, &bytes).await.unwrap()
                }
            };

            // One string with commas; an address without a port is every
            // port of it.
            for _ in 0..8 {
                let Got::Picked(endpoints, None, false) =
                    pick(hint(string("10.0.0.2:8000, 10.0.0.3"))).await
                else {
                    panic!("a pod of the subset is picked");
                };
                assert!(!endpoints.contains("10.0.0.1:"), "{endpoints}");
            }
            // A list.
            let items = [string("10.0.0.3:8000")];
            let list = pb::ListValue {
                values: &items,
                ..Default::default()
            };
            let value = pb::Value {
                kind: Some(pb::value::Kind::ListValue(&list)),
                ..Default::default()
            };
            assert_eq!(
                pick(hint(value)).await,
                Got::Picked("10.0.0.3:8000".into(), None, false)
            );
            // The key with nothing the pool has: no endpoint, 503.
            assert_eq!(
                pick(hint(string("10.9.9.9:8000"))).await,
                Got::Refused(503, 4402)
            );
            assert_eq!(pick(hint(string(""))).await, Got::Refused(503, 4402));
            // A refused request holds no place, and what comes after it
            // on its stream is not answered.
            assert!(pods.loads().iter().all(|(_, n)| *n == 0));
        });
    }

    #[test]
    fn a_pool_not_read_yet_and_a_pool_without_pods_refuse_with_503() {
        run(async {
            let pods = Pods::new(None, Duration::from_millis(20));
            let mut exchange = Exchange::new(pods.clone(), 1 << 20);
            assert_eq!(
                feed(&mut exchange, &headers(true)).await.unwrap(),
                Got::Refused(503, 4420)
            );
            assert_eq!(
                feed(&mut exchange, &body(b"{}", true)).await.unwrap(),
                Got::Nothing
            );
            set(&pods, &[]);
            let mut exchange = Exchange::new(pods, 1 << 20);
            assert_eq!(
                feed(&mut exchange, &headers(true)).await.unwrap(),
                Got::Refused(503, 4402)
            );
        });
    }

    #[test]
    fn pods_at_their_limit_refuse_with_429_until_one_is_free() {
        run(async {
            let pods = Pods::new(Some(1), Duration::from_millis(20));
            set(&pods, &["10.0.0.1"]);
            let mut held = Exchange::new(pods.clone(), 1 << 20);
            assert!(matches!(
                feed(&mut held, &headers(true)).await.unwrap(),
                Got::Picked(..)
            ));
            let mut waits = Exchange::new(pods.clone(), 1 << 20);
            assert_eq!(
                feed(&mut waits, &headers(true)).await.unwrap(),
                Got::Refused(429, 4404)
            );
            // The response's end gives the place back.
            assert_eq!(
                feed(&mut held, &response_body(b"done", true))
                    .await
                    .unwrap(),
                Got::Other("response body")
            );
            let mut next = Exchange::new(pods, 1 << 20);
            assert!(matches!(
                feed(&mut next, &headers(true)).await.unwrap(),
                Got::Picked(..)
            ));
        });
    }

    #[test]
    fn a_body_past_the_limit_is_not_waited_for() {
        run(async {
            let pods = pods(&["10.0.0.1"]);
            let mut exchange = Exchange::new(pods, 8);
            feed(&mut exchange, &headers(false)).await.unwrap();
            assert_eq!(
                feed(&mut exchange, &body(b"{\"mo", false)).await.unwrap(),
                Got::Nothing
            );
            assert_eq!(
                feed(&mut exchange, &body(b"del\":\"m\"", false))
                    .await
                    .unwrap(),
                Got::Picked(
                    "10.0.0.1:8000".into(),
                    Some((b"{\"model\":\"m\"".to_vec(), false)),
                    false
                )
            );
            assert_eq!(
                feed(&mut exchange, &body(b"}", true)).await.unwrap(),
                Got::RequestBody(b"}".to_vec(), true)
            );
        });
    }

    #[test]
    fn trailers_end_a_body_too() {
        run(async {
            let pods = pods(&["10.0.0.1"]);
            let mut exchange = Exchange::new(pods, 1 << 20);
            feed(&mut exchange, &headers(false)).await.unwrap();
            feed(&mut exchange, &body(CHAT, false)).await.unwrap();
            let trailers = ext::HttpTrailers::default();
            let got = feed(
                &mut exchange,
                &message(ext::processing_request::Request::RequestTrailers(&trailers)),
            )
            .await
            .unwrap();
            assert_eq!(
                got,
                Got::Picked("10.0.0.1:8000".into(), Some((CHAT.to_vec(), false)), true)
            );
        });
    }

    #[test]
    fn the_pod_that_answered_takes_the_requests_place() {
        run(async {
            let pods = pods(&["10.0.0.1", "10.0.0.2"]);
            let mut exchange = Exchange::new(pods.clone(), 1 << 20);
            let Got::Picked(endpoints, None, false) =
                feed(&mut exchange, &headers(true)).await.unwrap()
            else {
                panic!("picked");
            };
            let mut all = endpoints.split(',');
            let (picked, other) = (all.next().unwrap(), all.next().unwrap());
            let fields = [(SERVED_KEY, string(other))];
            let lb = pb::Struct {
                fields: &fields,
                ..Default::default()
            };
            let response = ext::HttpHeaders::default();
            let got = feed(
                &mut exchange,
                &with_metadata(
                    ext::processing_request::Request::ResponseHeaders(&response),
                    &[(DESTINATION_NAMESPACE, lb)],
                ),
            )
            .await
            .unwrap();
            assert_eq!(got, Got::Other("response headers"));
            let loads = pods.loads();
            let load = |address: &str| loads.iter().find(|(a, _)| a == address).unwrap().1;
            assert_eq!((load(picked), load(other)), (0, 1));
            let trailers = ext::HttpTrailers::default();
            feed(
                &mut exchange,
                &message(ext::processing_request::Request::ResponseTrailers(
                    &trailers,
                )),
            )
            .await
            .unwrap();
            assert!(pods.loads().iter().all(|(_, n)| *n == 0));
        });
    }

    /// The picker behind a gRPC server on a loopback port, and a client
    /// that plays the proxy.
    fn proxy(pods: Arc<Pods>, max_body: usize) -> ext::external_processor::ExternalProcessorClient {
        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = giong_grpc::Server::new().add(
            ext::external_processor::ExternalProcessorServer::new(Picker::new(pods, max_body)),
        );
        giong::spawn(async move { giong_http::Server::new().serve(listener, server).await });
        let channel = giong_grpc::Channel::new(&format!("http://{addr}")).unwrap();
        ext::external_processor::ExternalProcessorClient::new(channel)
    }

    #[test]
    fn over_grpc_the_answers_come_in_the_protocols_order() {
        use ext::body_mutation::MutationView;
        use ext::processing_request::Request;
        use ext::processing_response::ResponseView;

        run(async {
            let pods = pods(&["10.0.0.1"]);
            let client = proxy(pods.clone(), 1 << 20);
            let (mut requests, mut responses) = client.process(giong_grpc::CallOptions::new());

            let mut prompt = br#"{"model":"m","prompt":""#.to_vec();
            prompt.resize(150_000, b'a');
            prompt.extend_from_slice(b"\"}");
            let headers = ext::HttpHeaders::default();
            requests
                .send(&ext::ProcessingRequest {
                    request: Some(Request::RequestHeaders(&headers)),
                    ..Default::default()
                })
                .await
                .unwrap();
            let pieces: Vec<&[u8]> = prompt.chunks(60_000).collect();
            for (n, piece) in pieces.iter().enumerate() {
                let body = ext::HttpBody {
                    body: piece,
                    end_of_stream: n + 1 == pieces.len(),
                    ..Default::default()
                };
                requests
                    .send(&ext::ProcessingRequest {
                        request: Some(Request::RequestBody(&body)),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
            }

            // The answer to the headers first: the header, the metadata
            // and a new route.
            let received = responses.message().await.unwrap().unwrap();
            let answer = received.message().unwrap();
            let Some(ResponseView::RequestHeaders(headers)) = answer.response() else {
                panic!("the headers are answered before the body: {answer:?}");
            };
            let common = headers.response().unwrap();
            assert!(common.clear_route_cache());
            let set = common.header_mutation().unwrap().set_headers().to_vec();
            assert_eq!(set.len(), 1);
            let header = set[0].header().unwrap();
            assert_eq!(
                (header.key(), header.raw_value()),
                (DESTINATION_KEY, &b"10.0.0.1:8000"[..])
            );
            let lb = answer
                .dynamic_metadata()
                .unwrap()
                .fields()
                .get(&DESTINATION_NAMESPACE)
                .unwrap();
            let Some(pb::value::KindView::StructValue(lb)) = lb.kind() else {
                panic!("envoy.lb is a struct");
            };
            let Some(pb::value::KindView::StringValue(endpoint)) =
                lb.fields().get(&DESTINATION_KEY).unwrap().kind().cloned()
            else {
                panic!("the endpoint is a string");
            };
            assert_eq!(endpoint, "10.0.0.1:8000");
            drop(received);

            // Then the body, whole, in pieces the proxy takes, the last
            // one marked.
            let mut back = Vec::new();
            loop {
                let received = responses.message().await.unwrap().unwrap();
                let answer = received.message().unwrap();
                let Some(ResponseView::RequestBody(body)) = answer.response() else {
                    panic!("the body comes back after the headers: {answer:?}");
                };
                let Some(MutationView::StreamedResponse(piece)) =
                    body.response().unwrap().body_mutation().unwrap().mutation()
                else {
                    panic!("a streamed piece");
                };
                assert!(piece.body().len() <= PIECE);
                back.extend_from_slice(piece.body());
                if piece.end_of_stream() {
                    break;
                }
                assert_eq!(piece.body().len(), PIECE);
            }
            assert_eq!(back, prompt);
            assert_eq!(pods.loads(), [("10.0.0.1:8000".to_string(), 1)]);

            // The response goes on as it is, and its end frees the pod.
            let headers = ext::HttpHeaders::default();
            requests
                .send(&ext::ProcessingRequest {
                    request: Some(Request::ResponseHeaders(&headers)),
                    ..Default::default()
                })
                .await
                .unwrap();
            let received = responses.message().await.unwrap().unwrap();
            assert!(matches!(
                received.message().unwrap().response(),
                Some(ResponseView::ResponseHeaders(_))
            ));
            let body = ext::HttpBody {
                body: b"data: [DONE]\n\n",
                end_of_stream: true,
                ..Default::default()
            };
            requests
                .send(&ext::ProcessingRequest {
                    request: Some(Request::ResponseBody(&body)),
                    ..Default::default()
                })
                .await
                .unwrap();
            let received = responses.message().await.unwrap().unwrap();
            let answer = received.message().unwrap();
            let Some(ResponseView::ResponseBody(body)) = answer.response() else {
                panic!("the response's body goes on: {answer:?}");
            };
            let Some(MutationView::StreamedResponse(piece)) =
                body.response().unwrap().body_mutation().unwrap().mutation()
            else {
                panic!("a streamed piece");
            };
            assert_eq!(
                (piece.body(), piece.end_of_stream()),
                (&b"data: [DONE]\n\n"[..], true)
            );
            drop(received);
            requests.finish();
            assert!(responses.message().await.unwrap().is_none());
            assert_eq!(pods.loads(), [("10.0.0.1:8000".to_string(), 0)]);
        });
    }

    #[test]
    fn over_grpc_a_refusal_is_an_immediate_response_and_an_invalid_message_ends_the_stream() {
        use ext::processing_request::Request;
        use ext::processing_response::ResponseView;

        run(async {
            let pods = pods(&[]);
            let client = proxy(pods.clone(), 1 << 20);
            let (mut requests, mut responses) = client.process(giong_grpc::CallOptions::new());
            let headers = ext::HttpHeaders {
                end_of_stream: true,
                ..Default::default()
            };
            requests
                .send(&ext::ProcessingRequest {
                    request: Some(Request::RequestHeaders(&headers)),
                    ..Default::default()
                })
                .await
                .unwrap();
            let received = responses.message().await.unwrap().unwrap();
            let answer = received.message().unwrap();
            let Some(ResponseView::ImmediateResponse(immediate)) = answer.response() else {
                panic!("no pod: the proxy answers itself: {answer:?}");
            };
            assert_eq!(immediate.status().unwrap().code(), 503);
            assert_eq!(immediate.details(), "GIONG-E4402");
            let body = giong_json::parse(std::str::from_utf8(immediate.body()).unwrap()).unwrap();
            assert_eq!(body["error"]["code"].as_str(), Some("GIONG-E4402"));
            let set = immediate.headers().unwrap().set_headers().to_vec();
            let header = |name: &str| {
                set.iter()
                    .filter_map(|h| h.header())
                    .find(|h| h.key() == name)
                    .map(|h| h.raw_value().to_vec())
            };
            assert_eq!(header("giong-error").as_deref(), Some(&b"GIONG-E4402"[..]));
            assert_eq!(
                header("content-type").as_deref(),
                Some(&b"application/json"[..])
            );
            drop(received);

            // A message that names nothing ends the stream with a status
            // the proxy's failure mode acts on.
            let (mut requests, mut responses) = client.process(giong_grpc::CallOptions::new());
            requests
                .send(&ext::ProcessingRequest::default())
                .await
                .unwrap();
            let status = responses.message().await.unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument);
            assert!(status.message().contains("GIONG-E4422"), "{status:?}");
        });
    }

    #[test]
    fn messages_out_of_order_are_refused() {
        run(async {
            let pods = pods(&["10.0.0.1"]);
            let kind = |r: Result<Got, Error>| r.unwrap_err().kind();

            let mut exchange = Exchange::new(pods.clone(), 1 << 20);
            let nothing = ext::ProcessingRequest::default().encode_to_vec().unwrap();
            assert_eq!(
                kind(feed(&mut exchange, &nothing).await),
                ErrorKind::InvalidProxyMessage
            );
            assert_eq!(
                kind(feed(&mut exchange, &body(b"{}", true)).await),
                ErrorKind::InvalidProxyMessage
            );
            feed(&mut exchange, &headers(false)).await.unwrap();
            assert_eq!(
                kind(feed(&mut exchange, &headers(false)).await),
                ErrorKind::InvalidProxyMessage
            );
        });
    }
}
