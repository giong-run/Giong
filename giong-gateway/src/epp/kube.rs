//! The endpoint picker's small Kubernetes client: it reads one
//! `InferencePool` and follows the pods the pool selects.
//!
//! It speaks the Kubernetes API as any client does: HTTPS to the API
//! server with the service account's token and the cluster's certificate
//! authority (the files every pod is given), JSON answers, a list of the
//! pods followed by a watch from the list's version, and beside it a
//! watch of the pool itself, so a change of its selector or ports, or its
//! end, is seen when it happens. A watch is asked to end after [`WATCH`]
//! and the pool is read again between two, so a connection that went
//! silent is noticed. When the API cannot be reached the picker keeps the
//! pods it read last; when the pool is gone, or may not be read, it has
//! none.
//!
//! What it needs to be allowed: `get` and `watch` on `inferencepools`
//! (`inference.networking.k8s.io`) and `list` and `watch` on `pods`, in the
//! pool's namespace.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use giong_http::client::{Client, StreamingResponse};
use giong_json::Value;
use giong_tls::TlsConnector;

use super::pick::Pods;
use crate::error::{Error, ErrorKind};

/// Where a pod finds its service account.
const ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
/// How long a watch is asked to last.
const WATCH: Duration = Duration::from_secs(50);
/// How long the API may take to answer, and a watch to send its next line.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The pods asked for in one page of a list.
const PAGE: usize = 200;
/// The longest line of a watch taken: one pod, with all its fields.
const MAX_LINE: usize = 4 << 20;
/// The waits between two tries while the API fails.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// How to reach the Kubernetes API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Access {
    /// `https://host:port`, or `http://` for `kubectl proxy`.
    pub(crate) api: String,
    /// The file with the bearer token, read again for each request: the
    /// kubelet writes a new one before the old one ends.
    pub(crate) token_file: Option<PathBuf>,
    /// The certificate authority the API server's certificate is checked
    /// against, PEM.
    pub(crate) ca_file: Option<PathBuf>,
    /// The namespace of the pool and its pods.
    pub(crate) namespace: String,
}

fn api_failed(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::KubernetesApiFailed, detail)
}

fn pool_unreadable(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::PoolUnreadable, detail)
}

impl Access {
    /// What a pod is given: the API server of `KUBERNETES_SERVICE_HOST`
    /// and `KUBERNETES_SERVICE_PORT` (read through `env`), and the service
    /// account's token, certificate authority and namespace under
    /// `account`.
    ///
    /// # Errors
    ///
    /// `GIONG-E4421` outside a pod: the variables are not set, or the
    /// service account is not mounted.
    pub(crate) fn in_cluster(
        env: impl Fn(&str) -> Option<String>,
        account: &std::path::Path,
    ) -> Result<Access, Error> {
        let (Some(host), Some(port)) = (
            env("KUBERNETES_SERVICE_HOST").filter(|h| !h.is_empty()),
            env("KUBERNETES_SERVICE_PORT").filter(|p| !p.is_empty()),
        ) else {
            return Err(api_failed(
                "KUBERNETES_SERVICE_HOST and KUBERNETES_SERVICE_PORT are not set: this is not \
                 a pod (outside one, run `kubectl proxy` and pass --kube-api \
                 http://127.0.0.1:8001)",
            ));
        };
        let port: u16 = port
            .parse()
            .map_err(|_| api_failed(format!("KUBERNETES_SERVICE_PORT is {port:?}, not a port")))?;
        let host = match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
            _ => host,
        };
        let namespace = std::fs::read_to_string(account.join("namespace"))
            .map_err(|e| {
                api_failed(format!(
                    "the service account is not mounted ({}: {e})",
                    account.join("namespace").display()
                ))
            })?
            .trim()
            .to_string();
        Ok(Access {
            api: format!("https://{host}:{port}"),
            token_file: Some(account.join("token")),
            ca_file: Some(account.join("ca.crt")),
            namespace,
        })
    }

    /// [`in_cluster`](Self::in_cluster) with the process's environment and
    /// the usual place of the service account.
    pub(crate) fn from_pod() -> Result<Access, Error> {
        Access::in_cluster(
            |name| std::env::var(name).ok(),
            std::path::Path::new(ACCOUNT),
        )
    }
}

/// What the picker reads of an `InferencePool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pool {
    /// The labels a pod of the pool has, sorted by name.
    pub(crate) selector: Vec<(String, String)>,
    /// The ports of each pod that serve the model.
    pub(crate) ports: Vec<u16>,
    /// Its `metadata.uid`, which every picker of the pool reads the same.
    pub(crate) uid: Option<String>,
}

impl Pool {
    /// Reads the pool from the API's object.
    ///
    /// # Errors
    ///
    /// `GIONG-E4420` for a pool that selects no pods or names no port.
    pub(crate) fn read(object: &Value) -> Result<Pool, Error> {
        let labels = object
            .pointer("/spec/selector/matchLabels")
            .and_then(Value::as_object)
            .ok_or_else(|| pool_unreadable("the pool has no spec.selector.matchLabels"))?;
        let mut selector = Vec::new();
        for (name, value) in labels.iter() {
            let value = value.as_str().ok_or_else(|| {
                pool_unreadable(format!("the pool's label {name:?} is not a string"))
            })?;
            selector.push((name.to_string(), value.to_string()));
        }
        if selector.is_empty() {
            return Err(pool_unreadable(
                "the pool's spec.selector.matchLabels is empty: it would select every pod of \
                 the namespace",
            ));
        }
        selector.sort();
        let mut ports = Vec::new();
        for port in object
            .pointer("/spec/targetPorts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let number = port
                .get("number")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n != 0)
                .ok_or_else(|| {
                    pool_unreadable("an entry of the pool's spec.targetPorts has no port number")
                })?;
            if !ports.contains(&number) {
                ports.push(number);
            }
        }
        if ports.is_empty() {
            return Err(pool_unreadable("the pool has no spec.targetPorts"));
        }
        let uid = object
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
            .map(str::to_owned);
        Ok(Pool {
            selector,
            ports,
            uid,
        })
    }

    /// The pool's selector as the `labelSelector` of a query.
    pub(crate) fn query(&self) -> String {
        let mut out = String::new();
        for (n, (name, value)) in self.selector.iter().enumerate() {
            if n > 0 {
                out.push_str("%2C");
            }
            escape(&mut out, name);
            out.push_str("%3D");
            escape(&mut out, value);
        }
        out
    }
}

/// `text` as part of a query: everything but letters, digits and `-._~`
/// percent-encoded.
fn escape(out: &mut String, text: &str) {
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(
                char::from_digit(u32::from(b >> 4), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(b & 15), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
        }
    }
}

/// A pod's name, and its address when it takes requests: it has one, it
/// is `Ready`, and it is not being deleted.
pub(crate) fn pod(object: &Value) -> Option<(String, Option<String>)> {
    let name = object.pointer("/metadata/name")?.as_str()?.to_string();
    let ready = object
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some("Ready")
                    && c.get("status").and_then(Value::as_str) == Some("True")
            })
        });
    let leaving = object
        .pointer("/metadata/deletionTimestamp")
        .is_some_and(|t| !t.is_null());
    let ip = object
        .pointer("/status/podIP")
        .and_then(Value::as_str)
        // It goes into a header: only what is an address.
        .and_then(|ip| ip.parse::<IpAddr>().ok())
        .filter(|_| ready && !leaving)
        .map(|ip| ip.to_string());
    Some((name, ip))
}

