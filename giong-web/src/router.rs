//! [`Router`], which collects routes, and [`App`], what it builds.

use std::fmt;
use std::future::Future;
use std::panic::Location;
use std::rc::Rc;

use giong::error::Code;
use giong_http::{Request, Response};

use crate::error::Rendered;
use crate::next::{BoxHandler, Chain, DynMiddleware, Endpoint};
use crate::req::RouteInfo;
use crate::route::{Captures, Lookup, Method, Params, Pattern, Table};
use crate::routes::{Alive, RouteEntry, RouteList};
use crate::{log, Error, Middleware, Next, Req};

struct RouteDef<S> {
    method: Method,
    pattern: Pattern,
    handler: BoxHandler<S>,
    /// From the routers it was nested in, outermost first.
    middleware: Vec<Rc<dyn DynMiddleware<S>>>,
    /// The body limit when the body is read as a stream.
    stream: Option<u64>,
    added_at: &'static Location<'static>,
}

/// A prefix a router was nested at, and the middleware of the routers from
/// there in: those that run for a `404` under the prefix.
struct Scope<S> {
    prefix: Pattern,
    middleware: Vec<Rc<dyn DynMiddleware<S>>>,
}

/// The routes of a service and the middleware around them. Build one on
/// each worker, then [`build`](Router::build) it into an [`App`] to serve.
///
/// ```no_run
/// use std::time::Duration;
/// use giong::net::TcpListener;
/// use giong_web::middleware::{Logger, RequestId, Timeout};
/// use giong_web::{Error, Req, Response, Router, Server, Sink};
///
/// async fn health(_req: Req) -> Result<Response, Error> {
///     Ok(Response::text("ok"))
/// }
///
/// async fn user(req: Req) -> Result<Response, Error> {
///     let id: u64 = req.param("id")?;
///     Ok(Response::text(format!("user {id}")))
/// }
///
/// fn main() -> std::io::Result<()> {
///     giong::Builder::new()
///         .shutdown_on_signals(true)
///         .build()?
///         .run(|_worker| async {
///             let app = Router::new()
///                 .get("/health", health)
///                 .get("/users/{id}", user)
///                 .layer(RequestId::new())
///                 .layer(Logger::new(Sink::Stdout))
///                 .layer(Timeout::new(Duration::from_secs(10)))
///                 .build(());
///             let listener = TcpListener::bind("0.0.0.0:8080").expect("bind");
///             Server::new().serve(listener, app).await;
///         })
/// }
/// ```
///
/// ## Patterns
///
/// A pattern is a path whose segments are plain text, a parameter `{name}`
/// (one segment, at least one character) or, as the last segment, a
/// catch-all `{*name}` (the rest of the path, at least one character). At
/// each segment plain text is tried first, then a parameter, then a
/// catch-all, so `/users/me` wins over `/users/{id}`. Paths match exactly: a
/// trailing slash makes a different path (`/users/` is not `/users`), and
/// the `404` for one names the other when it exists.
///
/// Plain text is letters, digits and `-._~!$&'()*+,;=:@`, written as it is
/// (the router decodes `%XX` in the request's path before comparing, so
/// text is never percent-encoded in a pattern). One spelling is refused
/// although its characters are allowed: a segment that is `:` followed by
/// a parameter name (letters, digits and `_`, not starting with a digit),
/// such as `/hello/:name`, which other routers read as a parameter. Here
/// it would be plain text, so it panics with `GIONG-E1201` and the
/// pattern written with `{name}`. A `:` anywhere else is plain text:
/// `/a:b`, `/:`, `/:1`, `/::name` and `/name:` are.
///
/// A bad pattern, or a second route with the same method and pattern
/// (parameter names aside), panics where it is added: `GIONG-E1201` and
/// `GIONG-E1202`.
///
/// [`Req::param`] refuses a value that could leave a directory once
/// decoded (a `.` or `..` segment, a NUL, a `/` in a one-segment
/// parameter, a catch-all starting with `/`; on Windows also `\`, `:` and
/// device names), so a catch-all can be joined to a directory.
///
/// ## Methods
///
/// The method picks among the paths that match: the most specific path
/// with a route for the request's method answers. With `GET /users/me` and
/// `DELETE /users/{id}`, `DELETE /users/me` goes to `/users/{id}`; to keep
/// `/users/me` to its own methods, give it routes for the others.
///
/// `HEAD` is answered by the `GET` route when there is no `HEAD` route.
/// `OPTIONS` is answered with `204` and an `Allow` header when there is no
/// `OPTIONS` route. A path whose routes have another method gets `405` with
/// `Allow`; a path no route matches gets `404`. `Allow` lists every method
/// that would route to the path, from every route that matches it.
///
/// ## State
///
/// Handlers get the value given to [`build`](Router::build) through
/// [`Req::state`]: database pools, configuration, clients. A router is built
/// on every worker, so the state is per worker too, and needs neither `Send`
/// nor `Sync`.
///
/// ## Streaming
///
/// A body is normally received in full, up to the server's
/// `max_body_size`, before the handler runs. The routes of a router with
/// [`stream_bodies`](Router::stream_bodies) read it as it arrives instead,
/// with [`Req::body_stream`]. A response body can be written as it is
/// produced with [`Body::channel`](crate::Body::channel), on any route.
pub struct Router<S = ()> {
    routes: Vec<RouteDef<S>>,
    middleware: Vec<Rc<dyn DynMiddleware<S>>>,
    stream: Option<u64>,
    /// The routers nested in this one, at any depth.
    scopes: Vec<Scope<S>>,
}

