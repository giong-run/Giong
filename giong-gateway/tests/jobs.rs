//! Runs of jobs (`Jobs`, cargo feature `jobs`) against a mock provider on
//! loopback: what is sent again and what is not, the folder, the cost, and
//! a trial of 100 made-up customer records whose process is killed three
//! times.
#![cfg(feature = "jobs")]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong_gateway::{
    Answer, Api, Backend, Engine, ErrorKind, Gateway, Job, Jobs, Lane, Model, Price, Tokens,
};
use giong_http::client::Client;
use giong_http::{Body, Request, Response, Server};
use giong_json::Value;

/// A folder of the test's own, removed when it ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("giong-jobs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Dir(dir)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("jobs.jsonl")).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run<F: Future<Output = ()>>(f: F) {
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(120), f)
            .await
            .expect("the test took over 120 s");
    });
}

/// A mock provider that answers each request with what `f` makes of it.
fn provider<F, Fut>(f: F) -> String
where
    F: Fn(String, Value) -> Fut + 'static,
    Fut: Future<Output = Response> + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let f = Rc::new(f);
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                let f = f.clone();
                async move {
                    if req.method() != "POST" {
                        return Response::json(r#"{"data":[]}"#);
                    }
                    let body = giong_json::parse_bytes(req.body()).expect("a JSON request");
                    f(req.path().to_owned(), body).await
                }
            })
            .await;
    });
    url
}

/// The mock's answer on the Messages API.
fn message(text: &str, t: Tokens) -> String {
    let mut quoted = String::new();
    giong_json::write_str(&mut quoted, text);
    format!(
        r#"{{"id":"msg_1","type":"message","role":"assistant","model":"m","content":[{{"type":"text","text":{quoted}}}],"stop_reason":"end_turn","usage":{{"input_tokens":{},"cache_creation_input_tokens":{},"cache_read_input_tokens":{},"output_tokens":{}}}}}"#,
        t.input, t.cache_write, t.cache_read, t.output
    )
}

fn tokens(input: u64, cache_write: u64, cache_read: u64, output: u64) -> Tokens {
    let mut t = Tokens::default();
    t.input = input;
    t.cache_write = cache_write;
    t.cache_read = cache_read;
    t.output = output;
    t
}

const PRICE: fn() -> Price = || Price::per_mtok(4.0, 20.0).cache(5.0, 0.2);

fn cost(t: Tokens) -> f64 {
    (t.input as f64 * 4.0
        + t.cache_write as f64 * 5.0
        + t.cache_read as f64 * 0.2
        + t.output as f64 * 20.0)
        / 1e6
}

fn gateway(url: &str, slots: u32) -> Gateway {
    Gateway::builder()
        .model(
            Model::new("extractor")
                .alias("other")
                .backend(Backend::url(url).engine(Engine::Anthropic).slots(slots))
                .price(PRICE()),
        )
        .build()
        .unwrap()
}

