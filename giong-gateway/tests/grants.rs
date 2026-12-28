//! A gateway and capability grants (giong's `unstable-grants`; this crate has
//! no feature for it): a request goes to an engine under the grants of whoever
//! makes it, and what the gateway does for all its callers has the grants that
//! the gateway was made under.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use giong::grant::{is_refusal, Grant};
use giong::net::TcpListener;
use giong::sync::Semaphore;
use giong_gateway::{Backend, Engine, Gateway, Model};
use giong_http::{Request, Response, Server};

/// The digests of the API keys `one` and `two`.
const ONE: &str = "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed";
const TWO: &str = "3fc4ccfe745870e2c0d99f71f30ff0656c8dedd41cc1d7d3d376b0dbe685e2f3";

fn run<F: Future<Output = ()>>(f: F) {
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(60), f)
            .await
            .expect("the test took over 60 s");
    });
}

/// What a mock engine was asked.
#[derive(Default)]
struct Asked {
    chats: Cell<u32>,
    checks: Cell<u32>,
}

/// An engine that answers each chat with `status`, and each health check with
/// 200; its URL.
fn engine(status: u16) -> (String, Rc<Asked>) {
    engine_at("127.0.0.1", status, Duration::ZERO)
}

/// One at the address `ip` that thinks for `time` about each chat.
fn engine_at(ip: &str, status: u16, time: Duration) -> (String, Rc<Asked>) {
    let listener = TcpListener::bind((ip, 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Rc::new(Asked::default());
    let kept = asked.clone();
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                let (count, status) = match req.method() {
                    "GET" => (&kept.checks, 200),
                    _ => (&kept.chats, status),
                };
                count.set(count.get() + 1);
                let time = if req.method() == "GET" {
                    Duration::ZERO
                } else {
                    time
                };
                async move {
                    giong::time::sleep(time).await;
                    Response::new(status).body("{}")
                }
            })
            .await;
    });
    (url, asked)
}

fn gateway(backends: impl IntoIterator<Item = Backend>) -> Gateway {
    let model = backends.into_iter().fold(Model::new("m"), Model::backend);
    Gateway::builder().model(model).build().unwrap()
}

fn nothing() -> Grant {
    Grant::builder("nothing").build().unwrap()
}

/// A grant of the engine at `url` alone.
fn only(url: &str) -> Grant {
    let to = url.strip_prefix("http://").unwrap();
    Grant::builder("one engine").connect(to).build().unwrap()
}

/// The status of the gateway's answer to a chat, its error code and its text.
async fn chat(gateway: &Gateway) -> (u16, String, String) {
    chat_with(gateway, "m").await
}

async fn chat_with(gateway: &Gateway, model: &str) -> (u16, String, String) {
    chat_as(gateway, model, "none").await
}