impl<S: 'static> Default for Router<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: 'static> Router<S> {
    /// A router without routes.
    pub fn new() -> Self {
        Self {
            routes: Vec::new(),
            middleware: Vec::new(),
            stream: None,
            scopes: Vec::new(),
        }
    }

    /// Adds a `GET` route (which also answers `HEAD`).
    ///
    /// # Panics
    ///
    /// Panics if the pattern is not valid (`GIONG-E1201`) or a `GET` route
    /// with the same pattern exists (`GIONG-E1202`).
    #[track_caller]
    pub fn get<F, Fut>(self, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        self.add(Method::Get, pattern, handler)
    }

    /// Adds a `POST` route. Panics as [`get`](Self::get) does.
    #[track_caller]
    pub fn post<F, Fut>(self, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        self.add(Method::Post, pattern, handler)
    }

    /// Adds a `PUT` route. Panics as [`get`](Self::get) does.
    #[track_caller]
    pub fn put<F, Fut>(self, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        self.add(Method::Put, pattern, handler)
    }

    /// Adds a `PATCH` route. Panics as [`get`](Self::get) does.
    #[track_caller]
    pub fn patch<F, Fut>(self, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        self.add(Method::Patch, pattern, handler)
    }

    /// Adds a `DELETE` route. Panics as [`get`](Self::get) does.
    #[track_caller]
    pub fn delete<F, Fut>(self, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        self.add(Method::Delete, pattern, handler)
    }

    /// Adds a route for any other method, such as `OPTIONS`, `HEAD` or
    /// `PROPFIND`. Methods are case-sensitive.
    ///
    /// # Panics
    ///
    /// Panics as [`get`](Self::get) does, and if `method` is not a valid
    /// method name (`GIONG-E1201`).
    #[track_caller]
    pub fn route<F, Fut>(self, method: &str, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        if !crate::header::is_token(method) {
            invalid_route(pattern, &format!("{method:?} is not a method name"));
        }
        self.add(Method::parse(method), pattern, handler)
    }

    #[track_caller]
    fn add<F, Fut>(mut self, method: Method, pattern: &str, handler: F) -> Self
    where
        F: Fn(Req<S>) -> Fut + 'static,
        Fut: Future<Output = Result<Response, Error>> + 'static,
    {
        let parsed = match Pattern::parse(pattern) {
            Ok(p) => p,
            Err(why) => invalid_route(pattern, &why),
        };
        let handler: BoxHandler<S> = Rc::new(move |req| Box::pin(handler(req)));
        self.push(RouteDef {
            method,
            pattern: parsed,
            handler,
            middleware: Vec::new(),
            stream: None,
            added_at: Location::caller(),
        });
        self
    }