/// A request whose prompt is `text`, without a model.
fn ask(text: &str) -> String {
    format!(r#"{{"max_tokens":200,"messages":[{{"role":"user","content":"{text}"}}]}}"#)
}

fn prompt(body: &Value) -> String {
    body["messages"][0]["content"].as_str().unwrap().to_owned()
}

fn text_of(answer: &Answer) -> String {
    let v = giong_json::parse(answer.body()).unwrap();
    v["content"][0]["text"].as_str().unwrap().to_owned()
}

fn any(_: &Answer) -> Result<(), String> {
    Ok(())
}

#[test]
fn an_answer_not_accepted_is_asked_for_again_and_costs() {
    run(async {
        let dir = Dir::new("rejected");
        let calls = Rc::new(RefCell::new(Vec::new()));
        let seen = calls.clone();
        let url = provider(move |path, body| {
            seen.borrow_mut().push((path, body.clone()));
            async move { Response::json(message(&prompt(&body), tokens(100, 10, 1000, 5))) }
        });
        let jobs = Jobs::open(gateway(&url, 2), &dir.0).unwrap();
        for id in ["fine", "never", "once"] {
            let job = Job::new(
                id,
                "extractor",
                Api::Messages,
                ask(&format!("text of {id}")),
            );
            jobs.add(job).await.unwrap();
        }
        assert_eq!(jobs.report().waiting(), 3);
        assert_eq!(jobs.report().cost(), Some(0.0));
        assert_eq!(jobs.report().cost_per_accepted(), None);
        let attempts = RefCell::new(Vec::new());
        let report = jobs
            .run(|a| {
                assert_eq!(a.lane(), Lane::Realtime);
                assert_eq!(text_of(a), format!("text of {}", a.id()));
                attempts.borrow_mut().push((a.id().to_owned(), a.attempt()));
                match a.id() {
                    "fine" => Ok(()),
                    "once" if a.attempt() == 2 => Ok(()),
                    _ => Err(format!("no {} of {}", a.attempt(), a.id())),
                }
            })
            .await
            .unwrap();
        let mut attempts = attempts.into_inner();
        attempts.sort();
        let want = [
            ("fine", 1),
            ("never", 1),
            ("never", 2),
            ("never", 3),
            ("once", 1),
            ("once", 2),
        ];
        assert_eq!(attempts, want.map(|(id, n)| (id.to_owned(), n)));
        assert_eq!((report.accepted(), report.waiting()), (2, 0));
        assert_eq!(
            report.gave_up(),
            [("never".to_owned(), "no 3 of never".to_owned())]
        );
        let all = tokens(600, 60, 6000, 30);
        assert_eq!(report.tokens(Lane::Realtime), all);
        assert!((report.cost().unwrap() - cost(all)).abs() < 1e-12);
        assert!((report.cost_per_accepted().unwrap() - cost(all) / 2.0).abs() < 1e-12);
        for (path, body) in calls.borrow().iter() {
            assert_eq!(path, "/v1/messages");
            assert_eq!(body["model"], "extractor", "put in where the body had none");
        }

        // Another number of attempts gives the job more; the rest stays done.
        let more = Job::new("never", "extractor", Api::Messages, ask("text of never"));
        jobs.add(more.max_attempts(4)).await.unwrap();
        assert_eq!(jobs.report().waiting(), 1);
        let report = jobs.run(any).await.unwrap();
        assert_eq!((report.accepted(), report.gave_up().len()), (3, 0));
        assert_eq!(calls.borrow().len(), 7);
    });
}

#[test]
fn every_api_and_an_answer_in_pieces() {
    run(async {
        let dir = Dir::new("apis");
        let url = provider(|path, _| async move {
            let body = match path.as_str() {
                "/v1/messages" => message("hi", tokens(3, 0, 40, 1)),
                "/v1/chat/completions" => r#"{"choices":[],"usage":{"prompt_tokens":43,"prompt_tokens_details":{"cached_tokens":40},"completion_tokens":1}}"#.into(),
                "/v1/responses" => r#"{"output":[],"usage":{"input_tokens":43,"input_tokens_details":{"cached_tokens":40},"output_tokens":1}}"#.into(),
                other => panic!("{other}"),
            };
            // No length: chunked, as the providers answer.
            let (tx, pieces) = Body::channel();
            giong::spawn(async move {
                let (a, b) = body.split_at(body.len() / 2);
                tx.send(a.as_bytes().to_vec()).await.unwrap();
                tx.send(b.as_bytes().to_vec()).await.unwrap();
            });
            Response::new(200)
                .header("content-type", "application/json")
                .body(pieces)
        });
        let gateway = Gateway::builder()
            .model(Model::new("m").backend(Backend::url(&url)).price(PRICE()))
            .build()
            .unwrap();
        let jobs = Jobs::open(gateway.clone(), &dir.0).unwrap();
        for (id, api) in [
            ("a", Api::Messages),
            ("b", Api::ChatCompletions),
            ("c", Api::Responses),
        ] {
            jobs.add(Job::new(id, "m", api, "{}")).await.unwrap();
        }
        let report = jobs.run(any).await.unwrap();
        assert_eq!(report.accepted(), 3);
        assert_eq!(report.tokens(Lane::Realtime), tokens(9, 0, 120, 3));
        assert_eq!(gateway.status().models()[0].backends()[0].in_flight(), 0);

        // The same run seen by a gateway that has no price: tokens only.
        drop(jobs);
        let plain = Gateway::builder()
            .model(Model::new("m").backend(Backend::url(&url)))
            .build()
            .unwrap();
        let report = Jobs::open(plain, &dir.0).unwrap().report();
        assert_eq!(report.accepted(), 3);
        assert_eq!(report.tokens(Lane::Realtime), tokens(9, 0, 120, 3));
        assert_eq!((report.cost(), report.cost_per_accepted()), (None, None));
    });
}

#[test]
fn what_an_engine_calls_wrong_is_not_sent_again_and_a_limit_costs_no_attempt() {
    run(async {
        let dir = Dir::new("refused");
        let calls = Rc::new(RefCell::new(HashMap::<String, u32>::new()));
        let seen = calls.clone();
        let url = provider(move |_, body| {
            let text = prompt(&body);
            let n = {
                let mut seen = seen.borrow_mut();
                let n = seen.entry(text.clone()).or_default();
                *n += 1;
                *n
            };
            async move {
                match text.as_str() {
                    "wrong" => Response::new(400).body(r#"{"error":"max_tokens is too large"}"#),
                    "limited" if n <= 2 => Response::new(429).header("retry-after", "1").body("{}"),
                    "shaky" if n == 1 => Response::new(500).body("oops"),
                    _ => Response::json(message(&text, tokens(1, 0, 0, 1))),
                }
            }
        });
        let jobs = Jobs::open(gateway(&url, 1), &dir.0).unwrap();
        for text in ["wrong", "limited", "shaky", "fine"] {
            let job = Job::new(text, "extractor", Api::Messages, ask(text));
            jobs.add(job.max_attempts(if text == "limited" { 1 } else { 2 }))
                .await
                .unwrap();
        }
        let first_try = |a: &Answer| {
            // The two 429s were no attempts of its.
            assert!(a.id() != "limited" || a.attempt() == 1);
            Ok(())
        };
        let report = jobs.run(first_try).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (3, 0));
        let (id, why) = &report.gave_up()[0];
        assert_eq!(id, "wrong");
        assert!(
            why.contains("400") && why.contains("max_tokens is too large"),
            "{why}"
        );
        let calls = calls.borrow();
        let n = |text: &str| calls[text];
        assert_eq!(
            (n("wrong"), n("limited"), n("shaky"), n("fine")),
            (1, 3, 2, 1)
        );
        assert_eq!(report.tokens(Lane::Realtime), tokens(3, 0, 0, 3));
    });
}

#[test]
fn a_refused_key_ends_the_run_and_leaves_the_jobs() {
    run(async {
        let dir = Dir::new("key");
        let ok = Rc::new(Cell::new(false));
        let (known, calls) = (ok.clone(), Rc::new(Cell::new(0)));
        let seen = calls.clone();
        let url = provider(move |_, body| {
            let ok = known.get();
            seen.set(seen.get() + 1);
            async move {
                if ok {
                    Response::json(message(&prompt(&body), tokens(1, 0, 0, 1)))
                } else {
                    Response::new(401).body("{}")
                }
            }
        });
        let jobs = Jobs::open(gateway(&url, 1), &dir.0).unwrap();
        for i in 0..5 {
            let job = Job::new(format!("{i}"), "extractor", Api::Messages, ask("x"));
            jobs.add(job).await.unwrap();
        }
        let e = jobs.run(any).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UpstreamKeyRefused, "{e}");
        assert_eq!(calls.get(), 1, "no other job was tried");
        assert_eq!(jobs.report().waiting(), 5);
        drop(jobs);
        ok.set(true);
        let jobs = Jobs::open(gateway(&url, 1), &dir.0).unwrap();
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 5);
    });
}

