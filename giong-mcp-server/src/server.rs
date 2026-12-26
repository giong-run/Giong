//! The server: its tools, prompts and resources, and one call in a handler's
//! hands.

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

use crate::ask::{self, Talk, Turn};
use crate::error::{panic_message, Kind, Question};
use crate::protocol::{Era, Refusal, INVALID_PARAMS};
use crate::resource::{self, Pattern};
use crate::schema::{self, Direction};
use crate::tool::{self, invalid};
use crate::{
    de, log, seal, Contents, Error, Messages, Output, Prompt, Resource, Template, Tool, Updates,
};

pub(crate) type Local<T> = Pin<Box<dyn Future<Output = T>>>;

/// A handler of any argument type, which answers with an `O`.
type Handler<S, O> = Box<dyn Fn(Call<S>, &Value) -> Result<Local<Result<O, Error>>, de::Error>>;

pub(crate) struct ToolEntry<S> {
    pub(crate) tool: tool::Declared,
    run: Handler<S, Output>,
}

pub(crate) struct PromptEntry<S> {
    pub(crate) name: String,
    /// Its entry in `prompts/list`.
    pub(crate) listed: Value,
    /// Of its arguments.
    pub(crate) schema: Value,
    run: Handler<S, Messages>,
}

pub(crate) struct ResourceEntry<S> {
    /// Its URI, or the pattern of them as it was written.
    pub(crate) uri: String,
    /// What varies, in a template.
    pub(crate) varies: Option<Varies>,
    pub(crate) declared: resource::Declared,
    run: Handler<S, Contents>,
}

pub(crate) struct Varies {
    pattern: Pattern,
    pub(crate) schema: Value,
}

