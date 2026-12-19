//! What the picker's fuzz targets run ([`crate::fuzzing`]).

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use giong_json::Value;

use super::kube::{self, Event, Lines, Pool};
use super::pick::Pods;
use super::process::{Exchange, Reply};
use super::proto::envoy::service::ext_proc::v3 as ext;
use crate::error::ErrorKind;

const POOL: &str = r#"{"metadata": {"name": "qwen", "uid": "1f0e-7", "resourceVersion": "7"},
    "spec": {"selector": {"matchLabels": {"app": "vllm"}}, "targetPorts": [{"number": 8000}]}}"#;

/// `data` as what the Kubernetes API sends: a stream of watch lines, cut
/// into pieces by its first byte, must come out as the same lines however
/// it is cut; each line is read as an event of the pods' watch, as an
/// event of the pool's watch and as a pool. Nothing panics, an error is
/// one of the picker's two, an event the pods' watch accepts is a JSON
/// object with an `object`, and a pool that is read has a selector and a
/// port.
pub(crate) fn kube(data: &[u8]) {
    let Some((&size, data)) = data.split_first() else {
        return;
    };
    let size = usize::from(size).max(1);
    let mut whole = Lines::default();
    let mut lines = Vec::new();
    if whole.push(data).is_ok() {
        while let Some(line) = whole.next() {
            lines.push(line);
        }
    }
    let mut split = Lines::default();
    let mut again = Vec::new();
    for piece in data.chunks(size) {
        split
            .push(piece)
            .expect("a piece of a stream that fits whole");
        while let Some(line) = split.next() {
            again.push(line);
        }
    }
    assert_eq!(lines, again, "pieces of {size}");

    let known = Pool::read(&giong_json::parse(POOL).unwrap()).unwrap();
    for line in &lines {
        let parsed = std::str::from_utf8(line)
            .ok()
            .and_then(|text| giong_json::parse(text).ok());
        match kube::event(line) {
            Ok((event, at)) => {
                let value = parsed.as_ref().expect("an event is JSON");
                let object = value.get("object").expect("an event has an object");
                assert_eq!(
                    at.as_deref(),
                    object
                        .pointer("/metadata/resourceVersion")
                        .and_then(Value::as_str)
                );
                if let Event::Pod(name, _) | Event::Gone(name) = event {
                    assert_eq!(
                        Some(name.as_str()),
                        object.pointer("/metadata/name").and_then(Value::as_str)
                    );
                }
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed),
        }
        match kube::pool_event(line, &known) {
            Ok(_) => assert!(parsed.as_ref().is_some_and(|v| v.get("object").is_some())),
            Err(e) => assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed),
        }
        if let Some(value) = &parsed {
            match Pool::read(value) {
                Ok(pool) => {
                    assert!(!pool.selector.is_empty() && !pool.ports.is_empty());
                    assert!(pool.ports.iter().all(|port| *port != 0));
                    // What goes into the pods' URL is a query, nothing more.
                    let query = pool.query();
                    assert!(query
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)));
                }
                Err(e) => assert_eq!(e.kind(), ErrorKind::PoolUnreadable),
            }
        }
    }
}

struct Idle;

impl Wake for Idle {
    fn wake(self: Arc<Self>) {}
}

/// `data` as what a proxy sends on one stream: its first byte says how
/// many pods the pool has, whether they were read and how much of a body
/// is kept; then messages, each after its length in two bytes. Whatever
/// comes, nothing panics and nothing waits (the pods have no limit); a
/// request is answered at most once, with pods of the pool, each named
/// once; once it is picked for, the body given back is the body that came,
/// byte for byte; a refused request is answered nothing more; and when
/// the stream is gone no pod is left with a request.
pub(crate) fn exchange(data: &[u8]) {
    let Some((&setup, mut data)) = data.split_first() else {
        return;
    };
    let addresses: Vec<(String, u16)> = (0..usize::from(setup & 3))
        .map(|n| (format!("10.0.0.{}", n + 1), 8000))
        .collect();
    let pods = Pods::new(None, Duration::from_millis(1));
    if setup & 4 == 0 {
        pods.set(&addresses);
    }
    let max_body = [0, 16, 300, 1 << 20][usize::from(setup >> 3) & 3];
    let mut exchange = Exchange::new(pods.clone(), max_body);

    let waker = Waker::from(Arc::new(Idle));
    let mut cx = Context::from_waker(&waker);
    let (mut came, mut back) = (Vec::new(), Vec::new());
    let (mut answered, mut picked, mut refused) = (0, false, false);
    while data.len() >= 2 {
        let len = usize::from(u16::from_le_bytes([data[0], data[1]])).min(data.len() - 2);
        let (message, rest) = data[2..].split_at(len);
        data = rest;
        let Ok(view) = ext::ProcessingRequestView::decode(message) else {
            continue;
        };
        let body_piece = match view.request() {
            Some(ext::processing_request::RequestView::RequestBody(piece)) => Some(piece.body()),
            _ => None,
        };
        let reply = {
            let on = std::pin::pin!(exchange.on(&view));
            match on.poll(&mut cx) {
                Poll::Ready(reply) => reply,
                Poll::Pending => panic!("an exchange waited, with pods that have no limit"),
            }
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::InvalidProxyMessage);
                continue;
            }
        };
        if refused {
            assert!(matches!(reply, Reply::Nothing), "{reply:?} after a refusal");
            continue;
        }
        // A piece of the request's body counts once the exchange took it.
        if let Some(piece) = body_piece {
            came.extend_from_slice(piece);
        }
        match reply {
            Reply::Picked {
                endpoints, body, ..
            } => {
                answered += 1;
                picked = true;
                let named: Vec<&str> = endpoints.split(',').collect();
                assert!((1..=3).contains(&named.len()), "{endpoints}");
                for (n, endpoint) in named.iter().enumerate() {
                    assert!(
                        addresses
                            .iter()
                            .any(|(ip, port)| format!("{ip}:{port}") == *endpoint),
                        "{endpoint} is no pod"
                    );
                    assert!(!named[..n].contains(endpoint), "{endpoints}");
                }
                if let Some(echo) = body {
                    back.extend_from_slice(echo.body);
                }
            }
            Reply::Refused { status, .. } => {
                answered += 1;
                refused = true;
                assert!(status == 503 || status == 429);
            }
            Reply::RequestBody(echo) => {
                assert!(picked, "a body given back before the pick");
                back.extend_from_slice(echo.body);
            }
            _ => {}
        }
        assert!(answered <= 1, "a request answered twice");
        if picked {
            assert!(
                came == back,
                "the body given back is not the body that came"
            );
        } else {
            assert!(back.is_empty());
        }
    }
    drop(exchange);
    assert!(
        pods.loads().iter().all(|(_, requests)| *requests == 0),
        "a pod is left with a request"
    );
}
