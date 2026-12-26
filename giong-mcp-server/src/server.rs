//! The server: its tools, and one call in a handler's hands.

use std::any::Any;
use std::cell::Cell;
use std::fmt;
use std::future::{poll_fn, Future};
use std::net::IpAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::Poll;

use giong::error::Code;
use giong_json::{json, Map, Value};
use serde::de::DeserializeOwned;

use crate::error::{panic_message, Kind};
use crate::schema::{self, Direction};
use crate::tool::{invalid, Declared};
use crate::{de, log, Error, Output, Tool};

pub(crate) type Local<T> = Pin<Box<dyn Future<Output = T>>>;

/// A handler of any argument type.
type Run<S> = Box<dyn Fn(Call<S>, Map) -> Result<Local<Result<Output, Error>>, de::Error>>;

pub(crate) struct Entry<S> {
    pub(crate) tool: Declared,
    run: Run<S>,
}

/// An MCP server being put together: its name, its tools, who may reach it.
///
/// ```
/// use giong_mcp_server::{App, Call, Error, Mcp, Output, Tool};
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct Add {
///     a: i64,
///     b: i64,
/// }
///
/// async fn add(_: Call<()>, Add { a, b }: Add) -> Result<Output, Error> {
///     match a.checked_add(b) {
///         Some(sum) => Ok(Output::text(sum.to_string())),
///         None => Err(Error::new("too_large", "the sum does not fit in 64 bits")),
///     }
/// }
///
/// fn app() -> App<()> {
///     Mcp::new("calculator", "1.0.0")
///         .tool(Tool::new("add", "Adds two whole numbers").read_only(), add)
///         .build(())
/// }
/// # app();
/// ```
///
/// Everything that can be wrong with a declaration (two tools of one name, a
/// description of an argument that does not exist) panics here with
/// `GIONG-E4500`, at the line that made it: a server that starts is whole.
#[must_use = "an Mcp does nothing until it is built"]
pub struct Mcp<S> {
    name: String,
    version: String,
    instructions: Option<String>,
    tools: Vec<Entry<S>>,
    hosts: Vec<String>,
    origins: Vec<String>,
}

impl<S: 'static> Mcp<S> {
    /// A server that tells clients it is `name`, at `version` (of the
    /// service, not of MCP).
    pub fn new(name: &str, version: &str) -> Self {
        Self {
            name: name.to_owned(),
            version: version.to_owned(),
            instructions: None,
            tools: Vec::new(),
            hosts: Vec::new(),
            origins: Vec::new(),
        }
    }

    /// What a model should know to use the server well: which tool to begin
    /// with, what goes together. Clients may add it to the model's prompt.
    pub fn instructions(mut self, text: &str) -> Self {
        self.instructions = Some(text.to_owned());
        self
    }

    /// Adds a tool, answered by `handler`: an `async fn` of the [`Call`] and
    /// the arguments, as a type that implements serde's `Deserialize`, or
    /// `()` for a tool without arguments.
    ///
    /// The JSON Schema that clients read is made from the argument type: its
    /// fields, their types, which of them must be there (those that are no
    /// `Option` and have no `#[serde(default)]`), and the names of an enum's
    /// variants. What serde does not tell is written by hand
    /// ([`Tool::input_schema`]).
    ///
    /// Arguments are read strictly. One that is missing, of another type or
    /// that the type does not have never reaches the handler: the model is
    /// told which, and what it probably meant (`GIONG-E4501`).
    ///
    /// The future runs on the worker that got the request and is dropped
    /// when the client gives up on the call, as far as the transport tells
    /// (see [`App`]). A panic in it fails the call (`GIONG-E4502`), not the
    /// server.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` when the tool cannot be declared: a second tool of
    /// its name; an argument type without named fields; a name given to
    /// [`Tool::arg`] or [`Tool::arg_header`] that is no argument.
    #[track_caller]
    pub fn tool<A, F, Fut>(mut self, tool: Tool, handler: F) -> Self
    where
        A: DeserializeOwned + 'static,
        F: Fn(Call<S>, A) -> Fut + 'static,
        Fut: Future<Output = Result<Output, Error>> + 'static,
    {
        if self.tools.iter().any(|t| t.tool.name == tool.name) {
            invalid(
                format!("two tools are named {}", tool.name),
                "give each tool a name of its own.",
            );
        }
        let derived = schema::of::<A>(Direction::Input);
        let nothing = derived["type"] == "null";
        let tool = tool.declare(derived);
        let run: Run<S> = Box::new(move |call, args| {
            let args: A = if !nothing {
                de::from_value(&Value::Object(args))?
            } else if let Some(name) = args.keys().next() {
                return Err(de::Error::unknown(name, &[]));
            } else {
                de::from_value(&Value::Null)?
            };
            Ok(Box::pin(handler(call, args)))
        });
        self.tools.push(Entry { tool, run });
        self
    }

    /// Answers requests from this machine that name `host` in their `Host`
    /// header, such as `"mcp.example.com"` behind a proxy on the same
    /// machine. The port does not count.
    ///
    /// By default such a request must name a loopback address: a web page
    /// that makes its own name point at `127.0.0.1` could otherwise talk to
    /// the server through the user's browser (DNS rebinding).
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if `host` is not a host name or address.
    #[track_caller]
    pub fn allow_host(mut self, host: &str) -> Self {
        let name = match host.parse::<IpAddr>() {
            Ok(_) => host,
            Err(_) => crate::http::host_name(host),
        };
        if name.is_empty() || host.contains(['/', '@', ' ', '*']) {
            invalid(
                format!("{host:?} is not a host"),
                "write the name alone, such as \"mcp.example.com\".",
            );
        }
        self.hosts.push(name.to_owned());
        self
    }

    /// Answers requests that web pages of `origin` send, such as
    /// `"https://app.example.com"`.
    ///
    /// By default a request with an `Origin` header is refused, unless both
    /// the page and the client are on this machine. Clients that are no web
    /// pages send none.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` if `origin` is not a scheme and a host.
    #[track_caller]
    pub fn allow_origin(mut self, origin: &str) -> Self {
        let host = origin.split_once("://").map_or("", |(_, host)| host);
        if host.is_empty() || host.contains(['/', '@', ' ', '*']) {
            invalid(
                format!("{origin:?} is not an origin"),
                "write the scheme and the host, such as \"https://app.example.com\", with no path.",
            );
        }
        self.origins.push(origin.to_owned());
        self
    }

    /// The server, with the state its handlers share: a database pool, a
    /// configuration, or `()`.
    ///
    /// Each worker builds its own, so the state needs no locks.
    pub fn build(self, state: S) -> App<S> {
        App(Rc::new(Inner {
            name: self.name,
            version: self.version,
            instructions: self.instructions,
            tools: self.tools,
            hosts: self.hosts,
            origins: self.origins,
            state: Rc::new(state),
        }))
    }
}