/// An MCP server being put together: its name, its tools, prompts and
/// resources, who may reach it.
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
    title: Option<String>,
    instructions: Option<String>,
    tools: Vec<ToolEntry<S>>,
    prompts: Vec<PromptEntry<S>>,
    resources: Vec<ResourceEntry<S>>,
    updates: Option<Updates>,
    state_key: Option<[u8; 32]>,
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
            title: None,
            instructions: None,
            tools: Vec::new(),
            prompts: Vec::new(),
            resources: Vec::new(),
            updates: None,
            state_key: None,
            hosts: Vec::new(),
            origins: Vec::new(),
        }
    }

    /// The server's name for people, for clients that show one.
    pub fn title(mut self, title: &str) -> Self {
        self.title = Some(title.to_owned());
        self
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
        let run: Handler<S, Output> = Box::new(move |call, args| {
            let args: A = match nothing {
                true => no_arguments(args)?,
                false => de::from_value(args)?,
            };
            Ok(Box::pin(handler(call, args)))
        });
        self.tools.push(ToolEntry { tool, run });
        self
    }

    /// Adds a prompt, turned into messages by `handler`: an `async fn` of the
    /// [`Call`] and the arguments, or `()` for a prompt without arguments.
    ///
    /// ```
    /// use giong_mcp_server::{Call, Error, Mcp, Messages, Output, Prompt};
    /// use serde::Deserialize;
    ///
    /// #[derive(Deserialize)]
    /// struct Review {
    ///     commit: Option<String>,
    ///     #[serde(default)]
    ///     depth: Depth,
    /// }
    ///
    /// #[derive(Debug, Default, Deserialize)]
    /// #[serde(rename_all = "lowercase")]
    /// enum Depth {
    ///     #[default]
    ///     Quick,
    ///     Thorough,
    /// }
    ///
    /// async fn review(_: Call<()>, args: Review) -> Result<Messages, Error> {
    ///     let commit = args.commit.unwrap_or("HEAD".into());
    ///     let ask = format!("Review {commit}. How deep: {:?}.", args.depth);
    ///     Ok(Messages::user(Output::text(ask)))
    /// }
    ///
    /// let app = Mcp::new("reviews", "1.0.0")
    ///     .prompt(
    ///         Prompt::new("review", "Reviews a change")
    ///             .arg("commit", "The commit to review, the last one if left out"),
    ///         review,
    ///     )
    ///     .build(());
    /// # drop(app);
    /// ```
    ///
    /// People type these arguments, so MCP sends each as a text: the fields
    /// are texts, numbers, booleans, or enums of plain names, whose names
    /// clients can offer (`completion/complete`). As for tools, an argument
    /// that is missing, unknown or cannot be read never reaches the handler.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` when the prompt cannot be declared: a second one of
    /// its name; an argument that is a list or a struct; a name given to
    /// [`Prompt::arg`] that is no argument.
    #[track_caller]
    pub fn prompt<A, F, Fut>(mut self, prompt: Prompt, handler: F) -> Self
    where
        A: DeserializeOwned + 'static,
        F: Fn(Call<S>, A) -> Fut + 'static,
        Fut: Future<Output = Result<Messages, Error>> + 'static,
    {
        if self.prompts.iter().any(|p| p.name == prompt.name) {
            invalid(
                format!("two prompts are named {}", prompt.name),
                "give each prompt a name of its own.",
            );
        }
        let mut schema = schema::of::<A>(Direction::Input);
        let run = of_texts(&schema, handler);
        let listed = prompt.declare(&mut schema);
        self.prompts.push(PromptEntry {
            name: prompt.name,
            listed,
            schema,
            run,
        });
        self
    }

    /// Adds a resource, read by `handler`.
    ///
    /// ```
    /// use giong_mcp_server::{Contents, Mcp, Resource};
    ///
    /// let app = Mcp::new("shop", "1.0.0")
    ///     .resource(
    ///         Resource::new("shop://terms", "terms").mime("text/markdown"),
    ///         |_| async { Ok(Contents::text("# Terms of sale")) },
    ///     )
    ///     .build(());
    /// # drop(app);
    /// ```
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` when there is one at its URI already.
    #[track_caller]
    pub fn resource<F, Fut>(mut self, resource: Resource, handler: F) -> Self
    where
        F: Fn(Call<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Contents, Error>> + 'static,
    {
        self.new_uri(&resource.uri);
        self.resources.push(ResourceEntry {
            uri: resource.uri.clone(),
            varies: None,
            declared: resource.declare(),
            run: Box::new(move |call, _| Ok(Box::pin(handler(call)))),
        });
        self
    }

    /// Adds the resources whose URIs fit a pattern, read by `handler`: an
    /// `async fn` of the [`Call`] and the pattern's variables, as a type with
    /// a field for each.
    ///
    /// ```
    /// use giong_mcp_server::{Call, Contents, Error, Mcp, Template};
    /// use serde::Deserialize;
    ///
    /// #[derive(Deserialize)]
    /// struct Order {
    ///     id: u64,
    /// }
    ///
    /// async fn order(_: Call<()>, Order { id }: Order) -> Result<Contents, Error> {
    ///     if id != 7 {
    ///         return Err(Error::not_found(format!("no order {id}")));
    ///     }
    ///     Ok(Contents::text(r#"{"id":7,"total":120}"#))
    /// }
    ///
    /// let app = Mcp::new("shop", "1.0.0")
    ///     .template(
    ///         Template::new("shop://orders/{id}", "order").mime("application/json"),
    ///         order,
    ///     )
    ///     .build(());
    /// # drop(app);
    /// ```
    ///
    /// A URI that a [`resource`](Self::resource) has is that one's; else the
    /// first template it fits answers. One whose variables the type cannot
    /// read (`shop://orders/x` above) names nothing.
    ///
    /// # Panics
    ///
    /// With `GIONG-E4500` when the pattern's variables are not the fields of
    /// the argument type, or when it is there already.
    #[track_caller]
    pub fn template<A, F, Fut>(mut self, template: Template, handler: F) -> Self
    where
        A: DeserializeOwned + 'static,
        F: Fn(Call<S>, A) -> Fut + 'static,
        Fut: Future<Output = Result<Contents, Error>> + 'static,
    {
        self.new_uri(&template.uri);
        let schema = schema::of::<A>(Direction::Input);
        let run = of_texts(&schema, handler);
        let (uri, pattern) = (template.uri.clone(), template.pattern.clone());
        self.resources.push(ResourceEntry {
            uri,
            declared: template.declare(&schema),
            varies: Some(Varies { pattern, schema }),
            run,
        });
        self
    }

    #[track_caller]
    fn new_uri(&self, uri: &str) {
        if self.resources.iter().any(|r| r.uri == uri) {
            invalid(
                format!("two resources are at {uri}"),
                "give each resource a URI of its own.",
            );
        }
    }

    /// The key that signs what a call leaves with its client while the user
    /// answers ([`Call::ask`]): 32 random bytes, kept like a password.
    ///
    /// Without it each process makes a key of its own, which is enough for
    /// one process, however many workers it has. When several serve the same
    /// clients, or an answer should outlive a restart, give all of them the
    /// same key; else a call that comes back to another one is refused with
    /// `GIONG-E4505`. So is, once, a call that waits for its answer while the
    /// key is changed.
    ///
    /// Servers of different names never take each other's calls, with one key
    /// or without. Two of the same name do: give each a key of its own when
    /// they are not the same service.
    ///
    /// Whoever has the key can answer for the user, and make up what
    /// [`Call::once`] kept.
    pub fn state_key(mut self, key: [u8; 32]) -> Self {
        self.state_key = Some(key);
        self
    }

    /// Tells clients that listen what `updates` is told: give every worker's
    /// server a reference to the same one.
    pub fn updates(mut self, updates: &Updates) -> Self {
        self.updates = Some(updates.clone());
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
        let state_key = self.state_key.unwrap_or_else(seal::process_key);
        App(Rc::new(Inner {
            state_key: seal::key_of(&state_key, &self.name),
            name: self.name,
            version: self.version,
            title: self.title,
            instructions: self.instructions,
            tools: self.tools,
            prompts: self.prompts,
            resources: self.resources,
            updates: self.updates,
            hosts: self.hosts,
            origins: self.origins,
            state: Rc::new(state),
        }))
    }
}

