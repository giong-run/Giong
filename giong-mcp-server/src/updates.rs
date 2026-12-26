//! News of changed resources, for the clients that listen.

use giong::sync::broadcast::{self, RecvError, Sender};
use giong_json::{json, Map, Value};

use crate::protocol::{Refusal, INVALID_PARAMS};
use crate::server::{until, Inner, Notify};

/// News the slowest listener may be behind. One that is further behind is
/// told that everything it listens for may have changed.
const BEHIND: usize = 1024;
/// Most resources one request listens for.
const MAX_LISTENED: usize = 1024;

const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

/// Tells clients that a resource has changed, so that they read it again.
///
/// Make one for the process, give each worker's server a reference with
/// [`Mcp::updates`](crate::Mcp::updates), and tell it of a change from any
/// thread. Clients of MCP 2026-07-28 hear of it if they listen
/// (`subscriptions/listen`); the older versions would need a session for it.
///
/// ```
/// use giong_mcp_server::{Contents, Mcp, Resource, Updates};
///
/// let updates = Updates::new();
/// let app = Mcp::new("shop", "1.0.0")
///     .resource(Resource::new("shop://catalog", "catalog"), |_| async {
///         Ok(Contents::text("..."))
///     })
///     .updates(&updates)
///     .build(());
/// // Later, wherever the catalog changes:
/// updates.resource("shop://catalog");
/// # drop(app);
/// ```
///
/// Whoever may call the server may listen for any URI it has, whether or not
/// the handler would let them read it; they learn that it changed, not what
/// it holds.
///
/// It reaches the clients of this process only. When several serve the same
/// resources, pass the news between them, with PostgreSQL's `NOTIFY` or
/// Redis' `PUBLISH`.
#[derive(Clone, Debug)]
pub struct Updates(Sender<String>);

impl Updates {
    /// One that nobody listens to yet.
    pub fn new() -> Self {
        Self(broadcast::channel(BEHIND).0)
    }

    /// The resource at `uri` has changed.
    ///
    /// Clients hear of it that listen for this very text: percent-encode a
    /// part of a template the way they do.
    ///
    /// Waits for nobody.
    pub fn resource(&self, uri: &str) {
        // Refused only when nobody listens.
        let _ = self.0.send(uri.to_owned());
    }
}

impl Default for Updates {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: 'static> Inner<S> {
    /// The resources a `subscriptions/listen` will hear about: those it asks
    /// for that this server has. For anything else there is no news, since
    /// it does not change while the process lives.
    pub(crate) fn listens_to(&self, params: &Map) -> Result<Vec<String>, Refusal> {
        let refuse = |why: &str| Err(Refusal::new(200, INVALID_PARAMS, why));
        let Some(wanted) = params.get("notifications").and_then(Value::as_object) else {
            return refuse("subscriptions/listen needs a notifications object");
        };
        let wanted = match wanted.get("resourceSubscriptions") {
            None => return Ok(Vec::new()),
            Some(Value::Array(uris)) => uris,
            Some(_) => return refuse("resourceSubscriptions must be a list of URIs"),
        };
        if wanted.len() > MAX_LISTENED {
            return refuse("resourceSubscriptions: 1024 at most");
        }
        let mut uris: Vec<String> = Vec::new();
        for uri in wanted {
            let Some(uri) = uri.as_str() else {
                return refuse("resourceSubscriptions must be a list of URIs");
            };
            if self.updates.is_some() && self.resource(uri).is_some() {
                uris.push(uri.to_owned());
            }
        }
        uris.sort_unstable();
        uris.dedup();
        Ok(uris)
    }

    /// Tells the client what it will hear, then the news, until the server
    /// shuts down. Ends at once when there will be none: a stream held open
    /// for nothing would cost both sides a connection.
    pub(crate) async fn listen(
        &self,
        id: &Value,
        uris: Vec<String>,
        notify: Option<Notify>,
    ) -> Value {
        let notify = |message| {
            let sent = notify.as_ref().map(|notify| notify(message));
            async move {
                if let Some(sent) = sent {
                    sent.await;
                }
            }
        };
        let meta = || {
            let mut meta = json!({});
            meta[META_SUBSCRIPTION] = id.clone();
            meta
        };
        let message = |method: &str, mut params: Value| {
            params["_meta"] = meta();
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
        };
        // Before the client hears that it listens.
        let news = self.updates.as_ref().filter(|_| !uris.is_empty());
        let news = news.map(|u| u.0.subscribe());
        let mut heard = json!({});
        if !uris.is_empty() {
            heard["resourceSubscriptions"] = json!(uris.clone());
        }
        let acknowledged = message(
            "notifications/subscriptions/acknowledged",
            json!({ "notifications": heard }),
        );
        notify(acknowledged).await;

        if let Some(mut news) = news {
            let changed = |uri: &str| {
                let method = "notifications/resources/updated";
                notify(message(method, json!({ "uri": uri })))
            };
            let tell = async {
                loop {
                    match news.recv().await {
                        Ok(uri) if uris.binary_search(&uri).is_ok() => changed(&uri).await,
                        Ok(_) => {}
                        Err(RecvError::Lagged(_)) => {
                            // What is still held is told of here too.
                            news = news.resubscribe();
                            for uri in &uris {
                                changed(uri).await;
                            }
                        }
                        Err(RecvError::Closed) => return,
                    }
                }
            };
            let _ = until(tell, giong::shutdown_signal()).await;
        }
        json!({ "_meta": meta() })
    }
}