/// An MCP server, ready to answer. Cloning it is cheap: every clone is the
/// same server.
///
/// It answers clients of MCP 2026-07-28, and those of 2025-11-25,
/// 2025-06-18 and 2025-03-26, which begin with an `initialize` handshake.
///
/// # Over HTTP
///
/// `App` is a giong-http [`Handler`](giong_http::Handler), so
/// `Server::new().serve(listener, app)` serves it on every path. In a
/// service with routes of its own, give it one of them with
/// [`handle`](Self::handle), behind the service's own login, rate limits and
/// logs.
///
/// A call ends when its client does: over HTTP/2 at once. HTTP/1.1 tells
/// only at the next write, so a call whose client asked for progress ends
/// within some ten seconds, and another one runs to its end.
///
/// # Over stdio
///
/// [`serve_stdio`](Self::serve_stdio) serves the process that started this
/// one, as desktop clients do.
///
/// An answer is at most 4 MiB; past that the client gets an error
/// (`GIONG-E4504`).
pub struct App<S>(pub(crate) Rc<Inner<S>>);

impl<S> Clone for App<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S> fmt::Debug for App<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tools: Vec<&str> = self.0.tools.iter().map(|t| t.tool.name.as_str()).collect();
        f.debug_struct("App")
            .field("name", &self.0.name)
            .field("version", &self.0.version)
            .field("tools", &tools)
            .finish()
    }
}

pub(crate) struct Inner<S> {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<Entry<S>>,
    pub(crate) hosts: Vec<String>,
    pub(crate) origins: Vec<String>,
    state: Rc<S>,
}

/// Who sends a request, as the service itself found out: from a session, an
/// API key, a token it checked.
///
/// Given to [`App::handle_for`], and read by the tool with
/// [`Call::caller`].
#[derive(Clone)]
pub struct Caller {
    id: String,
    data: Option<Rc<dyn Any>>,
}

impl Caller {
    /// A caller with an `id` that is theirs alone, such as a user id.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            data: None,
        }
    }

    /// The same caller, with what else the service knows about them (their
    /// permissions, their account). One value: a second one replaces it.
    pub fn with<T: 'static>(mut self, data: T) -> Self {
        self.data = Some(Rc::new(data));
        self
    }

    /// The caller's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What [`with`](Self::with) was given, if it was a `T`.
    pub fn data<T: 'static>(&self) -> Option<&T> {
        self.data.as_deref()?.downcast_ref()
    }
}