/// Reads the arguments of a handler that takes `()`.
fn no_arguments<A: DeserializeOwned>(args: &Value) -> Result<A, de::Error> {
    match args.as_object().and_then(|args| args.keys().next()) {
        Some(name) => Err(de::Error::unknown(name, &[])),
        None => de::from_value(&Value::Null),
    }
}

/// A handler whose arguments, of the type with this schema, arrive as texts.
fn of_texts<S, A, F, Fut, O>(schema: &Value, handler: F) -> Handler<S, O>
where
    A: DeserializeOwned,
    F: Fn(Call<S>, A) -> Fut + 'static,
    Fut: Future<Output = Result<O, Error>> + 'static,
{
    let nothing = schema["type"] == "null";
    Box::new(move |call, args| {
        let args: A = match nothing {
            true => no_arguments(args)?,
            false => de::from_texts(args)?,
        };
        Ok(Box::pin(handler(call, args)))
    })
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
        let prompts: Vec<&str> = self.0.prompts.iter().map(|p| p.name.as_str()).collect();
        let resources: Vec<&str> = self.0.resources.iter().map(|r| r.uri.as_str()).collect();
        f.debug_struct("App")
            .field("name", &self.0.name)
            .field("version", &self.0.version)
            .field("tools", &tools)
            .field("prompts", &prompts)
            .field("resources", &resources)
            .finish()
    }
}

pub(crate) struct Inner<S> {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) title: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<ToolEntry<S>>,
    pub(crate) prompts: Vec<PromptEntry<S>>,
    pub(crate) resources: Vec<ResourceEntry<S>>,
    pub(crate) updates: Option<Updates>,
    pub(crate) state_key: [u8; 32],
    pub(crate) hosts: Vec<String>,
    pub(crate) origins: Vec<String>,
    state: Rc<S>,
}

/// Who sends a request, as the service itself found out: from a session, an
/// API key, a token it checked.
///
/// Given to [`App::handle_for`], and read by the handler with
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

/// What a call has beside its arguments.
pub(crate) struct With {
    origin: Origin,
    /// For its progress.
    token: Option<Value>,
    turn: Turn,
}

impl With {
    /// Takes it out of the `params` of a call of `name`.
    pub(crate) fn take(
        era: Era,
        (method, name): (&str, &str),
        params: &mut Map,
        origin: Origin,
    ) -> Self {
        let token = params.get("_meta").and_then(|m| m.get("progressToken"));
        let token = token.cloned();
        let caller = origin.caller.as_ref().map(Caller::id);
        let turn = Turn::take(era, method, name, params, caller);
        Self {
            origin,
            token,
            turn,
        }
    }
}