fn version(object: &Value) -> Option<&str> {
    object.pointer("/metadata/resourceVersion")?.as_str()
}

/// What a line of a watch says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A pod is new or changed.
    Pod(String, Option<String>),
    /// A pod is gone.
    Gone(String),
    /// Nothing changed; the watch only says how far it is.
    Bookmark,
    /// The version the watch started from is too old: list again.
    Expired,
}

/// Reads a line of a watch: the event, and the version to go on from.
///
/// # Errors
///
/// `GIONG-E4421` for a line that is not an event of the API.
pub(crate) fn event(line: &[u8]) -> Result<(Event, Option<String>), Error> {
    let text = std::str::from_utf8(line)
        .map_err(|_| api_failed("a line of the pods' watch is not UTF-8"))?;
    let value = giong_json::parse(text)
        .map_err(|e| api_failed(format!("a line of the pods' watch is not JSON: {e}")))?;
    let object = value
        .get("object")
        .ok_or_else(|| api_failed("a line of the pods' watch has no object"))?;
    let at = version(object).map(str::to_string);
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    let event = match kind {
        "ADDED" | "MODIFIED" | "DELETED" => {
            let (name, ip) =
                pod(object).ok_or_else(|| api_failed("a pod of the pods' watch has no name"))?;
            if kind == "DELETED" {
                Event::Gone(name)
            } else {
                Event::Pod(name, ip)
            }
        }
        "BOOKMARK" => Event::Bookmark,
        "ERROR" => {
            // A Status object; 410 Gone is the version being too old.
            if object.get("code").and_then(Value::as_u64) == Some(410) {
                Event::Expired
            } else {
                let message = object.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(api_failed(format!("the pods' watch failed: {message}")));
            }
        }
        other => {
            return Err(api_failed(format!(
                "the pods' watch sent an event of type {other:?}"
            )))
        }
    };
    Ok((event, at))
}

/// What a line of the pool's watch says of the pool the picker goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolEvent {
    /// It is still that pool.
    Known,
    /// Its selector, ports or identity changed, it can no longer be read
    /// as a pool, or it was deleted: the pool is read anew.
    Changed,
    /// The version the watch started from is too old for the API (410):
    /// the pool is read anew, and its next watch starts from no version.
    Expired,
}

/// Reads a line of the pool's watch against `known`, the pool the picker
/// goes by.
///
/// # Errors
///
/// `GIONG-E4421` for a line that is not an event of the API.
pub(crate) fn pool_event(line: &[u8], known: &Pool) -> Result<PoolEvent, Error> {
    let text = std::str::from_utf8(line)
        .map_err(|_| api_failed("a line of the pool's watch is not UTF-8"))?;
    let value = giong_json::parse(text)
        .map_err(|e| api_failed(format!("a line of the pool's watch is not JSON: {e}")))?;
    let object = value
        .get("object")
        .ok_or_else(|| api_failed("a line of the pool's watch has no object"))?;
    match value.get("type").and_then(Value::as_str).unwrap_or("") {
        // Its status changes far more often than what the picker reads.
        "ADDED" | "MODIFIED" => {
            if Pool::read(object).is_ok_and(|now| now == *known) {
                Ok(PoolEvent::Known)
            } else {
                Ok(PoolEvent::Changed)
            }
        }
        "DELETED" => Ok(PoolEvent::Changed),
        "BOOKMARK" => Ok(PoolEvent::Known),
        "ERROR" => {
            if object.get("code").and_then(Value::as_u64) == Some(410) {
                Ok(PoolEvent::Expired)
            } else {
                let message = object.get("message").and_then(Value::as_str).unwrap_or("");
                Err(api_failed(format!("the pool's watch failed: {message}")))
            }
        }
        other => Err(api_failed(format!(
            "the pool's watch sent an event of type {other:?}"
        ))),
    }
}

/// The first of two futures to end; the other is dropped where it stands.
async fn first<T>(a: impl Future<Output = T>, b: impl Future<Output = T>) -> T {
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    std::future::poll_fn(|cx| match a.as_mut().poll(cx) {
        Poll::Ready(out) => Poll::Ready(out),
        Poll::Pending => b.as_mut().poll(cx),
    })
    .await
}

/// The pool as it was read last, and its pods.
#[derive(Default)]
struct Seen {
    pool: Option<Pool>,
    /// The pool's own version when it was read, where its watch starts.
    pool_version: Option<String>,
    /// The version of the pool the API called too old to watch from. While
    /// the pool still has it, its watch starts from no version.
    pool_expired: Option<String>,
    /// Whether the API refused the pool's watch last time, which is said
    /// once.
    pool_unwatched: bool,
    /// Each pod's address when it takes requests, by the pod's name.
    pods: BTreeMap<String, Option<String>>,
    /// The version the next watch starts from; `None` for a new list.
    version: Option<String>,
    /// The endpoints given to the picker last.
    endpoints: Option<Vec<(String, u16)>>,
}

impl Seen {
    /// Gives the picker the endpoints of the ready pods, when they changed:
    /// each pod, in the order of the names, at each of the pool's ports.
    fn publish(&mut self, to: &Pods) {
        let ports = self.pool.as_ref().map_or(&[][..], |p| &p.ports);
        let endpoints: Vec<(String, u16)> = self
            .pods
            .values()
            .flatten()
            .flat_map(|ip| ports.iter().map(move |port| (ip.clone(), *port)))
            .collect();
        if self.endpoints.as_ref() != Some(&endpoints) {
            to.set(&endpoints);
            self.endpoints = Some(endpoints);
        }
    }
}

/// The client.
pub(crate) struct Kube {
    client: Client,
    access: Access,
    /// The least time from the start of a round to the start of the next
    /// ([`follow`](Self::follow)).
    pace: Duration,
}

impl Kube {
    /// A client for the API at `access`.
    ///
    /// # Errors
    ///
    /// `GIONG-E4421` when the certificate authority cannot be read or is
    /// not one.
    pub(crate) fn new(access: Access) -> Result<Kube, Error> {
        let mut builder = Client::builder()
            .timeout(TIMEOUT)
            .redirects(0)
            .user_agent(concat!("giong-gateway/", env!("CARGO_PKG_VERSION")));
        if let Some(file) = &access.ca_file {
            let pem = std::fs::read(file).map_err(|e| {
                api_failed(format!(
                    "the cluster's certificate authority cannot be read ({}: {e})",
                    file.display()
                ))
            })?;
            let connector = TlsConnector::with_root_pem(&pem).map_err(|e| {
                api_failed(format!(
                    "{} holds no certificate authority: {e}",
                    file.display()
                ))
            })?;
            builder = builder.tls(connector);
        }
        Ok(Kube {
            client: builder.build(),
            access,
            pace: RETRY_MIN,
        })
    }

    /// `GET path` with the account's token.
    async fn ask(&self, path: &str) -> Result<giong_http::client::RequestBuilder, Error> {
        let mut request = self
            .client
            .get(&format!("{}{path}", self.access.api))
            .header("accept", "application/json");
        if let Some(file) = &self.access.token_file {
            // A few hundred bytes from memory (the token is a projected
            // volume), read again because it is replaced while the pod
            // runs.
            let token = giong::fs::read(file).await.map_err(|e| {
                api_failed(format!(
                    "the service account's token cannot be read ({}: {e})",
                    file.display()
                ))
            })?;
            let token = String::from_utf8(token)
                .map_err(|_| api_failed("the service account's token is not text"))?;
            request = request.header("authorization", format!("Bearer {}", token.trim()));
        }
        Ok(request)
    }