#[test]
fn jobs_use_up_no_clients_rate_limit() {
    run(async {
        // The SHA-256 of "a" and "b"; no keys: all clients are one.
        for keys in [
            &[
                "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
                "3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d",
            ][..],
            &[],
        ] {
            let dir = Dir::new("limits");
            let url = provider(|_, body| async move {
                Response::json(message(&prompt(&body), tokens(1, 0, 0, 1)))
            });
            let model = Model::new("extractor")
                .backend(Backend::url(&url).engine(Engine::Anthropic).slots(4))
                .rate_limit(3, 0);
            let mut gateway = Gateway::builder().model(model);
            for key in keys {
                gateway = gateway.api_key_sha256(key);
            }
            let gateway = gateway.build().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let front = format!("http://{}/v1/messages", listener.local_addr().unwrap());
            let served = gateway.clone();
            giong::spawn(async move { Server::new().serve(listener, served).await });

            let jobs = Rc::new(Jobs::open(gateway, &dir.0).unwrap());
            for i in 0..5 {
                let job = Job::new(format!("{i}"), "extractor", Api::Messages, ask("x"));
                jobs.add(job).await.unwrap();
            }
            let going = {
                let jobs = jobs.clone();
                giong::spawn(async move { jobs.run(any).await })
            };
            while jobs.report().accepted() < 3 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            // The jobs have used their minute; the first client has all of its own.
            let client = Client::new();
            let body = ask("y").replacen('{', "{\"model\":\"extractor\",", 1);
            for (n, want) in [200, 200, 200, 429].into_iter().enumerate() {
                let r = client
                    .post(&front)
                    .header("x-api-key", "a")
                    .body(body.clone())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), want, "request {n}");
            }
            assert_eq!(jobs.report().accepted(), 3, "the limit holds for jobs too");
            going.abort();
            let _ = going.await;
        }
    });
}