/// One call of a tool, or one request for a prompt or a resource, in its
/// handler's hands.
pub struct Call<S> {
    state: Rc<S>,
    caller: Option<Caller>,
    /// The client's token for this call, and the way to it, when it asked
    /// for progress.
    progress: Option<(Value, Notify)>,
    /// The progress last sent.
    sent: Cell<f64>,
    pub(crate) talk: Talk,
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

/// Why there is nothing of a handler to send.
pub(crate) enum Stopped {
    /// This is the answer already: a question to the user, or why the
    /// request is refused.
    Answered(Result<Value, Refusal>),
    Failed(Failed),
}

/// Why a handler gave no answer, and what the client reads.
pub(crate) enum Failed {
    /// It was not called: they do not fit.
    Arguments(String),
    Shown(String),
    NotFound(String),
    /// The log has the cause.
    Hidden(String),
}

impl Failed {
    pub(crate) fn into_text(self) -> String {
        match self {
            Self::NotFound(what) => format!("not_found: {what}"),
            Self::Arguments(text) | Self::Shown(text) | Self::Hidden(text) => text,
        }
    }
}

/// Logs why the `kind` called `name` failed, and says as much to the client.
fn hidden(code: Code, kind: &str, name: &str, why: &str) -> Failed {
    log::failed(code, kind, name, why);
    let text = format!("{code}: {}; the server's log says why", code.summary());
    Failed::Hidden(text)
}

impl<S: 'static> Inner<S> {
    /// Runs the handler of the `kind` (`tool`, `prompt`, `resource`) called
    /// `name`.
    async fn run<O>(
        &self,
        (kind, name): (&str, &str),
        run: &Handler<S, O>,
        args: Map,
        with: With,
    ) -> Result<O, Stopped> {
        let args = Rc::new(Value::Object(args));
        let talk = Talk::open(with.turn, args.clone(), self.state_key).map_err(|why| {
            let refusal = Refusal::new(200, INVALID_PARAMS, ask::unusable(why));
            Stopped::Answered(Err(refusal))
        })?;
        let call = Call {
            state: self.state.clone(),
            caller: with.origin.caller,
            progress: with.token.filter(is_token).zip(with.origin.notify),
            sent: Cell::new(f64::NEG_INFINITY),
            talk,
        };
        // The handler may be a closure with code of its own before its
        // future, and an argument's type may panic as well.
        let start = catch_unwind(AssertUnwindSafe(|| run(call, &args)));
        let result = match start {
            Ok(Ok(future)) => caught(future).await,
            Ok(Err(wrong)) => {
                let text = format!("{}: {wrong}", Code::McpServerArguments);
                return Err(Stopped::Failed(Failed::Arguments(text)));
            }
            Err(payload) => Err(payload),
        };
        let error = match result {
            Ok(Ok(output)) => return Ok(output),
            Ok(Err(Error(error))) => error,
            Err(payload) => Kind::Hidden(panic_message(&*payload)),
        };
        Err(Stopped::Failed(match error {
            Kind::NotFound(what) => Failed::NotFound(what),
            Kind::Hidden(why) => hidden(Code::McpServerFailed, kind, name, &why),
            shown @ Kind::Shown { .. } => Failed::Shown(shown.to_string()),
            Kind::Asks(Question(result)) => return Err(Stopped::Answered(Ok(result))),
            Kind::NoForms => return Err(Stopped::Answered(Err(Refusal::needs_forms()))),
        }))
    }

    pub(crate) async fn call_tool(
        &self,
        entry: &ToolEntry<S>,
        args: Map,
        with: With,
    ) -> Result<Output, Stopped> {
        let who = ("tool", entry.tool.name.as_str());
        let output = self.run(who, &entry.run, args, with).await?;
        if let Some(returns) = &entry.tool.returns {
            let wrong = match &output.structured {
                None => Some("it answered without Output::json".to_owned()),
                Some(value) => (returns.check)(value).err().map(|e| e.to_string()),
            };
            if let Some(wrong) = wrong {
                let failed = hidden(Code::McpServerOutput, who.0, who.1, &wrong);
                return Err(Stopped::Failed(failed));
            }
        }
        Ok(output)
    }

    pub(crate) async fn get_prompt(
        &self,
        entry: &PromptEntry<S>,
        args: Map,
        with: With,
    ) -> Result<Messages, Stopped> {
        let who = ("prompt", entry.name.as_str());
        self.run(who, &entry.run, args, with).await
    }

    pub(crate) async fn read_resource(
        &self,
        entry: &ResourceEntry<S>,
        variables: Map,
        with: With,
    ) -> Result<Contents, Stopped> {
        let who = ("resource", entry.uri.as_str());
        self.run(who, &entry.run, variables, with).await
    }

    /// The resource at `uri`, and the values of its variables.
    pub(crate) fn resource(&self, uri: &str) -> Option<(&ResourceEntry<S>, Map)> {
        let exact = |r: &&ResourceEntry<S>| r.varies.is_none() && r.uri == uri;
        if let Some(entry) = self.resources.iter().find(exact) {
            return Some((entry, Map::new()));
        }
        self.resources
            .iter()
            .find_map(|r| Some((r, r.varies.as_ref()?.pattern.read(uri)?)))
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