    /// Why the API answered `status` to a read of `what`.
    fn refused(&self, what: &str, status: u16, body: &[u8]) -> Error {
        // The API's Status object says why in `message`.
        let message = std::str::from_utf8(body)
            .ok()
            .and_then(|text| giong_json::parse(text).ok())
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let detail = format!("the Kubernetes API answered {status} for {what}: {message}");
        match status {
            // Not there, or not this account's to read.
            403 | 404 => pool_unreadable(detail),
            _ => api_failed(detail),
        }
    }

    async fn get(&self, what: &str, path: &str) -> Result<Value, Error> {
        let response = self
            .ask(path)
            .await?
            .send()
            .await
            .map_err(|e| api_failed(format!("{what} could not be read: {e}")))?;
        if !response.is_success() {
            return Err(self.refused(what, response.status(), response.body()));
        }
        let text = response
            .text()
            .map_err(|_| api_failed(format!("the API's answer for {what} is not UTF-8")))?;
        giong_json::parse(text)
            .map_err(|e| api_failed(format!("the API's answer for {what} is not JSON: {e}")))
    }

    fn pods_path(&self, pool: &Pool) -> String {
        format!(
            "/api/v1/namespaces/{}/pods?labelSelector={}",
            self.access.namespace,
            pool.query()
        )
    }

    /// Lists the pool's pods anew.
    async fn list(&self, seen: &mut Seen) -> Result<(), Error> {
        let Some(pool) = &seen.pool else {
            return Ok(());
        };
        let what = format!("the pods of namespace {:?}", self.access.namespace);
        let mut pods = BTreeMap::new();
        let mut next = String::new();
        let at = loop {
            let mut path = format!("{}&limit={PAGE}", self.pods_path(pool));
            if !next.is_empty() {
                path.push_str("&continue=");
                escape(&mut path, &next);
            }
            let page = self.get(&what, &path).await?;
            for item in page
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                if let Some((name, ip)) = pod(item) {
                    pods.insert(name, ip);
                }
            }
            next = page
                .pointer("/metadata/continue")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if next.is_empty() {
                break version(&page).map(str::to_string);
            }
        };
        seen.pods = pods;
        seen.version = Some(
            at.ok_or_else(|| api_failed(format!("the list of {what} has no resourceVersion")))?,
        );
        Ok(())
    }

    /// Follows the pods from the version seen last, until the watch ends
    /// or that version is too old.
    async fn watch(&self, seen: &mut Seen, to: &Pods) -> Result<(), Error> {
        let (Some(pool), Some(from)) = (&seen.pool, &seen.version) else {
            return Ok(());
        };
        let what = format!(
            "the watch of the pods of namespace {:?}",
            self.access.namespace
        );
        let mut path = format!(
            "{}&watch=1&allowWatchBookmarks=true&timeoutSeconds={}&resourceVersion=",
            self.pods_path(pool),
            WATCH.as_secs()
        );
        escape(&mut path, from);
        let mut answer: StreamingResponse = self
            .ask(&path)
            .await?
            .send_streaming()
            .await
            .map_err(|e| api_failed(format!("{what} could not start: {e}")))?;
        if !answer.is_success() {
            let status = answer.status();
            let mut body = Vec::new();
            while let Ok(Some(piece)) = answer.chunk().await {
                body.extend_from_slice(&piece);
                if body.len() > MAX_LINE {
                    break;
                }
            }
            if status == 410 {
                seen.version = None;
                return Ok(());
            }
            return Err(self.refused(&what, status, &body));
        }
        let mut lines = Lines::default();
        while let Some(piece) = answer
            .chunk()
            .await
            .map_err(|e| api_failed(format!("{what} broke off: {e}")))?
        {
            lines.push(&piece)?;
            while let Some(line) = lines.next() {
                let (event, at) = event(&line)?;
                match event {
                    Event::Pod(name, ip) => {
                        seen.pods.insert(name, ip);
                    }
                    Event::Gone(name) => {
                        seen.pods.remove(&name);
                    }
                    Event::Bookmark => {}
                    Event::Expired => {
                        seen.version = None;
                        return Ok(());
                    }
                }
                if at.is_some() {
                    seen.version = at;
                }
                seen.publish(to);
            }
        }
        Ok(())
    }

    fn pools_path(&self) -> String {
        format!(
            "/apis/inference.networking.k8s.io/v1/namespaces/{}/inferencepools",
            self.access.namespace
        )
    }

    /// Follows the pool itself from the version it was read at, or, with
    /// no version, from the pool as it is now, which the API then sends
    /// first. Ends when it is not the pool the picker goes by any more
    /// ([`pool_event`]), and when the API ends the watch; `true` when the
    /// API called `from` too old.
    async fn watch_pool(
        &self,
        name: &str,
        known: &Pool,
        from: Option<&str>,
    ) -> Result<bool, Error> {
        let what = format!(
            "the watch of InferencePool {name:?} of namespace {:?}",
            self.access.namespace
        );
        // A name is a DNS label: nothing in it means anything to a field
        // selector.
        let mut path = format!("{}?fieldSelector=", self.pools_path());
        escape(&mut path, &format!("metadata.name={name}"));
        path.push_str(&format!(
            "&watch=1&allowWatchBookmarks=true&timeoutSeconds={}",
            WATCH.as_secs()
        ));
        if let Some(from) = from {
            path.push_str("&resourceVersion=");
            escape(&mut path, from);
        }
        let mut answer: StreamingResponse = self
            .ask(&path)
            .await?
            .send_streaming()
            .await
            .map_err(|e| api_failed(format!("{what} could not start: {e}")))?;
        if !answer.is_success() {
            let status = answer.status();
            let mut body = Vec::new();
            while let Ok(Some(piece)) = answer.chunk().await {
                body.extend_from_slice(&piece);
                if body.len() > MAX_LINE {
                    break;
                }
            }
            if status == 410 {
                return Ok(true);
            }
            return Err(self.refused(&what, status, &body));
        }
        let mut lines = Lines::default();
        while let Some(piece) = answer
            .chunk()
            .await
            .map_err(|e| api_failed(format!("{what} broke off: {e}")))?
        {
            lines.push(&piece)?;
            while let Some(line) = lines.next() {
                match pool_event(&line, known)? {
                    PoolEvent::Known => {}
                    PoolEvent::Changed => return Ok(false),
                    PoolEvent::Expired => return Ok(true),
                }
            }
        }
        Ok(false)
    }

    /// The first half of a round: the pool, and a new list of its pods
    /// when it is needed. After it the picker has the pods as they are.
    async fn read(&self, name: &str, seen: &mut Seen, to: &Pods) -> Result<(), Error> {
        let what = format!(
            "InferencePool {name:?} of namespace {:?}",
            self.access.namespace
        );
        let mut path = self.pools_path();
        path.push('/');
        escape(&mut path, name);
        let object = self.get(&what, &path).await?;
        let pool = Pool::read(&object)?;
        seen.pool_version = version(&object).map(str::to_string);
        if seen.pool.as_ref() != Some(&pool) {
            // The pool's own identity where the API gives it; its name
            // otherwise, which a pool made anew keeps.
            match &pool.uid {
                Some(uid) => to.agree_by(uid),
                None => to.agree_by(&format!("{}/{name}", self.access.namespace)),
            }
            seen.pool = Some(pool);
            seen.version = None;
        }
        if seen.version.is_none() {
            self.list(seen).await?;
            seen.publish(to);
        }
        Ok(())
    }

    /// The second half: the pods and the pool are followed until either
    /// watch ends.
    async fn watches(&self, name: &str, seen: &mut Seen, to: &Pods) -> Result<(), Error> {
        let pool = match (&seen.pool, &seen.pool_version) {
            (Some(pool), Some(from)) => Some((pool.clone(), from.clone())),
            // An API that gives the pool no version: the pool is read
            // again when the pods' watch ends.
            _ => None,
        };
        let mut unwatched = seen.pool_unwatched;
        // A version the API called too old stays too old until the pool is
        // written: an API server that was restarted keeps events from its
        // own first list on, and a pool older than that would be refused
        // again in every round.
        let unversioned = pool
            .as_ref()
            .is_some_and(|(_, from)| seen.pool_expired.as_ref() == Some(from));
        let mut expired = None;
        let pool = async {
            let Some((known, from)) = &pool else {
                return std::future::pending().await;
            };
            let start = if unversioned {
                None
            } else {
                Some(from.as_str())
            };
            match self.watch_pool(name, known, start).await {
                // An account that may read the pool and not watch it: the
                // pool is read again when the pods' watch ends, as it is
                // between any two watches.
                Err(e) if e.kind() == ErrorKind::PoolUnreadable => {
                    if !unwatched {
                        let _ = writeln!(
                            std::io::stderr(),
                            "giong-gateway epp: the pool is not watched, so a change of it is \
                             seen up to {} seconds late: {e}",
                            WATCH.as_secs()
                        );
                    }
                    unwatched = true;
                    std::future::pending().await
                }
                ended => {
                    if unwatched {
                        let _ = writeln!(
                            std::io::stderr(),
                            "giong-gateway epp: the pool is watched again"
                        );
                    }
                    unwatched = false;
                    ended.map(|too_old| {
                        if too_old {
                            expired = Some(from.clone());
                        }
                    })
                }
            }
        };
        let ended = first(self.watch(seen, to), pool).await;
        seen.pool_unwatched = unwatched;
        if expired.is_some() {
            seen.pool_expired = expired;
        }
        ended
    }

    /// One round: [`read`](Self::read), then [`watches`](Self::watches).
    #[cfg(test)]
    async fn round(&self, name: &str, seen: &mut Seen, to: &Pods) -> Result<(), Error> {
        self.read(name, seen, to).await?;
        self.watches(name, seen, to).await
    }

    /// Keeps `to` at the ready pods of the pool `name`, for as long as it
    /// is polled; `changed` is called each time the pool and its pods were
    /// read and each time they could not be, to pass on whether the pods
    /// are known ([`Pods::synced`]).
    ///
    /// A failure is printed once, on stderr, with its code, and tried
    /// again after a wait that grows from 1 to 30 seconds. A round that
    /// ends without one, as it does when a watch ends or the pool changed,
    /// is followed by the next at once, unless it began less than a second
    /// before: then the next begins when that second is over, so that
    /// nothing the API answers makes the picker ask it without a pause. A
    /// change of the pool within a second of the one before it is so acted
    /// on up to a second late.
    ///
    /// Cancel safe: dropped, it stops following.
    pub(crate) async fn follow(&self, name: &str, to: Arc<Pods>, changed: impl Fn(bool)) {
        let mut seen = Seen::default();
        let mut wait = RETRY_MIN;
        let mut said = None;
        loop {
            let began = Instant::now();
            let round = async {
                self.read(name, &mut seen, &to).await?;
                // Known from here on, not only once the first watch ends:
                // a readiness probe waits for this.
                changed(to.synced());
                self.watches(name, &mut seen, &to).await
            };
            let ended = round.await;
            match ended {
                Ok(()) => {
                    if said.take().is_some() {
                        let _ = writeln!(
                            std::io::stderr(),
                            "giong-gateway epp: the pool's pods are read again"
                        );
                    }
                    wait = RETRY_MIN;
                    let left = self.pace.saturating_sub(began.elapsed());
                    if !left.is_zero() {
                        giong::time::sleep(left).await;
                    }
                }
                Err(e) => {
                    if e.kind() == ErrorKind::PoolUnreadable {
                        // No pool, no pods: what was read is not the
                        // pool's any more.
                        seen = Seen::default();
                        to.clear();
                    }
                    let message = e.to_string();
                    if said.as_ref() != Some(&message) {
                        let _ = writeln!(std::io::stderr(), "{message}");
                        said = Some(message);
                    }
                    changed(to.synced());
                    giong::time::sleep(wait).await;
                    wait = (wait * 2).min(RETRY_MAX);
                }
            }
        }
    }
}