#[test]
fn a_job_is_checked_and_added_once() {
    run(async {
        let dir = Dir::new("add");
        let jobs = Jobs::open(gateway("http://127.0.0.1:9", 1), &dir.0).unwrap();
        let job = |id: &str, model: &str, body: &str| Job::new(id, model, Api::Messages, body);
        let body = ask("x");
        jobs.add(job("a", "extractor", &body)).await.unwrap();
        let log = dir.log();
        jobs.add(job("a", "extractor", &body)).await.unwrap();
        assert_eq!(dir.log(), log, "the same again changes nothing");
        for other in [
            job("a", "extractor", &ask("y")),
            job("a", "other", &body),
            Job::new("a", "extractor", Api::ChatCompletions, body.clone()),
        ] {
            let e = jobs.add(other).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::JobChanged, "{e}");
        }
        for (id, body, why) in [
            ("", body.as_str(), "ID is empty"),
            ("b", "[]", "not a JSON object"),
            ("b", r#"{"stream":true}"#, "stream"),
            ("b", r#"{"model":"gpt"}"#, "names the model"),
            (
                "b",
                &format!(r#"{{"x":"{}"}}"#, "y".repeat(16 << 20)),
                "max_body",
            ),
        ] {
            let e = jobs.add(job(id, "extractor", body)).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::BadRequest);
            assert!(e.detail().contains(why), "{e}");
        }
        let e = jobs.add(job("b", "nobody", &body)).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnknownModel);
        assert_eq!(dir.log(), log);
        jobs.add(job("b", "extractor", " { } ")).await.unwrap();
        assert!(
            dir.log().contains(r#"" {\"model\":\"extractor\" } ""#),
            "{}",
            dir.log()
        );
    });
}

#[test]
fn a_folder_is_open_once_and_a_cut_line_is_dropped() {
    run(async {
        let dir = Dir::new("folder");
        let open = || Jobs::open(gateway("http://127.0.0.1:9", 1), &dir.0);
        let jobs = open().unwrap();
        for id in ["a", "b"] {
            let job = Job::new(id, "extractor", Api::Messages, ask("x"));
            jobs.add(job).await.unwrap();
        }
        let e = open().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::JobLogUnavailable);
        assert!(e.detail().contains("open already"), "{e}");
        drop(jobs);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.0), 0o700);
            assert_eq!(mode(&dir.0.join("jobs.jsonl")), 0o600);
        }

        // A crash in the middle of a line, at every byte of it.
        let path = dir.0.join("jobs.jsonl");
        let whole = std::fs::read(&path).unwrap();
        let last = whole[..whole.len() - 1]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap()
            + 1;
        for cut in [0, 5, 14, last, last + 1, whole.len() - 1] {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let jobs = open().unwrap();
            assert_eq!(
                jobs.report().waiting(),
                usize::from(cut >= last),
                "cut at {cut}"
            );
            drop(jobs);
            let kept = std::fs::read(&path).unwrap();
            assert_eq!(
                kept,
                whole[..if cut >= last { last } else { 17 }],
                "cut at {cut}"
            );
            assert_eq!(kept.last(), Some(&b'\n'));
        }

        // What is not a log of ours, or is damaged, is left as it is.
        let damaged = [&whole[..last], b"{\"event\":\"accepted\",\"id\":\"zz\"}\n"].concat();
        for other in [&b"precious\n"[..], b"precious", &damaged] {
            std::fs::write(&path, other).unwrap();
            let e = open().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::JobLogUnavailable, "{e}");
            assert_eq!(std::fs::read(&path).unwrap(), other);
        }
    });
}