async fn chat_as(gateway: &Gateway, model: &str, key: &str) -> (u16, String, String) {
    let body = format!(r#"{{"model":"{model}"}}"#);
    let raw = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: gateway\r\ncontent-type: application/json\r\n\
         authorization: Bearer {key}\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut answer = gateway
        .handle(Request::from_bytes(raw.as_bytes()).unwrap())
        .await;
    let code = answer
        .get_header("giong-error")
        .unwrap_or("none")
        .to_owned();
    let text = String::from_utf8_lossy(answer.take_body().as_bytes()).into_owned();
    (answer.status(), code, text)
}

/// The first engine's failures in a row, and whether it may be asked.
fn health(gateway: &Gateway) -> (u32, bool) {
    let status = gateway.status();
    let engine = &status.models()[0].backends()[0];
    (engine.failures(), engine.healthy())
}

#[test]
fn a_request_that_its_grant_refuses_is_no_failure_of_the_engine() {
    run(async {
        let (url, asked) = engine(200);
        let g = gateway([Backend::url(&url)]);
        for _ in 0..3 {
            let grant = Grant::builder("tenant-42").connect("billing.internal:443");
            let (status, code, text) = grant.build().unwrap().scope(|| chat(&g)).await;
            assert_eq!((status, &*code), (502, "GIONG-E4410"), "{text}");
            // The client is not told what the grant allows.
            assert!(text.contains("GIONG-E0053"), "{text}");
            assert!(!text.contains("tenant-42"), "{text}");
            assert!(!text.contains("billing"), "{text}");
            assert_eq!(health(&g), (0, true));
        }
        assert_eq!(asked.chats.get(), 0);
        // Nobody else waits for the engine to be tried again.
        let (status, _, text) = chat(&g).await;
        assert_eq!(status, 200, "{text}");
        let (status, _, text) = only(&url).scope(|| chat(&g)).await;
        assert_eq!(status, 200, "{text}");
    });
}

#[test]
fn a_request_goes_to_the_engine_that_its_grant_allows() {
    run(async {
        let ((one, not_asked), (two, asked)) = (engine(200), engine(200));
        let g = gateway([Backend::url(&one), Backend::url(&two)]);
        for n in 1..=4 {
            let (status, _, text) = only(&two).scope(|| chat(&g)).await;
            assert_eq!(status, 200, "{text}");
            assert_eq!((not_asked.chats.get(), asked.chats.get()), (0, n));
        }
        assert_eq!(health(&g), (0, true));
    });
}

/// Two chats at once under a grant of the second engine, which has one slot and
/// takes a while for each, while others ask as well.
async fn two_at_once(g: &Gateway, grant: &Grant, not_asked: &Asked) {
    let ask = |g: Gateway| giong::spawn(async move { chat(&g).await });
    let granted = [(); 2].map(|()| grant.scope(|| std::future::ready(ask(g.clone()))));
    let [first, second] = granted;
    let granted = [first.await, second.await];
    giong::time::sleep(Duration::from_millis(100)).await;
    // The one that waits is in nobody's way to the engine that is free.
    let others = not_asked.chats.get();
    let (status, _, text) = chat(g).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(not_asked.chats.get(), others + 1);
    assert!(granted.iter().any(|task| !task.is_finished()));
    for task in granted {
        let (status, _, text) = task.await.unwrap();
        assert_eq!(status, 200, "{text}");
    }
}

#[test]
fn a_request_waits_for_the_engine_that_its_grant_allows() {
    run(async {
        let (one, not_asked) = engine(200);
        let (two, asked) = engine_at("127.0.0.1", 200, Duration::from_millis(500));
        let g = gateway([Backend::url(&one), Backend::url(&two)]);
        two_at_once(&g, &only(&two), &not_asked).await;
        assert_eq!((not_asked.chats.get(), asked.chats.get()), (1, 2));
    });
}

/// The URL of an engine on this machine by a name that leads there, and a grant
/// that has it by that name: it lets a request ask, and not go to the address,
/// which it would have by its number or by `localhost` alone.
fn by_name(url: &str, name: &str) -> String {
    url.replace("127.0.0.1", name)
}

fn by_their_names<'a>(urls: impl IntoIterator<Item = &'a str>) -> Grant {
    let grant = Grant::builder("by name");
    let rules = urls.into_iter().fold(grant, |grant, url| {
        grant.connect(url.strip_prefix("http://").unwrap())
    });
    rules.build().unwrap()
}

/// The same where the grant has both engines by name, and not the address that
/// the name of the first leads to.
#[test]
fn a_request_goes_on_from_an_engine_at_an_address_that_its_grant_refuses() {
    run(async {
        let (one, not_asked) = engine(200);
        let (two, asked) = engine_at("127.0.0.1", 200, Duration::from_millis(500));
        let one = by_name(&one, "one.localhost");
        let g = gateway([Backend::url(&one), Backend::url(&two)]);
        two_at_once(&g, &by_their_names([&*one, &two]), &not_asked).await;
        assert_eq!((not_asked.chats.get(), asked.chats.get()), (1, 2));
        assert_eq!(health(&g), (0, true));
        // Where no engine is left, the refusal is the answer.
        let g = gateway([Backend::url(&one)]);
        let grant = by_their_names([&*one]);
        let (status, code, text) = grant.scope(|| chat(&g)).await;
        assert_eq!((status, &*code), (502, "GIONG-E4410"), "{text}");
        assert!(text.contains("GIONG-E0053"), "{text}");
    });
}