    /// Adds a route, refusing a second one with the same method and shape.
    #[track_caller]
    fn push(&mut self, def: RouteDef<S>) {
        let shape = def.pattern.shape();
        if let Some(old) = self
            .routes
            .iter()
            .find(|r| r.method == def.method && r.pattern.shape() == shape)
        {
            let err = giong::error::Error::new(
                Code::WebDuplicateRoute,
                format!(
                    "{} {} would answer the same requests as {} {}, added at {}",
                    def.method.as_str(),
                    def.pattern,
                    old.method.as_str(),
                    old.pattern,
                    old.added_at
                ),
                "remove one of the two routes, or give them different paths.",
            );
            panic!("{err}");
        }
        self.routes.push(def);
    }

    /// Adds `middleware` around every route of this router, wherever the
    /// router ends up nested.
    ///
    /// It also runs for the answers the router gives by itself for its
    /// paths, so that [`Cors`](crate::middleware::Cors) or an access check
    /// layered here covers them too:
    ///
    /// * the automatic answer to `OPTIONS` and the `405` for a path one of
    ///   its routes matches (with the middleware of the first route added at
    ///   the most specific such path). A CORS preflight, an `OPTIONS` with
    ///   `Access-Control-Request-Method`, gets the middleware of the route
    ///   that method would go to, as the request that follows will;
    /// * the `404` for a path under the prefix the router was
    ///   [nested](Self::nest) at (the most specific prefix wins), and on
    ///   the outermost router for every other path.
    ///
    /// Middleware run in the order they were added: the first one added
    /// sees the request first. That is the reverse of axum's
    /// `Router::layer`, where the last layer added is the outermost: code
    /// ported from axum lists its layers the other way round here.
    pub fn layer<M: Middleware<S>>(mut self, middleware: M) -> Self {
        self.middleware.push(Rc::new(middleware));
        self
    }

    /// Reads the request bodies of this router's routes as they arrive, up
    /// to `max` bytes each, instead of receiving them in full first: for
    /// uploads larger than the server's `max_body_size`, or to start work
    /// before the whole body is there.
    ///
    /// ```
    /// use giong_web::{Error, Req, Response, Router};
    ///
    /// async fn upload(req: Req) -> Result<Response, Error> {
    ///     // Checked by `param`: no `..` or `.` segment, no NUL, not absolute.
    ///     let name: String = req.param("path")?;
    ///     let body = req.body_stream().expect("a streaming route");
    ///     let mut total = 0;
    ///     while let Some(piece) = body.chunk().await? {
    ///         total += piece.len(); // write it under the uploads directory, hash it, ...
    ///     }
    ///     Ok(Response::text(format!("{name}: {total} bytes")))
    /// }
    ///
    /// let uploads = Router::new().put("/files/{*path}", upload).stream_bodies(10 << 30);
    /// let app = Router::new().nest("/api", uploads).build(());
    /// # let _ = app;
    /// ```
    ///
    /// Handlers read the body with [`Req::body_stream`]; [`Req::body`] is
    /// empty, and [`Req::json`] is a `500`. Nothing of the body is read
    /// until the handler asks for it, so a handler can refuse a request
    /// before the client sends the body (`Expect: 100-continue`).
    ///
    /// It applies to every route of this router, wherever the router ends
    /// up nested, unless a router nested in it set its own. A body
    /// announced as longer than `max` gets `413` before the handler runs; a
    /// chunked body that grows past it fails in the handler with
    /// `GIONG-E1111`, which `?` turns into a `413`. Each piece of the body
    /// must arrive within the server's `request_timeout`, and the
    /// [`Timeout`](crate::middleware::Timeout) middleware leaves these
    /// requests alone, since the body takes as long as it takes.
    pub fn stream_bodies(mut self, max: u64) -> Self {
        self.stream = Some(max);
        self
    }