#[test]
fn a_run_cut_off_goes_on_and_an_answer_is_paid_for_once() {
    run(async {
        let dir = Dir::new("dropped");
        let hold = Rc::new(Cell::new(true));
        let calls = Rc::new(Cell::new(0));
        let (held, seen) = (hold.clone(), calls.clone());
        let url = provider(move |_, body| {
            seen.set(seen.get() + 1);
            let hold = held.get();
            async move {
                if hold {
                    std::future::pending::<()>().await;
                }
                Response::json(message(&prompt(&body), tokens(1, 0, 0, 1)))
            }
        });
        let gateway = gateway(&url, 3);
        let jobs = Rc::new(Jobs::open(gateway.clone(), &dir.0).unwrap());
        for i in 0..5 {
            let job = Job::new(format!("{i}"), "extractor", Api::Messages, ask("x"));
            jobs.add(job).await.unwrap();
        }
        // Dropped with three requests in flight.
        let run = {
            let jobs = jobs.clone();
            giong::spawn(async move { jobs.run(any).await })
        };
        while calls.get() < 3 {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        assert_eq!(gateway.status().models()[0].backends()[0].in_flight(), 0);
        assert_eq!(jobs.report().waiting(), 5);
        hold.set(false);

        // The closure panics at the first answer: it is on the disk, and is
        // judged by the next run without being sent for again.
        let crash = {
            let jobs = jobs.clone();
            giong::spawn(async move { jobs.run(|a| panic!("a bug at job {}", a.id())).await })
        };
        assert!(crash.await.unwrap_err().is_panic());
        let answered = |log: &str| log.matches("\"event\":\"answered\"").count();
        assert!(answered(&dir.log()) >= 1);
        let report = jobs.run(any).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (5, 0));
        let log = dir.log();
        assert_eq!(log.matches("\"event\":\"accepted\"").count(), 5);
        assert_eq!(answered(&log), 5, "no job was answered twice");
        let sent = calls.get();
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 5);
        assert_eq!(calls.get(), sent, "nothing was left to send");
    });
}

// ------------------------------------------------------------- the trial

const RECORDS: usize = 100;
const SLOTS: u32 = 8;

/// A made-up customer record: what the model reads, and what it should find.
struct Record {
    id: String,
    text: String,
    want: String,
}

/// The trial's records, always the same ones.
fn records() -> Vec<Record> {
    const FIRST: [&str; 8] = [
        "Lan", "Minh", "Sofia", "Jonas", "Amara", "Kenji", "Olga", "Tariq",
    ];
    const LAST: [&str; 8] = [
        "Tran", "Nguyen", "Rossi", "Berg", "Okoro", "Sato", "Ivanova", "Aziz",
    ];
    const CITY: [&str; 6] = ["Hanoi", "Turin", "Oslo", "Lagos", "Osaka", "Kazan"];
    const TOPIC: [(&str, &str); 4] = [
        ("billing", "was charged twice for one order"),
        ("delivery", "waits for a parcel that is a week late"),
        ("account", "cannot sign in after changing phones"),
        ("product", "got a lamp whose switch does not work"),
    ];
    // SplitMix64, from a fixed seed.
    let mut x = 20_261_223u64;
    let mut pick = |n: usize| {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    };
    (0..RECORDS)
        .map(|i| {
            let name = format!("{} {}", FIRST[pick(8)], LAST[pick(8)]);
            let (city, (topic, story), order) =
                (CITY[pick(6)], TOPIC[pick(4)], 10_000 + pick(90_000));
            Record {
                id: format!("record-{i:03}"),
                text: format!("Note {i}: {name} from {city} {story}. Order {order}."),
                want: format!(
                    r#"{{"name":"{name}","city":"{city}","order":{order},"topic":"{topic}"}}"#
                ),
            }
        })
        .collect()
}