/// A request that was sent to an engine first where it may not go was in line
/// before those who came later, and its key was served nothing.
#[test]
fn a_request_that_goes_on_to_another_engine_keeps_its_place() {
    use giong_gateway::QueueOrder;

    // An engine that answers once it is let, with one slot.
    let engine = || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let let_go = Rc::new(Semaphore::new(0));
        let kept = let_go.clone();
        let answer = move |_: Request| {
            let let_go = kept.clone();
            async move {
                let_go.acquire().await.unwrap().forget();
                Response::new(200).body("{}")
            }
        };
        giong::spawn(async move { Server::new().serve(listener, answer).await });
        (url, let_go)
    };
    for order in [QueueOrder::Fifo, QueueOrder::FairByKey] {
        run(async move {
            let ((one, first), (two, second)) = (engine(), engine());
            let one = by_name(&one, "one.localhost");
            let model = Model::new("m").backend(Backend::url(&one));
            let model = model.backend(Backend::url(&two)).queue_order(order);
            let g = Gateway::builder()
                .model(model)
                .queue(2, Duration::from_secs(30));
            let g = g.api_key_sha256(ONE).api_key_sha256(TWO).build().unwrap();
            let waiting = |n| {
                let g = g.clone();
                async move {
                    while g.status().models()[0].waiting() != n {
                        giong::time::sleep(Duration::from_millis(1)).await;
                    }
                }
            };
            let done = Rc::new(RefCell::new(Vec::new()));
            let ask = |who: &'static str, key: &'static str| {
                let (g, done) = (g.clone(), done.clone());
                giong::spawn(async move {
                    let (status, _, text) = chat_as(&g, "m", key).await;
                    assert_eq!(status, 200, "{who}: {text}");
                    done.borrow_mut().push(who);
                })
            };
            let both = by_their_names([&*one, &two]);
            // Both engines are busy with the requests of others.
            let mut asked = vec![ask("busy", "one"), ask("busy", "one")];
            while g.status().models()[0]
                .backends()
                .iter()
                .any(|b| b.in_flight() == 0)
            {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            asked.push(both.scope(|| std::future::ready(ask("early", "one"))).await);
            waiting(1).await;
            asked.push(
                only(&two)
                    .scope(|| std::future::ready(ask("late", "two")))
                    .await,
            );
            waiting(2).await;
            // The first engine is free for the early one, which may not go there,
            // and waits again.
            first.add_permits(1);
            while g.status().models()[0].backends()[0].in_flight() != 0 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            waiting(2).await;
            second.add_permits(3);
            for task in asked {
                task.await.unwrap();
            }
            assert_eq!(
                *done.borrow(),
                ["busy", "busy", "early", "late"],
                "{order:?}"
            );
        });
    }
}

#[test]
fn the_error_of_a_gateway_that_may_not_listen_is_a_refusal() {
    run(async {
        let g = gateway([Backend::url("http://127.0.0.1:1")]);
        let served = nothing().scope(|| g.serve("127.0.0.1:0".parse().unwrap()));
        let error = served.await.unwrap_err();
        assert!(is_refusal(&error), "{error}");
        // The program is told which grant it was, and what it allows.
        assert!(error.to_string().contains("\"nothing\""), "{error}");
        assert!(!error.detail().contains("\"nothing\""), "{error:?}");
    });
}

/// An engine that failed is asked for its health by the gateway itself, not
/// by the request that met the failure.
#[test]
fn health_is_asked_under_the_grants_of_the_gateway() {
    run(async {
        let (url, asked) = engine(502);
        let within = nothing().scope(|| async { gateway([Backend::url(&url)]) });
        let within = within.await;
        let around = gateway([Backend::url(&url)]);
        for (g, checked) in [(within, false), (around, true)] {
            let (status, _, text) = chat(&g).await;
            assert_eq!(status, 502, "{text}");
            assert_eq!(health(&g), (1, false));
            giong::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(asked.checks.get() > 0, checked);
        }
    });
}