/// The lines of a watch, put together from the pieces they come in.
#[derive(Default)]
pub(crate) struct Lines {
    buf: Vec<u8>,
    /// Where the next line starts in `buf`.
    start: usize,
}

impl Lines {
    /// Adds a piece of the stream.
    ///
    /// # Errors
    ///
    /// `GIONG-E4421` when a line grows past 4 MiB.
    pub(crate) fn push(&mut self, piece: &[u8]) -> Result<(), Error> {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(piece);
        if self.buf.len() > MAX_LINE && !self.buf[..MAX_LINE].contains(&b'\n') {
            return Err(api_failed(format!(
                "a line of the pods' watch is longer than {MAX_LINE} bytes"
            )));
        }
        Ok(())
    }

    /// The next whole line, without its end; empty lines are skipped.
    pub(crate) fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            let rest = &self.buf[self.start..];
            let end = rest.iter().position(|b| *b == b'\n')?;
            let line = rest[..end]
                .strip_suffix(b"\r")
                .unwrap_or(&rest[..end])
                .to_vec();
            self.start += end + 1;
            if !line.is_empty() {
                return Some(line);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn json(text: &str) -> Value {
        giong_json::parse(text).unwrap()
    }

    pub(in crate::epp) const POOL: &str = r#"{
        "apiVersion": "inference.networking.k8s.io/v1", "kind": "InferencePool",
        "metadata": {"name": "qwen", "namespace": "models", "resourceVersion": "7"},
        "spec": {
            "selector": {"matchLabels": {"app": "vllm", "model/name": "qwen 3"}},
            "targetPorts": [{"number": 8000}, {"number": 8001}, {"number": 8000}],
            "endpointPickerRef": {"name": "qwen-epp", "port": {"number": 9002}}
        }
    }"#;