    /// Adds every route of `router` under `prefix`, each with `router`'s
    /// middleware around it.
    ///
    /// `nest("/api", r)` turns `r`'s `/users` into `/api/users` and its `/`
    /// into `/api`. The prefix may have parameters (`/teams/{team}`), which
    /// the nested handlers read like their own.
    ///
    /// # Panics
    ///
    /// Panics if `prefix` is not a valid pattern, ends with `/` or a
    /// catch-all, or shares a parameter name with a nested route
    /// (`GIONG-E1201`), or if a nested route duplicates an existing one
    /// (`GIONG-E1202`).
    #[track_caller]
    pub fn nest(mut self, prefix: &str, router: Router<S>) -> Self {
        let parsed = Pattern::parse(prefix).and_then(|p| p.nestable().map(|()| p));
        let prefix_pattern = match parsed {
            Ok(p) => p,
            Err(why) => invalid_route(prefix, &why),
        };
        for def in router.routes {
            let pattern = match prefix_pattern.nest(&def.pattern) {
                Ok(p) => p,
                Err(why) => invalid_route(&format!("{prefix_pattern} + {}", def.pattern), &why),
            };
            let mut middleware = router.middleware.clone();
            middleware.extend(def.middleware);
            self.push(RouteDef {
                pattern,
                middleware,
                stream: def.stream.or(router.stream),
                ..def
            });
        }
        for scope in router.scopes {
            let mut middleware = router.middleware.clone();
            middleware.extend(scope.middleware);
            self.scopes.push(Scope {
                prefix: prefix_pattern.join(&scope.prefix),
                middleware,
            });
        }
        self.scopes.push(Scope {
            prefix: prefix_pattern,
            middleware: router.middleware,
        });
        self
    }

    /// Finishes the router: the [`App`] that answers requests, with `state`
    /// for the handlers. Pass `()` when they need none.
    pub fn build(self, state: S) -> App<S> {
        let mut table = Table::default();
        let top: Box<Chain<S>> = self.middleware.into_boxed_slice();
        let mut routes = Vec::with_capacity(self.routes.len());
        let mut listing = Vec::with_capacity(self.routes.len());
        let mut streams = false;
        for (i, def) in self.routes.into_iter().enumerate() {
            let stream = def.stream.or(self.stream);
            streams |= stream.is_some();
            let traced_as =
                giong::observe::Route::new(&format!("{} {}", def.method.as_str(), def.pattern));
            // Duplicates were refused when the routes were added.
            let _ = table.insert(&def.pattern, def.method.clone(), i);
            let chain: Box<Chain<S>> = top.iter().cloned().chain(def.middleware).collect();
            listing.push(RouteEntry::new(
                def.method.as_str(),
                def.pattern.to_string().into(),
                def.pattern.names().into(),
                def.pattern.ends_with_catch_all(),
                stream,
                chain.len(),
                def.added_at,
            ));
            routes.push(Route {
                traced_as,
                info: Rc::new(RouteInfo {
                    pattern: def.pattern.to_string().into(),
                    names: def.pattern.names().into(),
                    catch_all: def.pattern.ends_with_catch_all(),
                }),
                chain,
                handler: def.handler,
                stream,
            });
        }
        // Each nested router's prefix, and every path below it, for a `404`.
        // The table picks the most specific; of two routers nested at the
        // same prefix, the first one's middleware answer.
        let mut scopes = Table::default();
        let mut scope_chains = Vec::with_capacity(self.scopes.len());
        for (i, scope) in self.scopes.into_iter().enumerate() {
            let _ = scopes.insert(&scope.prefix, Method::Get, i);
            let _ = scopes.insert(&scope.prefix.below(), Method::Get, i);
            let chain: Box<Chain<S>> = top.iter().cloned().chain(scope.middleware).collect();
            scope_chains.push(chain);
        }
        let (listing, alive) = RouteList::new(listing);
        App {
            state: Rc::new(state),
            table,
            routes: routes.into(),
            top,
            scopes,
            scope_chains: scope_chains.into(),
            streams,
            listing,
            _alive: alive,
        }
    }
}

