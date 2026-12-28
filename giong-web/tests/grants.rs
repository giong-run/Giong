//! A handler under a capability grant (giong's `unstable-grants`; this crate
//! has no feature for it).

use giong::grant::{is_refusal, Grant};
use giong::net::TcpStream;
use giong_web::{Error, Req, Request, Response, Router};

async fn fetch(req: Req) -> Result<Response, Error> {
    let host: String = req.param("host")?;
    let grant = Grant::builder("fetch").connect("example.com:80").build()?;
    grant.scope(|| TcpStream::connect((&*host, 80))).await?;
    Ok(Response::text("reached"))
}

/// The client is told nothing of it, and the middleware further out finds the
/// refusal in the cause.
#[test]
fn a_refusal_is_the_cause_of_a_500() {
    let app = Router::new().get("/fetch/{host}", fetch).build(());
    let req = b"GET /fetch/169.254.169.254 HTTP/1.1\r\nHost: t\r\n\r\n";
    let answer = giong::block_on(app.handle(Request::from_bytes(req).unwrap()));
    assert_eq!(answer.status(), 500);
    let error = Error::of(&answer).unwrap();
    assert_eq!(error.code(), "GIONG-E1210");
    assert!(!error.detail().contains("169.254"), "{}", error.detail());
    let cause = error.source().unwrap();
    assert!(is_refusal(cause), "{cause}");
}

/// The exporter of `Otlp` starts with the first request on a worker, and
/// sends the spans of all: the collector is for the work that made the
/// middleware to reach, and not for that request's.
#[cfg(feature = "otlp")]
#[test]
fn spans_are_exported_under_the_grants_of_the_middleware() {
    use std::time::Duration;

    use giong::metrics::Registry;
    use giong::net::TcpListener;
    use giong_web::middleware::Otlp;
    use giong_web::Server;

    /// Whether the spans of a full batch reach the collector.
    async fn exported(made: Option<&Grant>, first: Option<&Grant>) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let ok = |_: Req| async { Ok::<_, Error>(Response::new(200)) };
        let collector = Router::new().post("/v1/traces", ok).build(());
        let collector = giong::spawn(async { Server::new().serve(listener, collector).await });
        let registry = Registry::new();
        let make = || async { Otlp::new(&at, "svc").metrics(&registry) };
        let otlp = match made {
            Some(grant) => grant.scope(make).await,
            None => make().await,
        };
        let app = Router::new().get("/", ok).layer(otlp).build(());
        let get = || app.handle(Request::from_bytes(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n").unwrap());
        match first {
            Some(grant) => grant.scope(get).await,
            None => get().await,
        };
        for _ in 1..512 {
            assert_eq!(get().await.status(), 200);
        }
        let counted = |name: &str| {
            let text = registry.encode();
            let line = text.lines().find(|l| l.starts_with(name)).unwrap();
            line.rsplit(' ').next().unwrap() != "0"
        };
        let done = async {
            while !counted("giong_otlp_spans_exported_total")
                && !counted("giong_otlp_export_failures_total")
            {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
        };
        giong::time::timeout(Duration::from_secs(20), done)
            .await
            .unwrap();
        collector.abort();
        counted("giong_otlp_spans_exported_total")
    }
    giong::block_on(async {
        let nothing = Grant::builder("nothing").build().unwrap();
        assert!(exported(None, None).await);
        assert!(exported(None, Some(&nothing)).await);
        assert!(!exported(Some(&nothing), None).await);
    });
}

/// The directory of a `files::Dir`, held open for all requests, lets none of
/// them at a file that its own grants do not cover.
#[cfg(unix)]
#[test]
fn files_are_sent_under_the_grants_of_the_request() {
    use giong::grant::Access;
    use giong_web::files::Dir;

    let name = format!("giong-web-grants-{}", std::process::id());
    let dir = std::env::temp_dir().canonicalize().unwrap().join(name);
    std::fs::create_dir_all(dir.join("open")).unwrap();
    std::fs::write(dir.join("closed.txt"), "closed").unwrap();
    std::fs::write(dir.join("open/a.txt"), "open").unwrap();

    let app = Router::new()
        .get("/{*path}", Dir::new(&dir).route())
        .build(());
    let get = |path: &str| {
        let req = format!("GET /{path} HTTP/1.1\r\nHost: t\r\n\r\n");
        app.handle(Request::from_bytes(req.as_bytes()).unwrap())
    };
    giong::block_on(async {
        let grant = Grant::builder("open").files(dir.join("open"), Access::ReadOnly);
        let grant = grant.build().unwrap();
        // Alone it does not have the directory opened, and then one without
        // grants has.
        assert_eq!(grant.scope(|| get("open/a.txt")).await.status(), 500);
        assert_eq!(get("closed.txt").await.status(), 200);
        assert_eq!(grant.scope(|| get("open/a.txt")).await.status(), 200);
        let refused = grant.scope(|| get("closed.txt")).await;
        assert_eq!(refused.status(), 404);
        let cause = Error::of(&refused).unwrap().source().unwrap();
        assert!(is_refusal(cause), "{cause}");
        // Not remembered for the next one.
        assert_eq!(get("closed.txt").await.status(), 200);
    });
    std::fs::remove_dir_all(dir).unwrap();
}