/// Whether `answer` has the structure asked for and every field right.
fn check(answer: &Answer, want: &str) -> Result<(), String> {
    let got = giong_json::parse(&text_of(answer)).map_err(|e| e.to_string())?;
    let want = giong_json::parse(want).unwrap();
    if got == want {
        Ok(())
    } else {
        Err(format!("got {got:?}"))
    }
}

/// The process of the trial that is killed: adds the 100 records and runs
/// them. Started by the trial alone.
#[test]
#[ignore = "the trial starts it"]
fn trial_child() {
    let Ok(url) = std::env::var("GIONG_JOBS_URL") else {
        return;
    };
    let dir = std::env::var("GIONG_JOBS_DIR").unwrap();
    let stop_at: usize = std::env::var("GIONG_JOBS_STOP_AT")
        .unwrap()
        .parse()
        .unwrap();
    giong::block_on(async move {
        let jobs = Jobs::open(gateway(&url, SLOTS), dir).unwrap();
        let records = records();
        for (i, r) in records.iter().enumerate() {
            if i == stop_at {
                println!("\nstopped at {i}");
                std::future::pending::<()>().await;
            }
            jobs.add(Job::new(&r.id, "extractor", Api::Messages, ask(&r.text)))
                .await
                .unwrap();
        }
        let want: HashMap<_, _> = records.iter().map(|r| (r.id.as_str(), &r.want)).collect();
        jobs.run(|a| check(a, want[a.id()])).await.unwrap();
    });
}

/// What the trial's provider did.
#[derive(Default)]
struct Trial {
    /// Requests for each record, by its number.
    sent: HashMap<usize, u32>,
    /// What it charged, one entry for each request answered with a message.
    billed: Vec<Tokens>,
    /// Requests it is holding, when it holds them.
    held: usize,
    holding: bool,
    /// Records accepted before the last kill.
    done: HashSet<usize>,
    /// Requests for one of those.
    wasted: Vec<usize>,
}

/// The IDs the run in `dir` has as accepted: each may be there once.
fn accepted(dir: &Dir) -> HashSet<String> {
    let mut ids = HashSet::new();
    for line in dir
        .log()
        .split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
    {
        let v = giong_json::parse(line).unwrap();
        if v["event"] == "accepted" {
            let id = v["id"].as_str().unwrap().to_owned();
            assert!(ids.insert(id.clone()), "{id} was accepted twice");
        }
    }
    ids
}