#[track_caller]
fn invalid_route(pattern: &str, why: &str) -> ! {
    let err = giong::error::Error::new(
        Code::WebInvalidRoute,
        format!("invalid route pattern {pattern:?}: {why}"),
        "write patterns such as \"/users/{id}\" or \"/files/{*path}\".",
    );
    panic!("{err}");
}

impl<S> fmt::Debug for Router<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let routes: Vec<String> = self
            .routes
            .iter()
            .map(|r| format!("{} {}", r.method.as_str(), r.pattern))
            .collect();
        f.debug_struct("Router")
            .field("routes", &routes)
            .field("middleware", &self.middleware.len())
            .field("stream_bodies", &self.stream)
            .finish()
    }
}

struct Route<S> {
    info: Rc<RouteInfo>,
    /// The outermost router's middleware, then those of the routers this
    /// route was nested in.
    chain: Box<Chain<S>>,
    handler: BoxHandler<S>,
    /// The body limit when the body is read as a stream.
    stream: Option<u64>,
    /// The route's method and pattern, such as `GET /users/{id}`, which
    /// names its requests while requests are traced (see
    /// `giong::observe::set_route`).
    traced_as: giong::observe::Route,
}

/// A finished [`Router`]: give it to [`Server::serve`](crate::Server::serve),
/// or call [`handle`](App::handle) directly in tests.
pub struct App<S = ()> {
    state: Rc<S>,
    table: Table,
    routes: Box<[Route<S>]>,
    /// The outermost router's middleware, for a `404` outside every nested
    /// router's prefix.
    top: Box<Chain<S>>,
    /// The prefixes routers were nested at, and every path below each.
    scopes: Table,
    /// The chain for a `404` in each scope.
    scope_chains: Box<[Box<Chain<S>>]>,
    /// Some route reads its body as a stream.
    streams: bool,
    /// What [`App::routes`] reports, made once by `build`.
    listing: Rc<RouteList>,
    /// Keeps the listing in [`RouteList::live`] while the app exists.
    _alive: Rc<Alive>,
}