impl fmt::Debug for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `data` may hold a secret.
        f.debug_struct("Caller")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Sends a notification to the client that made a call.
pub(crate) type Notify = Rc<dyn Fn(Value) -> Local<()>>;

/// Where a call came from.
#[derive(Clone, Default)]
pub(crate) struct Origin {
    pub(crate) caller: Option<Caller>,
    pub(crate) notify: Option<Notify>,
}

/// One call of a tool, in its handler's hands.
pub struct Call<S> {
    state: Rc<S>,
    caller: Option<Caller>,
    /// The client's token for this call, and the way to it, when it asked
    /// for progress.
    progress: Option<(Value, Notify)>,
    /// The progress last sent.
    sent: Cell<f64>,
}

impl<S> Call<S> {
    /// The state given to [`Mcp::build`].
    pub fn state(&self) -> &S {
        &self.state
    }

    /// Who calls, if the service said so ([`App::handle_for`]).
    pub fn caller(&self) -> Option<&Caller> {
        self.caller.as_ref()
    }

    /// Tells the client how far the work is: `done` of `total`, in any unit,
    /// and what is happening. Does nothing when the client did not ask, and
    /// once the call has its answer.
    ///
    /// `done` grows with each call; one that does not is not sent. Several
    /// tasks of a handler may tell, by sharing the `Call` in an `Rc`.
    ///
    /// Cancel safe: dropped early, the message may not be sent.
    pub async fn progress(&self, done: f64, total: Option<f64>, message: &str) {
        let Some((token, notify)) = &self.progress else {
            return;
        };
        if !done.is_finite() || done <= self.sent.get() {
            return;
        }
        self.sent.set(done);
        let mut params = json!({ "progressToken": token.clone(), "progress": done });
        if let Some(total) = total.filter(|t| t.is_finite()) {
            params["total"] = total.into();
        }
        if !message.is_empty() {
            params["message"] = message.into();
        }
        let message = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        });
        notify(message).await;
    }
}

impl<S> fmt::Debug for Call<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("caller", &self.caller)
            .finish_non_exhaustive()
    }
}

/// Whether `token` may be a progress token.
pub(crate) fn is_token(token: &Value) -> bool {
    token.is_string() || token.is_number()
}

impl<S: 'static> Inner<S> {
    /// Calls the tool. `Err` is what the model reads.
    pub(crate) async fn run(
        &self,
        entry: &Entry<S>,
        args: Map,
        token: Option<Value>,
        origin: Origin,
    ) -> Result<Output, String> {
        let name = entry.tool.name.as_str();
        let hidden = |code: Code, why: &str| {
            log::failed(code, name, why);
            format!("{code}: {}; the server's log says why", code.summary())
        };
        let call = Call {
            state: self.state.clone(),
            caller: origin.caller,
            progress: token.filter(is_token).zip(origin.notify),
            sent: Cell::new(f64::NEG_INFINITY),
        };
        // The handler may be a closure with code of its own before its
        // future, and an argument's type may panic as well.
        let start = catch_unwind(AssertUnwindSafe(|| (entry.run)(call, args)));
        let result = match start {
            Ok(Ok(future)) => caught(future).await,
            Ok(Err(wrong)) => return Err(format!("{}: {wrong}", Code::McpServerArguments)),
            Err(payload) => Err(payload),
        };
        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(Error(shown @ Kind::Shown { .. }))) => return Err(shown.to_string()),
            Ok(Err(Error(Kind::Hidden(why)))) => return Err(hidden(Code::McpServerFailed, &why)),
            Err(payload) => return Err(hidden(Code::McpServerFailed, &panic_message(&*payload))),
        };
        if let Some(returns) = &entry.tool.returns {
            let wrong = match &output.structured {
                None => Some("it answered without Output::json".to_owned()),
                Some(value) => (returns.check)(value).err().map(|e| e.to_string()),
            };
            if let Some(wrong) = wrong {
                return Err(hidden(Code::McpServerOutput, &wrong));
            }
        }
        Ok(output)
    }
}

/// The value of `future`, or what it panicked with.
async fn caught<T>(mut future: Local<T>) -> Result<T, Box<dyn Any + Send>> {
    poll_fn(move |cx| {
        match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            // Not polled again: this future is done.
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await
}

/// The value of `work`, or of `end` when that comes first.
pub(crate) async fn until<T, E>(
    work: impl Future<Output = T>,
    end: impl Future<Output = E>,
) -> Result<T, E> {
    let (mut work, mut end) = (pin!(work), pin!(end));
    poll_fn(|cx| match work.as_mut().poll(cx) {
        Poll::Ready(value) => Poll::Ready(Ok(value)),
        Poll::Pending => end.as_mut().poll(cx).map(Err),
    })
    .await
}