#[test]
fn a_hundred_records_survive_three_kills() {
    run(async {
        let dir = Dir::new("trial");
        let state = Rc::new(RefCell::new(Trial::default()));
        let trial = state.clone();
        let wants: Vec<String> = records().into_iter().map(|r| r.want).collect();
        let url = provider(move |_, body| {
            let text = prompt(&body);
            assert!(!text.contains("record-"), "the ID stays here");
            let i: usize = text["Note ".len()..text.find(':').unwrap()]
                .parse()
                .unwrap();
            let mut s = trial.borrow_mut();
            if s.done.contains(&i) {
                s.wasted.push(i);
            }
            let n = s.sent.entry(i).or_default();
            *n += 1;
            let first = *n == 1;
            let hold = s.holding;
            s.held += usize::from(hold);
            drop(s);
            let trial = trial.clone();
            let want = wants[i].clone();
            async move {
                if hold {
                    std::future::pending::<()>().await;
                }
                // Not in the order they came.
                giong::time::sleep(Duration::from_millis((i * 7 % 11) as u64)).await;
                // Records 3, 23, ... fail once, 7, 27, ... meet a model
                // that is overloaded, 11, 31, ... get half an answer.
                match i % 20 {
                    3 if first => return Response::new(500).body("{}"),
                    7 if first => return Response::new(529).body("{}"),
                    _ => {}
                }
                let half = i % 20 == 11 && first;
                let mut s = trial.borrow_mut();
                // Each request is charged a sum of its own.
                let k = s.billed.len() as u64;
                let t = tokens(1000 + k, k % 3, 10 * k, 40 + k % 7);
                s.billed.push(t);
                let text = if half { &want[..want.len() / 2] } else { &want };
                Response::json(message(text, t))
            }
        });
        let child = |stop_at: usize| {
            Command::new(std::env::current_exe().unwrap())
                .args(["trial_child", "--exact", "--ignored", "--nocapture"])
                .env("GIONG_JOBS_URL", &url)
                .env("GIONG_JOBS_DIR", &dir.0)
                .env("GIONG_JOBS_STOP_AT", stop_at.to_string())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let until = |done: Box<dyn Fn(&Trial) -> bool>| {
            let state = state.clone();
            async move {
                while !done(&state.borrow()) {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            }
        };
        let numbers = |ids: HashSet<String>| -> HashSet<usize> {
            ids.iter()
                .map(|id| id["record-".len()..].parse().unwrap())
                .collect()
        };

        // Killed before anything is sent, with half the records added.
        let mut c = child(50);
        let out = c.stdout.take().unwrap();
        let line = giong::spawn_blocking(move || {
            BufReader::new(out)
                .lines()
                .map(Result::unwrap)
                .find(|l| l == "stopped at 50")
        });
        assert!(line.await.unwrap().is_some());
        c.kill().unwrap();
        c.wait().unwrap();
        assert!(state.borrow().sent.is_empty());

        // Killed with every slot's request at the provider, unanswered.
        let mut c = child(usize::MAX);
        until(Box::new(|s| s.billed.len() >= 20)).await;
        state.borrow_mut().holding = true;
        until(Box::new(|s| s.held == SLOTS as usize)).await;
        c.kill().unwrap();
        c.wait().unwrap();
        {
            let mut s = state.borrow_mut();
            s.holding = false;
            s.done = numbers(accepted(&dir));
            assert!(s.done.len() >= 10, "{}", s.done.len());
        }

        // Killed while answers come in.
        let before = state.borrow().billed.len();
        let mut c = child(usize::MAX);
        until(Box::new(move |s| s.billed.len() >= before + 30)).await;
        c.kill().unwrap();
        c.wait().unwrap();
        state.borrow_mut().done = numbers(accepted(&dir));

        // The rest, in this process.
        let jobs = Jobs::open(gateway(&url, SLOTS), &dir.0).unwrap();
        let records = records();
        for r in &records {
            jobs.add(Job::new(&r.id, "extractor", Api::Messages, ask(&r.text)))
                .await
                .unwrap();
        }
        let want: HashMap<_, _> = records.iter().map(|r| (r.id.as_str(), &r.want)).collect();
        let report = jobs.run(|a| check(a, want[a.id()])).await.unwrap();

        assert_eq!((report.accepted(), report.waiting()), (RECORDS, 0));
        assert_eq!(report.gave_up(), []);
        assert_eq!(accepted(&dir).len(), RECORDS);
        let s = state.borrow();
        assert_eq!(s.wasted, [0usize; 0], "accepted records were sent again");

        // The report has every token of every answer the run recorded, and
        // the provider charged for no other but those the kill cut off.
        let mut recorded = Vec::new();
        for line in dir.log().lines() {
            let v = giong_json::parse(line).unwrap();
            if v["event"] == "answered" {
                let n = |k: &str| v["tokens"][k].as_u64().unwrap();
                recorded.push(tokens(
                    n("input"),
                    n("cache_write"),
                    n("cache_read"),
                    n("output"),
                ));
            }
        }
        let lost: Vec<_> = s.billed.iter().filter(|t| !recorded.contains(t)).collect();
        assert!(
            lost.len() <= SLOTS as usize,
            "{} answers were lost",
            lost.len()
        );
        assert_eq!(recorded.len() + lost.len(), s.billed.len());
        let mut sum = Tokens::default();
        for t in &recorded {
            sum.input += t.input;
            sum.cache_write += t.cache_write;
            sum.cache_read += t.cache_read;
            sum.output += t.output;
        }
        assert_eq!(report.tokens(Lane::Realtime), sum);
        assert!((report.cost().unwrap() - cost(sum)).abs() < 1e-9);
        println!(
            "{} requests, {} answers charged, {} of them lost to the kills, {:.6} per accepted",
            s.sent.values().sum::<u32>(),
            s.billed.len(),
            lost.len(),
            report.cost_per_accepted().unwrap()
        );
    });
}