impl<S: 'static> App<S> {
    /// Answers one request: routing, middleware, handler.
    ///
    /// The server calls this for every request. Tests can too, with a
    /// request made by [`Request::from_bytes`]:
    ///
    /// ```
    /// use giong_web::{Error, Req, Request, Response, Router};
    ///
    /// async fn hello(req: Req) -> Result<Response, Error> {
    ///     let name: String = req.param("name")?;
    ///     Ok(Response::text(format!("hello {name}")))
    /// }
    ///
    /// let app = Router::new().get("/hello/{name}", hello).build(());
    /// let req = Request::from_bytes(b"GET /hello/ada HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    /// let resp = giong::block_on(app.handle(req));
    /// assert_eq!(resp.status(), 200);
    /// assert_eq!(resp.body_bytes(), b"hello ada");
    /// ```
    ///
    /// Cancel safe as far as the handlers are, like
    /// [`Next::run`](crate::Next::run).
    pub async fn handle(&self, http: Request) -> Response {
        let method = Method::parse(http.method());
        let mut caps = Captures::new();
        // Answers the router gives by itself run through the middleware of
        // the routes or the nested router the path belongs to (see
        // `Router::layer`), so that a `Cors` nested at `/api` sees them.
        let path = http.path();
        let (route, chain, endpoint) = match self.table.lookup(&method, path, &mut caps) {
            Lookup::Found(i) => {
                let route = &self.routes[i];
                giong::observe::set_route(&route.traced_as);
                (
                    Some(route),
                    &*route.chain,
                    Endpoint::Handler(&route.handler),
                )
            }
            Lookup::NotAllowed(allowed) => (
                None,
                self.chain_at(allowed.first_route()),
                Endpoint::NotAllowed(allowed.allow()),
            ),
            Lookup::Options(allowed) => {
                let chain = self
                    .preflight_chain(&http)
                    .unwrap_or_else(|| self.chain_at(allowed.first_route()));
                (None, chain, Endpoint::Options(allowed.allow()))
            }
            Lookup::NotFound => (
                None,
                self.scope_chain(path),
                Endpoint::NotFound(self.hint(path)),
            ),
        };
        // Where the path starts in the target: it is a slice of it, but
        // for the `/` of an absolute target with no path (`http://host`).
        let target = http.target();
        let base = (path.as_ptr() as usize)
            .checked_sub(target.as_ptr() as usize)
            .filter(|&at| at + path.len() <= target.len());
        let params = Params::new(&caps, base);
        let info = route.map(|r| r.info.clone());
        let req = Req::new(http, self.state.clone(), info.clone(), params);
        let resp = Next { chain, endpoint }.run(req).await;
        if let Some(rendered) = resp.extension::<Rendered>() {
            if rendered.error.status() >= 500 && !rendered.logged.get() {
                rendered.logged.set(true);
                log::unlogged_error(rendered, method.as_str(), info.as_deref());
            }
        }
        resp
    }

    /// The routes this app serves, in the order they were added, for tools:
    /// see [`RouteList`]. Made once when the router was built; reading it
    /// costs nothing on the request path.
    pub fn routes(&self) -> &RouteList {
        &self.listing
    }

    /// The middleware of route `i`.
    fn chain_at(&self, i: usize) -> &Chain<S> {
        &self.routes[i].chain
    }

    /// For a CORS preflight (an `OPTIONS` with
    /// `Access-Control-Request-Method`) no route answers: the middleware of
    /// the route the method it asks about would go to, which are those that
    /// will see the request it announces.
    fn preflight_chain(&self, http: &Request) -> Option<&Chain<S>> {
        let asked = http.header_str("access-control-request-method")?.trim();
        let mut caps = Captures::new();
        match self
            .table
            .lookup(&Method::parse(asked), http.path(), &mut caps)
        {
            Lookup::Found(i) => Some(self.chain_at(i)),
            _ => None,
        }
    }

    /// For a `404`: the middleware of the router nested at the most
    /// specific prefix of `path`, or the outermost router's.
    fn scope_chain(&self, path: &str) -> &Chain<S> {
        let mut caps = Captures::new();
        match self.scopes.lookup(&Method::Get, path, &mut caps) {
            Lookup::Found(i) => &self.scope_chains[i],
            _ => &self.top,
        }
    }

    /// The body limit of the route `req` goes to, if that route reads its
    /// body as a stream ([`Router::stream_bodies`]).
    fn stream_limit(&self, req: &Request) -> Option<u64> {
        if !self.streams {
            return None;
        }
        let mut caps = Captures::new();
        match self
            .table
            .lookup(&Method::parse(req.method()), req.path(), &mut caps)
        {
            Lookup::Found(i) => self.routes[i].stream,
            _ => None,
        }
    }

    /// For a `404`: the same path with or without a trailing slash, when a
    /// route has it.
    fn hint(&self, path: &str) -> Option<String> {
        let other = match path.strip_suffix('/') {
            Some("") => return None,
            Some(without) => without.to_string(),
            None => format!("{path}/"),
        };
        let mut caps = Captures::new();
        match self.table.lookup(&Method::Get, &other, &mut caps) {
            Lookup::NotFound => None,
            _ => Some(other),
        }
    }
}

impl<S: 'static> giong_http::Handler for App<S> {
    fn call(&self, req: Request) -> impl Future<Output = Response> {
        self.handle(req)
    }

    fn stream_body(&self, req: &Request) -> Option<u64> {
        self.stream_limit(req)
    }
}

impl<S> Drop for App<S> {
    fn drop(&mut self) {
        // Workers drop their app as they stop: write out what this one
        // logged before the process can exit.
        log::flush();
    }
}

impl<S> fmt::Debug for App<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let routes: Vec<&str> = self.routes.iter().map(|r| &*r.info.pattern).collect();
        f.debug_struct("App")
            .field("routes", &routes)
            .field("middleware", &self.top.len())
            .finish()
    }
}