/// Engines that the gateway starts: this test binary again, which leaves a mark
/// and exits ([`the_engine`](launched::the_engine)).
#[cfg(unix)]
mod launched {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};

    use giong_gateway::Launch;

    use super::*;

    /// How the mark's file is called.
    const MARK: &str = "giong-gateway-grants-mark";
    /// What comes before the port of an engine that serves.
    const SERVE: &str = "giong-gateway-grants-serve-";
    /// The same for one that takes [`LOADS`] to start.
    const LATE: &str = "giong-gateway-grants-late-";
    const LOADS: Duration = Duration::from_millis(2500);

    /// Not a test of its own: the engine, when the gateway starts this binary
    /// with the path of a mark, or a port, among the names of the tests to run.
    #[test]
    fn the_engine() {
        for arg in std::env::args().skip(1) {
            if arg.contains(MARK) {
                std::fs::write(arg, "").unwrap();
                std::process::exit(3);
            }
            if let Some(port) = arg.strip_prefix(SERVE) {
                serve(port.parse().unwrap());
            }
            if let Some(port) = arg.strip_prefix(LATE) {
                std::thread::sleep(LOADS);
                serve(port.parse().unwrap());
            }
        }
    }

    /// Answers whatever it is asked with its process's number.
    fn serve(port: u16) -> ! {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let pid = std::process::id().to_string();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut asked = Vec::new();
            let mut some = [0; 1024];
            while !asked.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut some).unwrap_or(0);
                if n == 0 {
                    break;
                }
                asked.extend_from_slice(&some[..n]);
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{pid}",
                pid.len()
            );
        }
    }

    fn program() -> PathBuf {
        let program = std::env::current_exe().unwrap();
        std::fs::canonicalize(program).unwrap()
    }

    /// Where the engine of one test leaves its mark.
    struct Mark(PathBuf);

    impl Mark {
        fn new(test: &str) -> Mark {
            let name = format!("{MARK}-{test}-{}", std::process::id());
            let mark = Mark(std::env::temp_dir().join(name));
            let _ = std::fs::remove_file(&mark.0);
            mark
        }

        /// Whether an engine was started since this was last asked.
        fn taken(&self) -> bool {
            std::fs::remove_file(&self.0).is_ok()
        }
    }

    impl Drop for Mark {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A free port for an engine: the one that the gateway takes for `{port}`. The
    /// system gives it to nobody who asks for any port, so it is still free when the
    /// engine starts.
    fn port() -> u16 {
        let engine = Launch::command("never started");
        let g = gateway([Backend::url("http://127.0.0.1:{port}").launch(engine)]);
        url(&g).rsplit(':').next().unwrap().parse().unwrap()
    }

    fn launching(mark: &Path) -> Gateway {
        let args = ["launched::the_engine", "--exact", mark.to_str().unwrap()];
        let launch = Launch::command(program().to_str().unwrap())
            .args(args)
            .start_timeout(Duration::from_secs(30));
        gateway([Backend::url("http://127.0.0.1:{port}")
            .engine(Engine::LlamaCpp)
            .launch(launch)])
    }

    /// The engine's URL, with its port.
    fn url(gateway: &Gateway) -> String {
        gateway.status().models()[0].backends()[0].url().to_owned()
    }

    #[test]
    fn no_engine_is_started_for_a_request_that_may_not_ask_it() {
        run(async {
            let mark = Mark::new("refused");
            let g = launching(&mark.0);
            let (status, code, text) = nothing().scope(|| chat(&g)).await;
            assert_eq!((status, &*code), (502, "GIONG-E4410"), "{text}");
            assert!(text.contains("GIONG-E0053"), "{text}");
            assert!(!mark.taken());
            // Nor is there a pause for those who may.
            let (_, code, text) = chat(&g).await;
            assert_eq!(code, "GIONG-E4412", "{text}");
            assert!(mark.taken(), "{text}");
        });
    }

    /// The failure of the engine that a request may ask is its error, not that
    /// there is another that it may not.
    #[test]
    fn a_refused_engine_hides_no_failure_of_another() {
        run(async {
            let marks = [Mark::new("hidden"), Mark::new("shown")];
            let backends = marks.each_ref().map(|mark| {
                let args = ["launched::the_engine", "--exact", mark.0.to_str().unwrap()];
                let launch = Launch::command(program().to_str().unwrap()).args(args);
                Backend::url("http://127.0.0.1:{port}").launch(launch)
            });
            let g = gateway(backends);
            let second = g.status().models()[0].backends()[1].url().to_owned();
            for _ in 0..2 {
                // Once as the engine exits, and once in the pause after it.
                let (_, code, text) = only(&second).scope(|| chat(&g)).await;
                assert_eq!(code, "GIONG-E4412", "{text}");
                assert!(text.contains("exited while starting"), "{text}");
            }
            assert_eq!(marks.map(|mark| mark.taken()), [false, true]);
        });
    }

    /// Nor does one that the gateway itself may not start: the other's failure
    /// may be over later.
    #[test]
    fn an_engine_that_the_gateway_may_not_start_hides_no_failure_of_another() {
        run(async {
            let mark = Mark::new("beside");
            let args = ["launched::the_engine", "--exact", mark.0.to_str().unwrap()];
            let runs = Launch::command(program().to_str().unwrap()).args(args);
            let refused = Launch::command("/a/program/that/no/rule/names");
            let ports = [port(), port()].map(|port| format!("127.0.0.1:{port}"));
            let grant = Grant::builder("one program").run(program());
            let grant = grant.connect(&ports[0]).connect(&ports[1]).build().unwrap();
            let [first, second] = ports.map(|at| Backend::url(&format!("http://{at}")));
            let g = grant.scope(|| async { gateway([first.launch(refused), second.launch(runs)]) });
            let g = g.await;
            for _ in 0..2 {
                // Once as the engine exits, and once in the pause after it.
                let (_, code, text) = chat(&g).await;
                assert_eq!(code, "GIONG-E4412", "{text}");
                assert!(text.contains("exited while starting"), "{text}");
            }
            assert!(mark.taken());
        });
    }

    /// The start of an engine is no time in the queue, also when it begins
    /// once the request has found that it may not go to another.
    #[test]
    fn a_start_after_a_refusal_takes_nothing_of_the_time_in_the_queue() {
        run(async {
            let (one, not_asked) = engine(200);
            let one = by_name(&one, "one.localhost");
            let port = port();
            let two = format!("http://127.0.0.1:{port}");
            let serving = format!("{LATE}{port}");
            let launch = Launch::command(program().to_str().unwrap());
            let launch = launch.args(["launched::the_engine", "--exact", &*serving]);
            let started = Backend::url(&two).engine(Engine::LlamaCpp).launch(launch);
            let model = Model::new("m").backend(Backend::url(&one)).backend(started);
            let g = Gateway::builder()
                .model(model)
                .queue(8, LOADS - Duration::from_millis(500));
            let g = g.build().unwrap();
            let grant = by_their_names([&*one, &two]);
            // The engine has one slot: all but one wait for it once it runs.
            let asked = [(); 3].map(|()| {
                let g = g.clone();
                grant.scope(|| std::future::ready(giong::spawn(async move { chat(&g).await })))
            });
            for task in asked {
                let (status, _, text) = task.await.await.unwrap();
                assert_eq!(status, 200, "{text}");
            }
            assert_eq!(not_asked.chats.get(), 0);
        });
    }

    /// A program that the gateway may not start costs no other of its group its
    /// place.
    #[test]
    fn a_refused_program_stops_no_engine_of_its_group() {
        run(async {
            let (a, b) = (port(), port());
            let serving = format!("{SERVE}{a}");
            let args = ["launched::the_engine", "--exact", &*serving];
            let a = format!("127.0.0.1:{a}");
            let b = format!("127.0.0.1:{b}");
            let model = |name: &str, at: &str, launch: Launch| {
                let backend = Backend::url(&format!("http://{at}")).engine(Engine::LlamaCpp);
                Model::new(name).backend(backend.launch(launch.exclusive_group("gpu")))
            };
            let grant = Grant::builder("one program").run(program());
            let grant = grant.connect(&a).connect(&b).build().unwrap();
            let runs = Launch::command(program().to_str().unwrap()).args(args);
            let refused = Launch::command("/a/program/that/no/rule/names");
            let g = grant.scope(|| async {
                let g = Gateway::builder().model(model("m", &a, runs));
                g.model(model("b", &b, refused)).build().unwrap()
            });
            let g = g.await;
            let (status, _, first) = chat(&g).await;
            assert_eq!(status, 200, "{first}");
            let (_, code, text) = chat_with(&g, "b").await;
            assert_eq!(code, "GIONG-E4412", "{text}");
            assert!(text.contains("GIONG-E0053"), "{text}");
            // Nor does the client see which programs the grant allows.
            assert!(!text.contains(program().to_str().unwrap()), "{text}");
            let (status, _, again) = chat(&g).await;
            assert_eq!((status, again), (200, first));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_error_of_a_sealed_gateway_that_may_not_start_its_engine_is_a_refusal() {
        run(async {
            let backend = Backend::url("http://127.0.0.1:{port}");
            let backend = backend.launch(Launch::command(program().to_str().unwrap()));
            let g = Gateway::builder().model(Model::new("m").backend(backend));
            let built = nothing().scope(|| async { g.seal(true).build() }).await;
            let error = built.unwrap_err();
            assert!(is_refusal(&error), "{error}");
        });
    }

    #[test]
    fn an_engine_is_started_under_the_grants_of_the_gateway() {
        run(async {
            let mark = Mark::new("started");
            // Made outside any grant: a request that may ask the engine has it
            // started, with no rule for the program.
            let g = launching(&mark.0);
            let (_, code, text) = only(&url(&g)).scope(|| chat(&g)).await;
            assert_eq!(code, "GIONG-E4412", "{text}");
            assert!(text.contains("exited while starting"), "{text}");
            assert!(mark.taken());

            // Made under one, it starts no more than that lets it, whoever asks.
            // One without a rule for the engine's address would only learn that
            // it does not answer.
            let run = Grant::builder("no address").run(program());
            for grant in [nothing(), run.build().unwrap()] {
                let g = grant.scope(|| async { launching(&mark.0) }).await;
                let begun = std::time::Instant::now();
                let (_, code, text) = chat(&g).await;
                assert_eq!(code, "GIONG-E4412", "{text}");
                assert!(text.contains("GIONG-E0053"), "{text}");
                assert!(begun.elapsed() < Duration::from_secs(20), "{text}");
                assert!(!mark.taken());
            }
        });
    }
}

#[cfg(feature = "jobs")]
#[test]
fn a_run_of_jobs_stops_at_a_refusal_and_gives_no_job_up() {
    use giong_gateway::{Api, Job, Jobs};

    run(async {
        let (url, asked) = engine(200);
        for batch in [true, false] {
            let name = format!("giong-gateway-grants-{}-{batch}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            let backend = Backend::url(&url).engine(Engine::Anthropic).batch(batch);
            let jobs = Jobs::open(gateway([backend]), &dir).unwrap();
            let job = Job::new("one", "m", Api::Messages, r#"{"model":"m"}"#)
                .max_attempts(1)
                .finish_within(Duration::from_secs(24 * 3600))
                .provider_may_store(true);
            jobs.add(job).await.unwrap();
            let refused = nothing().scope(|| jobs.run(|_| Ok(()))).await.unwrap_err();
            assert!(is_refusal(&refused), "{refused}");
            assert_eq!(asked.chats.get(), 0);
            assert!(jobs.report().gave_up().is_empty());
            if !batch {
                let report = jobs.run(|_| Ok(())).await.unwrap();
                assert_eq!((report.accepted(), asked.chats.get()), (1, 1));
            }
            drop(jobs);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    });
}

/// A provider that the run may not ask takes no batch of its jobs.
#[cfg(feature = "jobs")]
#[test]
fn jobs_go_in_no_batch_of_a_provider_that_the_grant_of_the_run_refuses() {
    use giong_gateway::{Api, Job, Jobs};

    run(async {
        let ((one, not_asked), (two, asked)) = (engine(200), engine(200));
        let name = format!("giong-gateway-grants-batch-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let provider = Backend::url(&one).engine(Engine::Anthropic).batch(true);
        let g = gateway([provider, Backend::url(&two).engine(Engine::Anthropic)]);
        let jobs = Jobs::open(g, &dir).unwrap();
        let job = Job::new("one", "m", Api::Messages, r#"{"model":"m"}"#)
            .finish_within(Duration::from_secs(24 * 3600))
            .provider_may_store(true);
        jobs.add(job).await.unwrap();
        let done = only(&two).scope(|| jobs.run(|_| Ok(()))).await.unwrap();
        assert_eq!(done.accepted(), 1);
        assert_eq!((not_asked.chats.get(), asked.chats.get()), (0, 1));
        drop(jobs);
        std::fs::remove_dir_all(&dir).unwrap();
    });
}

#[cfg(feature = "jobs")]
#[test]
fn a_run_of_jobs_goes_through_with_the_engine_that_its_grant_allows() {
    use giong_gateway::{Api, Job, Jobs};

    run(async {
        let (one, not_asked) = engine(200);
        let (two, asked) = engine_at("127.0.0.1", 200, Duration::from_millis(20));
        let name = format!("giong-gateway-grants-two-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let g = gateway([Backend::url(&one), Backend::url(&two)]);
        let jobs = Jobs::open(g, &dir).unwrap();
        for n in 0..6 {
            let job = Job::new(n.to_string(), "m", Api::ChatCompletions, r#"{"model":"m"}"#);
            jobs.add(job.max_attempts(1)).await.unwrap();
        }
        let done = only(&two).scope(|| jobs.run(|_| Ok(()))).await.unwrap();
        assert_eq!(done.accepted(), 6);
        assert_eq!((not_asked.chats.get(), asked.chats.get()), (0, 6));
        drop(jobs);
        std::fs::remove_dir_all(&dir).unwrap();
    });
}