    #[test]
    fn a_pool_gives_its_selector_and_ports() {
        let pool = Pool::read(&json(POOL)).unwrap();
        assert_eq!(pool.ports, [8000, 8001]);
        assert_eq!(pool.query(), "app%3Dvllm%2Cmodel%2Fname%3Dqwen%203");
        assert_eq!(pool.uid, None);
        let made = POOL.replace(r#""name": "qwen","#, r#""name": "qwen", "uid": "1f0e-7","#);
        assert_eq!(
            Pool::read(&json(&made)).unwrap().uid.as_deref(),
            Some("1f0e-7")
        );
        // A pool made anew is another pool.
        assert_ne!(Pool::read(&json(&made)).unwrap(), pool);
        for (broken, says) in [
            (
                r#"{"spec": {"targetPorts": [{"number": 8000}]}}"#,
                "matchLabels",
            ),
            (
                r#"{"spec": {"selector": {"matchLabels": {}}, "targetPorts": [{"number": 1}]}}"#,
                "every pod",
            ),
            (
                r#"{"spec": {"selector": {"matchLabels": {"a": "b"}}}}"#,
                "targetPorts",
            ),
            (
                r#"{"spec": {"selector": {"matchLabels": {"a": "b"}}, "targetPorts": [{"number": 70000}]}}"#,
                "port number",
            ),
            (
                r#"{"spec": {"selector": {"matchLabels": {"a": 1}}, "targetPorts": [{"number": 1}]}}"#,
                "not a string",
            ),
        ] {
            let e = Pool::read(&json(broken)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolUnreadable, "{broken}");
            assert!(e.detail().contains(says), "{e}");
        }
    }

    pub(in crate::epp) fn a_pod(name: &str, ip: &str, ready: &str, more: &str) -> String {
        format!(
            r#"{{"metadata": {{"name": "{name}", "resourceVersion": "12"{more}}},
                "status": {{"podIP": "{ip}", "conditions": [
                    {{"type": "Initialized", "status": "True"}},
                    {{"type": "Ready", "status": "{ready}"}}]}}}}"#
        )
    }

    #[test]
    fn a_pod_takes_requests_when_it_is_ready_has_an_address_and_stays() {
        let read = |text: &str| pod(&json(text));
        assert_eq!(
            read(&a_pod("a", "10.0.0.7", "True", "")),
            Some(("a".into(), Some("10.0.0.7".into())))
        );
        assert_eq!(
            read(&a_pod("a", "fd00::7", "True", "")),
            Some(("a".into(), Some("fd00::7".into())))
        );
        assert_eq!(
            read(&a_pod("a", "10.0.0.7", "False", "")),
            Some(("a".into(), None))
        );
        assert_eq!(
            read(&a_pod(
                "a",
                "10.0.0.7",
                "True",
                r#", "deletionTimestamp": "2026-12-19T00:00:00Z""#
            )),
            Some(("a".into(), None))
        );
        // Not an address: never a header value.
        assert_eq!(
            read(&a_pod("a", "10.0.0.7:1,10.0.0.8", "True", "")),
            Some(("a".into(), None))
        );
        assert_eq!(
            read(r#"{"metadata": {"name": "a"}}"#),
            Some(("a".into(), None))
        );
        assert_eq!(read(r#"{"metadata": {}}"#), None);
    }

    #[test]
    fn the_lines_of_a_watch_are_events() {
        let line = |kind: &str, object: &str| {
            event(format!(r#"{{"type": "{kind}", "object": {object}}}"#).as_bytes())
        };
        let ready = a_pod("a", "10.0.0.7", "True", "");
        assert_eq!(
            line("ADDED", &ready).unwrap(),
            (
                Event::Pod("a".into(), Some("10.0.0.7".into())),
                Some("12".into())
            )
        );
        assert_eq!(
            line("MODIFIED", &a_pod("a", "10.0.0.7", "False", ""))
                .unwrap()
                .0,
            Event::Pod("a".into(), None)
        );
        assert_eq!(line("DELETED", &ready).unwrap().0, Event::Gone("a".into()));
        assert_eq!(
            line("BOOKMARK", r#"{"metadata": {"resourceVersion": "40"}}"#).unwrap(),
            (Event::Bookmark, Some("40".into()))
        );
        assert_eq!(
            line(
                "ERROR",
                r#"{"kind": "Status", "code": 410, "message": "too old"}"#
            )
            .unwrap()
            .0,
            Event::Expired
        );
        for broken in [
            line(
                "ERROR",
                r#"{"kind": "Status", "code": 500, "message": "etcd"}"#,
            ),
            line("RENAMED", &ready),
            line("ADDED", r#"{"metadata": {}}"#),
            event(b"{\"type\": \"ADDED\"}"),
            event(b"not json"),
            event(b"\xff"),
        ] {
            assert_eq!(broken.unwrap_err().kind(), ErrorKind::KubernetesApiFailed);
        }
    }

    #[test]
    fn lines_come_whole_however_the_stream_is_cut() {
        let stream = b"{\"a\":1}\n\r\n{\"b\":2}\r\n{\"c\":3}\n{\"d\"";
        for cut in 1..stream.len() {
            let mut lines = Lines::default();
            let mut got = Vec::new();
            for piece in [&stream[..cut], &stream[cut..]] {
                lines.push(piece).unwrap();
                while let Some(line) = lines.next() {
                    got.push(line);
                }
            }
            assert_eq!(
                got,
                [&b"{\"a\":1}"[..], b"{\"b\":2}", b"{\"c\":3}"],
                "cut at {cut}"
            );
        }
        let mut lines = Lines::default();
        let e = lines.push(&vec![b'x'; MAX_LINE + 1]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed);
    }

    /// A Kubernetes API with one pool and its pods.
    #[derive(Default)]
    pub(in crate::epp) struct Fake {
        /// The pool's object; `None` answers 404.
        pub(in crate::epp) pool: Option<String>,
        /// The pods a list gives, two to a page.
        pub(in crate::epp) pods: Vec<String>,
        /// The lines of each watch of the pods to come, in order; a watch
        /// past the last one stays silent for a moment and ends.
        pub(in crate::epp) watches: std::collections::VecDeque<Vec<String>>,
        /// Whether a watch of the pods past the last one stays silent for
        /// as long as it is read, not for a moment.
        pub(in crate::epp) pods_quiet: bool,
        /// Whether the pool may be read and not watched (403).
        pub(in crate::epp) pool_unwatchable: bool,
        /// A version of the pool this API calls too old to watch from, as
        /// an API server does that started after the pool was written.
        pub(in crate::epp) pool_too_old: Option<String>,
        /// Lines for the watch of the pool that is open: it sends each as
        /// it finds it here, and is silent otherwise.
        pub(in crate::epp) pool_lines: std::collections::VecDeque<String>,
        /// Counts the watches of the pool that were started and the times
        /// the pool was read: a watch takes lines only while the count is
        /// its own. One started before the pool was read again, or before
        /// another watch, is a connection nobody reads, and a line it took
        /// would be lost, where the real API gives a new watch every event
        /// since the version it starts from.
        pub(in crate::epp) pool_watches: u64,
        /// Every request: its target and its `authorization`.
        pub(in crate::epp) asked: Vec<(String, Option<String>)>,
    }

    pub(in crate::epp) fn serve(fake: std::rc::Rc<std::cell::RefCell<Fake>>) -> String {
        use giong_http::{Body, Request, Response, Server};

        let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        giong::spawn(async move {
            Server::new()
                .serve(listener, move |req: Request| {
                    let fake = fake.clone();
                    async move {
                        let target = req.target().to_owned();
                        let mut f = fake.borrow_mut();
                        f.asked.push((
                            target.clone(),
                            req.header_str("authorization").map(str::to_owned),
                        ));
                        if req.path().ends_with("/inferencepools/qwen") {
                            // Whoever reads the pool has left its watches.
                            f.pool_watches += 1;
                            return match &f.pool {
                                Some(pool) => Response::json(pool.clone()),
                                None => Response::new(404)
                                    .header("content-type", "application/json")
                                    .body(
                                        r#"{"kind":"Status","code":404,"message":"inferencepools \"qwen\" not found"}"#,
                                    ),
                            };
                        }
                        let of_pool = req.path().ends_with("/inferencepools");
                        if of_pool {
                            assert!(
                                target.contains("?fieldSelector=metadata.name%3Dqwen&watch=1"),
                                "{target}"
                            );
                        } else {
                            assert_eq!(req.path(), "/api/v1/namespaces/models/pods");
                        }
                        if of_pool && f.pool_unwatchable {
                            return Response::new(403)
                                .header("content-type", "application/json")
                                .body(
                                    r#"{"kind":"Status","code":403,"message":"cannot watch resource \"inferencepools\""}"#,
                                );
                        }
                        if of_pool {
                            let from = target.split_once("&resourceVersion=").map(|(_, v)| v);
                            if from.is_some() && from == f.pool_too_old.as_deref() {
                                return Response::new(200)
                                    .header("content-type", "application/json")
                                    .body(format!(
                                        "{}\n",
                                        r#"{"type":"ERROR","object":{"kind":"Status","status":"Failure","reason":"Expired","code":410,"message":"too old resource version"}}"#
                                    ));
                            }
                            // A watch from no version begins with the pool
                            // as it is.
                            let mut first = match (from, &f.pool) {
                                (None, Some(pool)) => Some(format!(
                                    r#"{{"type":"ADDED","object":{}}}"#,
                                    pool.replace('\n', " ")
                                )),
                                _ => None,
                            };
                            let (tx, body) = Body::channel();
                            f.pool_watches += 1;
                            let mine = f.pool_watches;
                            drop(f);
                            giong::spawn(async move {
                                loop {
                                    let line = {
                                        let mut f = fake.borrow_mut();
                                        if f.pool_watches != mine {
                                            return;
                                        }
                                        first.take().or_else(|| f.pool_lines.pop_front())
                                    };
                                    match line {
                                        Some(line) => {
                                            // Cut in two, as a network may.
                                            let (a, b) = line.split_at(line.len() / 2);
                                            if tx.send(a.to_owned()).await.is_err()
                                                || tx.send(format!("{b}\n")).await.is_err()
                                            {
                                                return;
                                            }
                                        }
                                        None => giong::time::sleep(Duration::from_millis(2)).await,
                                    }
                                }
                            });
                            return Response::new(200)
                                .header("content-type", "application/json")
                                .body(body);
                        }
                        if target.contains("watch=1") {
                            let lines = f.watches.pop_front();
                            let silent = Duration::from_millis(if f.pods_quiet { 60_000 } else { 20 });
                            let (tx, body) = Body::channel();
                            giong::spawn(async move {
                                match lines {
                                    Some(lines) => {
                                        for line in lines {
                                            // Cut in two, as a network may.
                                            let (a, b) = line.split_at(line.len() / 2);
                                            let _ = tx.send(a.to_owned()).await;
                                            let _ = tx.send(format!("{b}\n")).await;
                                        }
                                    }
                                    None => giong::time::sleep(silent).await,
                                }
                            });
                            return Response::new(200)
                                .header("content-type", "application/json")
                                .body(body);
                        }
                        let from = if target.contains("continue=page2") { 2 } else { 0 };
                        let page: Vec<&str> =
                            f.pods.iter().skip(from).take(2).map(String::as_str).collect();
                        let more = if f.pods.len() > from + 2 { "page2" } else { "" };
                        Response::json(format!(
                            r#"{{"kind":"PodList","metadata":{{"resourceVersion":"100","continue":"{more}"}},"items":[{}]}}"#,
                            page.join(",")
                        ))
                    }
                })
                .await;
        });
        url
    }

    /// Waits until the picker's pods are `expected`.
    async fn pods_are(pods: &Pods, expected: &[&str]) {
        let started = std::time::Instant::now();
        loop {
            let now: Vec<String> = pods.loads().into_iter().map(|(a, _)| a).collect();
            if now == expected {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the pods stayed {now:?}, not {expected:?}"
            );
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn the_pools_pods_are_listed_then_followed() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = std::env::temp_dir().join(format!("giong-epp-follow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token"), "tok\n").unwrap();
        let token_file = dir.join("token");
        giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let event = |kind: &str, object: &str| {
                    format!(r#"{{"type":"{kind}","object":{}}}"#, object.replace('\n', " "))
                };
                let fake = Rc::new(RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![
                        a_pod("a", "10.0.0.1", "True", ""),
                        a_pod("b", "10.0.0.2", "False", ""),
                        a_pod("c", "10.0.0.3", "True", ""),
                    ],
                    watches: [vec![
                        event("MODIFIED", &a_pod("b", "10.0.0.2", "True", "")),
                        event("DELETED", &a_pod("a", "10.0.0.1", "True", "")),
                        event("BOOKMARK", r#"{"metadata":{"resourceVersion":"140"}}"#),
                    ]]
                    .into(),
                    ..Default::default()
                }));
                let mut kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: Some(token_file),
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                // This API ends a watch of the pods after a moment.
                kube.pace = Duration::from_millis(10);
                let pods = Pods::new(None, Duration::from_millis(50));
                let known = Rc::new(std::cell::Cell::new(None));
                {
                    let (pods, known) = (pods.clone(), known.clone());
                    giong::spawn(async move {
                        kube.follow("qwen", pods, |synced| known.set(Some(synced))).await;
                    });
                }

                // The list, both pages, at both ports; then the watch's
                // changes: b is ready, a is gone.
                pods_are(
                    &pods,
                    &["10.0.0.2:8000", "10.0.0.2:8001", "10.0.0.3:8000", "10.0.0.3:8001"],
                )
                .await;
                // The two watches start side by side, in either order, and
                // the pods' may have ended before the pool's was asked for:
                // the next round asks again.
                let of_pool = |a: &&(String, Option<String>)| a.0.contains("/inferencepools?");
                while !fake.borrow().asked.iter().any(|a| of_pool(&a)) {
                    giong::time::sleep(Duration::from_millis(2)).await;
                }
                {
                    let f = fake.borrow();
                    let (pool, list, next) = (&f.asked[0], &f.asked[1], &f.asked[2]);
                    let watch = f.asked[3..].iter().find(|a| !of_pool(a)).unwrap();
                    let pool_watch = f.asked[3..].iter().find(of_pool).unwrap();
                    assert_eq!(
                        pool_watch.0,
                        "/apis/inference.networking.k8s.io/v1/namespaces/models/inferencepools\
                         ?fieldSelector=metadata.name%3Dqwen&watch=1&allowWatchBookmarks=true\
                         &timeoutSeconds=50&resourceVersion=7"
                    );
                    assert_eq!(
                        pool.0,
                        "/apis/inference.networking.k8s.io/v1/namespaces/models/inferencepools/qwen"
                    );
                    assert!(f.asked.iter().all(|a| a.1.as_deref() == Some("Bearer tok")));
                    assert_eq!(
                        list.0,
                        "/api/v1/namespaces/models/pods?labelSelector=app%3Dvllm%2Cmodel%2Fname%3Dqwen%203&limit=200"
                    );
                    assert!(next.0.ends_with("&continue=page2"), "{}", next.0);
                    assert!(
                        watch.0.contains("&watch=1&allowWatchBookmarks=true&timeoutSeconds=50")
                            && watch.0.ends_with("&resourceVersion=100"),
                        "{}",
                        watch.0
                    );
                }

                // The watches after it go on from the bookmark's version.
                // One says that version is too old: the pods are listed
                // again.
                {
                    let mut f = fake.borrow_mut();
                    f.pods = vec![a_pod("d", "10.0.0.4", "True", "")];
                    f.watches
                        .push_back(vec![event("ERROR", r#"{"kind":"Status","code":410}"#)]);
                }
                pods_are(&pods, &["10.0.0.4:8000", "10.0.0.4:8001"]).await;
                assert!(fake
                    .borrow()
                    .asked
                    .iter()
                    .any(|a| a.0.ends_with("&resourceVersion=140")));
                assert_eq!(known.get(), Some(true));

                // The pool is gone: no pods, and the picker says the pool
                // cannot be read.
                fake.borrow_mut().pool = None;
                pods_are(&pods, &[]).await;
                assert!(!pods.synced());
                assert_eq!(known.get(), Some(false));

                // And back, with one port.
                fake.borrow_mut().pool = Some(POOL.replace(r#", {"number": 8001}"#, ""));
                pods_are(&pods, &["10.0.0.4:8000"]).await;
                assert!(pods.synced());
            })
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_lines_of_the_pools_watch_say_whether_it_is_still_the_pool() {
        let known = Pool::read(&json(POOL)).unwrap();
        let line = |kind: &str, object: &str| {
            pool_event(
                format!(r#"{{"type": "{kind}", "object": {object}}}"#).as_bytes(),
                &known,
            )
        };
        // Its status, its version, a label of its own: still the pool.
        let touched = POOL
            .replace(
                r#""resourceVersion": "7""#,
                r#""resourceVersion": "9", "labels": {"a": "b"}"#,
            )
            .replace(
                r#""spec":"#,
                r#""status": {"parents": [{"conditions": []}]}, "spec":"#,
            );
        assert_ne!(touched, POOL);
        assert_eq!(line("MODIFIED", &touched).unwrap(), PoolEvent::Known);
        assert_eq!(line("ADDED", POOL).unwrap(), PoolEvent::Known);
        assert_eq!(
            line("BOOKMARK", r#"{"metadata": {"resourceVersion": "40"}}"#).unwrap(),
            PoolEvent::Known
        );
        // Another port, another selector, another pool of the name, no
        // pool at all: read it anew.
        for changed in [
            POOL.replace(r#", {"number": 8001}"#, ""),
            POOL.replace(r#""app": "vllm""#, r#""app": "sglang""#),
            POOL.replace(r#""name": "qwen","#, r#""name": "qwen", "uid": "1f0e-7","#),
            r#"{"metadata": {"name": "qwen"}, "spec": {}}"#.to_string(),
        ] {
            assert_eq!(
                line("MODIFIED", &changed).unwrap(),
                PoolEvent::Changed,
                "{changed}"
            );
        }
        assert_eq!(line("DELETED", POOL).unwrap(), PoolEvent::Changed);
        // The version the watch started from is too old.
        assert_eq!(
            line("ERROR", r#"{"kind": "Status", "code": 410}"#).unwrap(),
            PoolEvent::Expired
        );
        for (kind, object) in [
            (
                "ERROR",
                r#"{"kind": "Status", "code": 500, "message": "etcd is away"}"#,
            ),
            ("RENAMED", POOL),
        ] {
            let e = line(kind, object).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed, "{kind}");
        }
        for broken in [&b"\xff"[..], b"{", br#"{"type": "MODIFIED"}"#] {
            let e = pool_event(broken, &known).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed);
        }
    }

    #[test]
    fn a_change_of_the_pool_is_seen_while_both_watches_are_silent() {
        use std::cell::RefCell;
        use std::rc::Rc;

        giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let event = |kind: &str, object: &str| {
                    format!(
                        r#"{{"type":"{kind}","object":{}}}"#,
                        object.replace('\n', " ")
                    )
                };
                let fake = Rc::new(RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![a_pod("a", "10.0.0.1", "True", "")],
                    pods_quiet: true,
                    ..Default::default()
                }));
                let mut kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                kube.pace = Duration::from_millis(10);
                let pods = Pods::new(None, Duration::from_millis(50));
                let known = Rc::new(std::cell::Cell::new(None));
                {
                    let (pods, known) = (pods.clone(), known.clone());
                    giong::spawn(async move {
                        kube.follow("qwen", pods, |synced| known.set(Some(synced)))
                            .await;
                    });
                }
                pods_are(&pods, &["10.0.0.1:8000", "10.0.0.1:8001"]).await;
                // Said as soon as the pods are read: no watch has ended.
                assert_eq!(known.get(), Some(true));
                let asked = |fake: &Rc<RefCell<Fake>>| fake.borrow().asked.len();
                // The pool, the list, the two watches.
                while asked(&fake) < 4 {
                    giong::time::sleep(Duration::from_millis(2)).await;
                }

                // The pool's status changes: nothing is read again.
                let status = POOL.replace(r#""spec":"#, r#""status": {"parents": []}, "spec":"#);
                fake.borrow_mut()
                    .pool_lines
                    .push_back(event("MODIFIED", &status));
                giong::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(asked(&fake), 4);

                // One port less: the pool is read anew at once, and its
                // pods with it.
                let one_port = POOL.replace(r#", {"number": 8001}"#, "");
                {
                    let mut f = fake.borrow_mut();
                    f.pool = Some(one_port.clone());
                    f.pool_lines.push_back(event("MODIFIED", &one_port));
                }
                pods_are(&pods, &["10.0.0.1:8000"]).await;

                // Deleted: no pods, and the picker says so.
                {
                    let mut f = fake.borrow_mut();
                    f.pool = None;
                    f.pool_lines.push_back(event("DELETED", &one_port));
                }
                pods_are(&pods, &[]).await;
                assert!(!pods.synced());
                assert_eq!(known.get(), Some(false));
            })
            .unwrap();
    }

    #[test]
    fn a_pool_that_may_not_be_watched_is_read_between_the_pods_watches() {
        use std::cell::RefCell;
        use std::rc::Rc;

        giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let fake = Rc::new(RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![a_pod("a", "10.0.0.1", "True", "")],
                    pool_unwatchable: true,
                    ..Default::default()
                }));
                let mut kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                kube.pace = Duration::from_millis(10);
                let pods = Pods::new(None, Duration::from_millis(50));
                let known = Rc::new(RefCell::new(Vec::new()));
                {
                    let (pods, known) = (pods.clone(), known.clone());
                    giong::spawn(async move {
                        kube.follow("qwen", pods, |synced| known.borrow_mut().push(synced))
                            .await;
                    });
                }
                pods_are(&pods, &["10.0.0.1:8000", "10.0.0.1:8001"]).await;
                // A few rounds, each with a watch of the pool refused.
                let refused = |fake: &Rc<RefCell<Fake>>| {
                    let f = fake.borrow();
                    f.asked
                        .iter()
                        .filter(|a| a.0.contains("/inferencepools?"))
                        .count()
                };
                while refused(&fake) < 3 {
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                // The pods stayed known all along.
                assert!(pods.synced());
                assert!(known.borrow().iter().all(|synced| *synced), "{known:?}");
                // A change of the pool is seen when the pods' watch ends.
                fake.borrow_mut().pool = Some(POOL.replace(r#", {"number": 8001}"#, ""));
                pods_are(&pods, &["10.0.0.1:8000"]).await;
            })
            .unwrap();
    }

    /// The requests for the pool itself, and those for a watch of it.
    fn pool_asks(fake: &std::rc::Rc<std::cell::RefCell<Fake>>) -> (usize, Vec<String>) {
        let f = fake.borrow();
        let reads = f
            .asked
            .iter()
            .filter(|a| a.0.ends_with("/inferencepools/qwen"))
            .count();
        let watches = f
            .asked
            .iter()
            .filter(|a| a.0.contains("/inferencepools?"))
            .map(|a| a.0.clone())
            .collect();
        (reads, watches)
    }

    #[test]
    fn a_pool_older_than_the_apis_start_is_watched_from_no_version() {
        use std::cell::RefCell;
        use std::rc::Rc;

        giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let event = |kind: &str, object: &str| {
                    format!(
                        r#"{{"type":"{kind}","object":{}}}"#,
                        object.replace('\n', " ")
                    )
                };
                // An API server that was started after the pool was written
                // keeps no events as old as the pool's own version.
                let fake = Rc::new(RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![a_pod("a", "10.0.0.1", "True", "")],
                    pods_quiet: true,
                    pool_too_old: Some("7".to_string()),
                    ..Default::default()
                }));
                let kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                let pods = Pods::new(None, Duration::from_millis(50));
                {
                    let pods = pods.clone();
                    giong::spawn(async move {
                        kube.follow("qwen", pods, |_| {}).await;
                    });
                }
                pods_are(&pods, &["10.0.0.1:8000", "10.0.0.1:8001"]).await;

                // The first round's watch is refused as too old, the
                // second's starts from no version, and that is all: seven
                // requests (the pool, the list and two watches, then the
                // pool and two watches), however long it is left alone.
                let started = Instant::now();
                while pool_asks(&fake).1.len() < 2 {
                    assert!(started.elapsed() < Duration::from_secs(20));
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                giong::time::sleep(Duration::from_millis(2500)).await;
                let (reads, watches) = pool_asks(&fake);
                assert_eq!(reads, 2);
                assert_eq!(watches.len(), 2, "{watches:?}");
                assert!(watches[0].ends_with("&timeoutSeconds=50&resourceVersion=7"));
                assert!(watches[1].ends_with("&timeoutSeconds=50"), "{}", watches[1]);
                assert_eq!(fake.borrow().asked.len(), 7, "{:?}", fake.borrow().asked);
                assert!(pods.synced());

                // That watch is the pool's all the same: its status changes
                // and nothing is read, a port goes and the pool is read
                // anew.
                let status = POOL.replace(r#""spec":"#, r#""status": {"parents": []}, "spec":"#);
                fake.borrow_mut()
                    .pool_lines
                    .push_back(event("MODIFIED", &status));
                giong::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(fake.borrow().asked.len(), 7);
                let one_port = POOL
                    .replace(r#", {"number": 8001}"#, "")
                    .replace(r#""resourceVersion": "7""#, r#""resourceVersion": "9""#);
                assert!(one_port.contains(r#""resourceVersion": "9""#));
                {
                    let mut f = fake.borrow_mut();
                    f.pool = Some(one_port.clone());
                    f.pool_lines.push_back(event("MODIFIED", &one_port));
                }
                pods_are(&pods, &["10.0.0.1:8000"]).await;

                // The pool has a version the API knows again: its watch
                // starts from it.
                let started = Instant::now();
                while pool_asks(&fake).1.len() < 3 {
                    assert!(started.elapsed() < Duration::from_secs(20));
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                let (_, watches) = pool_asks(&fake);
                assert!(watches[2].ends_with("&resourceVersion=9"), "{}", watches[2]);
            })
            .unwrap();
    }

    #[test]
    fn watches_that_end_at_once_are_not_asked_for_without_a_pause() {
        use std::cell::RefCell;
        use std::rc::Rc;

        giong::Builder::new()
            .workers(1)
            .block_on(async move {
                // This API ends each watch of the pods after 20 ms, with no
                // failure: a round every 20 ms, were the next not held back.
                let fake = Rc::new(RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![a_pod("a", "10.0.0.1", "True", "")],
                    ..Default::default()
                }));
                let kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                assert_eq!(kube.pace, Duration::from_secs(1));
                let pods = Pods::new(None, Duration::from_millis(50));
                {
                    let pods = pods.clone();
                    giong::spawn(async move {
                        kube.follow("qwen", pods, |_| {}).await;
                    });
                }
                pods_are(&pods, &["10.0.0.1:8000", "10.0.0.1:8001"]).await;
                let started = Instant::now();
                giong::time::sleep(Duration::from_millis(2500)).await;
                // A round a second: the first, and one for each second
                // since (a slow machine sleeps longer than it asked to).
                let rounds = pool_asks(&fake).0;
                let most = 2 + started.elapsed().as_secs() as usize;
                assert!(
                    (2..=most).contains(&rounds),
                    "{rounds} rounds, at most {most}"
                );
                // A change is still seen, a round later.
                fake.borrow_mut().pods = vec![a_pod("b", "10.0.0.2", "True", "")];
                fake.borrow_mut().watches.push_back(vec![
                    r#"{"type":"ERROR","object":{"kind":"Status","code":410}}"#.to_string(),
                ]);
                pods_are(&pods, &["10.0.0.2:8000", "10.0.0.2:8001"]).await;
            })
            .unwrap();
    }

    #[test]
    fn an_api_that_stops_answering_leaves_the_pods_read_last() {
        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let fake = std::rc::Rc::new(std::cell::RefCell::new(Fake {
                    pool: Some(POOL.to_string()),
                    pods: vec![a_pod("a", "10.0.0.1", "True", "")],
                    ..Default::default()
                }));
                // The pool reads, the pods' list answers what is not JSON.
                let kube = Kube::new(Access {
                    api: serve(fake.clone()),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                let pods = Pods::new(None, Duration::from_millis(50));
                let mut seen = Seen::default();
                kube.round("qwen", &mut seen, &pods).await.unwrap();
                pods_are(&pods, &["10.0.0.1:8000", "10.0.0.1:8001"]).await;

                let gone = Kube::new(Access {
                    // A port nothing listens on.
                    api: "http://127.0.0.1:1".into(),
                    token_file: None,
                    ca_file: None,
                    namespace: "models".into(),
                })
                .unwrap();
                let e = gone.round("qwen", &mut seen, &pods).await.unwrap_err();
                assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed);
                assert!(pods.synced());
                assert_eq!(pods.loads().len(), 2);
            })
            .unwrap();
    }

    #[test]
    fn outside_a_pod_the_api_is_not_found() {
        let dir = std::env::temp_dir().join(format!("giong-epp-account-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = Access::in_cluster(|_| None, &dir).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::KubernetesApiFailed);
        let env = |name: &str| match name {
            "KUBERNETES_SERVICE_HOST" => Some("fd00::1".to_string()),
            "KUBERNETES_SERVICE_PORT" => Some("443".to_string()),
            _ => None,
        };
        // The variables without the account.
        let e = Access::in_cluster(env, &dir).unwrap_err();
        assert!(e.detail().contains("not mounted"), "{e}");
        std::fs::write(dir.join("namespace"), "models\n").unwrap();
        let access = Access::in_cluster(env, &dir).unwrap();
        assert_eq!(access.api, "https://[fd00::1]:443");
        assert_eq!(access.namespace, "models");
        assert_eq!(access.token_file, Some(dir.join("token")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
