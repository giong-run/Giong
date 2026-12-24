//! The batch lane of runs of jobs (`Jobs`, cargo feature `jobs`) against a
//! mock of Anthropic's Message Batches and OpenAI's Batch API on loopback: what goes in a batch,
//! what comes of each item, a batch canceled in time, one whose submission
//! came to an unknown end, and a trial of 100 made-up customer records whose
//! process is killed three times.
#![cfg(feature = "jobs")]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong_gateway::{Api, Backend, Engine, ErrorKind, Gateway, Job, Jobs, Lane, Model, Tokens};
use giong_http::{Body, Request, Response, Server};
use giong_json::Value;

mod jobs_common;
use jobs_common::{
    accepted, any, ask, check, completion, cost, message, prompt, records, run, text_of, tokens,
    Dir, PRICE, RECORDS,
};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// What the mock makes of one item.
#[derive(Clone)]
enum Outcome {
    Message(String, Tokens),
    Error(&'static str),
    Expired,
}

struct MockBatch {
    id: String,
    made: &'static str,
    /// The items' `custom_id`s and requests.
    items: Vec<(String, Value)>,
    results: Vec<String>,
    canceled: bool,
    ended: bool,
    expired: bool,
    /// OpenAI's: what the batch was made with, and its files.
    asked: Value,
    output: [String; 2],
    /// Whether a list had it, running: it ends before the next.
    listed: bool,
}

/// The provider: its batches, what it did, and how it behaves.
struct Mock {
    engine: Engine,
    /// OpenAI's files, by ID, and the most items a batch of its may have.
    files: RefCell<HashMap<String, String>>,
    room: Cell<usize>,
    /// The next file is answered with a 500.
    refuse_file: Cell<bool>,
    work: Box<dyn Fn(&Value) -> Outcome>,
    batches: RefCell<Vec<MockBatch>>,
    deleted: RefCell<Vec<String>>,
    realtime: RefCell<Vec<Value>>,
    billed: RefCell<Vec<(Lane, Tokens)>>,
    /// Every request but for the realtime ones, as "METHOD path".
    asked: RefCell<Vec<String>>,
    /// Statuses to answer the next submissions with, and whether the batch
    /// is made all the same.
    submits: RefCell<Vec<(u16, bool)>>,
    /// A batch asked for in vain: its ID, and the status and `retry-after`
    /// it is answered with.
    broken: RefCell<Option<(String, u16, &'static str)>>,
    /// Lists have no batch.
    unlisted: Cell<bool>,
    /// Batches do not end but by being canceled, and then only their first
    /// items were worked on.
    stuck_after: Cell<Option<usize>>,
    /// Submissions are taken and never answered.
    hold_submits: Cell<bool>,
    /// Results stop after this many lines.
    hold_results: Cell<Option<usize>>,
    /// The next results end after this many lines, as if that was all.
    cut_results: Cell<Option<usize>>,
    held: Cell<usize>,
    /// Batches read nothing from the prompt cache.
    no_cache_in_batches: Cell<bool>,
}

impl Mock {
    fn new(work: impl Fn(&Value) -> Outcome + 'static) -> Rc<Mock> {
        Mock::of(Engine::Anthropic, work)
    }

    fn of(engine: Engine, work: impl Fn(&Value) -> Outcome + 'static) -> Rc<Mock> {
        Rc::new(Mock {
            engine,
            files: RefCell::default(),
            room: Cell::new(usize::MAX),
            refuse_file: Cell::new(false),
            work: Box::new(work),
            batches: RefCell::default(),
            deleted: RefCell::default(),
            realtime: RefCell::default(),
            billed: RefCell::default(),
            asked: RefCell::default(),
            submits: RefCell::default(),
            broken: RefCell::default(),
            unlisted: Cell::new(false),
            stuck_after: Cell::new(None),
            hold_submits: Cell::new(false),
            hold_results: Cell::new(None),
            cut_results: Cell::new(None),
            held: Cell::new(0),
            no_cache_in_batches: Cell::new(false),
        })
    }

    /// Answers every prompt with itself.
    fn echo() -> Rc<Mock> {
        Mock::new(|req| Outcome::Message(prompt(req), tokens(100, 0, 0, 10)))
    }

    fn serve(self: &Rc<Mock>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mock = self.clone();
        giong::spawn(async move {
            Server::new()
                .max_body_size(64 << 20)
                .serve(listener, move |req: Request| {
                    let mock = mock.clone();
                    async move { mock.answer(req).await }
                })
                .await;
        });
        url
    }

    fn asked(&self, what: &str) -> usize {
        let asked = self.asked.borrow();
        asked.iter().filter(|a| a.starts_with(what)).count()
    }

    /// The prompts of the batches made, one list a batch.
    fn prompts(&self) -> Vec<Vec<String>> {
        let batches = self.batches.borrow();
        let of = |b: &MockBatch| b.items.iter().map(|(_, r)| prompt(r)).collect();
        batches.iter().map(of).collect()
    }

    fn add(&self, made: &'static str, items: Vec<(String, Value)>) -> String {
        let mut batches = self.batches.borrow_mut();
        let id = format!("msgbatch_{}", batches.len());
        batches.push(MockBatch {
            id: id.clone(),
            made,
            items,
            results: Vec::new(),
            canceled: false,
            ended: false,
            expired: false,
            asked: Value::Null,
            output: Default::default(),
            listed: false,
        });
        id
    }

    /// What an answer in a batch is charged for.
    fn bill(&self, mut t: Tokens) -> Tokens {
        if self.no_cache_in_batches.get() {
            t = tokens(t.input + t.cache_write + t.cache_read, 0, 0, t.output);
        }
        self.billed.borrow_mut().push((Lane::Batch, t));
        t
    }

    /// Works on the items of `b`, all of them or the first ones.
    fn finish(&self, b: &mut MockBatch, worked_on: usize) {
        b.ended = true;
        if self.engine == Engine::OpenAi {
            return self.finish_openai(b, worked_on);
        }
        for (i, (id, request)) in b.items.iter().enumerate() {
            let result = if i >= worked_on {
                r#"{"type":"canceled"}"#.to_owned()
            } else {
                match (self.work)(request) {
                    Outcome::Message(text, t) => {
                        let t = self.bill(t);
                        format!(r#"{{"type":"succeeded","message":{}}}"#, message(&text, t))
                    }
                    Outcome::Error(kind) => format!(
                        r#"{{"type":"errored","error":{{"type":"error","error":{{"type":"{kind}","message":"about it"}}}}}}"#
                    ),
                    Outcome::Expired => r#"{"type":"expired"}"#.to_owned(),
                }
            };
            b.results
                .push(format!(r#"{{"custom_id":"{id}","result":{result}}}"#));
        }
        // Not in the order they came.
        b.results.reverse();
    }

    fn describe(b: &MockBatch) -> String {
        let n = b.items.len();
        let (running, done) = if b.ended { (0, n) } else { (n, 0) };
        let status = match (b.ended, b.canceled) {
            (true, _) => "ended",
            (_, true) => "canceling",
            _ => "in_progress",
        };
        let canceled = if b.canceled {
            "\"2999-01-01T00:00:01Z\""
        } else {
            "null"
        };
        format!(
            r#"{{"id":"{}","type":"message_batch","processing_status":"{status}","request_counts":{{"processing":{running},"succeeded":{done},"errored":0,"canceled":0,"expired":0}},"created_at":"{}","cancel_initiated_at":{canceled}}}"#,
            b.id, b.made
        )
    }

    async fn answer(self: Rc<Mock>, req: Request) -> Response {
        let (method, path) = (req.method().to_owned(), req.path().to_owned());
        if path == "/v1/models" {
            return Response::json(r#"{"data":[]}"#);
        }
        if path == "/v1/messages" || path == "/v1/chat/completions" {
            if self.hold_submits.get() && self.held.get() > 0 {
                // While a submission is held, nothing else gets through.
                std::future::pending::<()>().await;
            }
            let body = giong_json::parse_bytes(req.body()).unwrap();
            let made = (self.work)(&body);
            self.realtime.borrow_mut().push(body);
            return match made {
                Outcome::Message(text, t) => {
                    self.billed.borrow_mut().push((Lane::Realtime, t));
                    Response::json(if self.engine == Engine::OpenAi {
                        completion(&text, t)
                    } else {
                        message(&text, t)
                    })
                }
                _ => Response::new(500).body("{}"),
            };
        }
        if self.engine == Engine::OpenAi {
            return self.answer_openai(req).await;
        }
        assert_eq!(req.header_str("x-api-key"), Some("sk-test"));
        assert_eq!(req.header_str("anthropic-version"), Some("2023-06-01"));
        self.asked.borrow_mut().push(format!("{method} {path}"));
        let rest = path
            .strip_prefix("/v1/messages/batches")
            .expect("a batch path");
        if rest.is_empty() && method == "POST" {
            return self.submit(req.body()).await;
        }
        if rest.is_empty() && self.unlisted.get() {
            return Response::json(r#"{"data":[],"has_more":false}"#);
        }
        if rest.is_empty() {
            if self.stuck_after.get().is_none() {
                for b in self.batches.borrow_mut().iter_mut().filter(|b| !b.ended) {
                    if std::mem::replace(&mut b.listed, true) {
                        self.finish(b, usize::MAX);
                    }
                }
            }
            let mut all: Vec<String> = self.batches.borrow().iter().map(Mock::describe).collect();
            all.reverse();
            // Two a page.
            let after = req.query().and_then(|q| q.split_once("after_id=msgbatch_"));
            let skip = match after {
                Some((_, n)) => all.len() - n.parse::<usize>().unwrap(),
                None => 0,
            };
            let more = all.len() > skip + 2;
            let page: Vec<_> = all.into_iter().skip(skip).take(2).collect();
            let last = page.last().and_then(|b| {
                giong_json::parse(b).unwrap()["id"]
                    .as_str()
                    .map(str::to_owned)
            });
            return Response::json(format!(
                r#"{{"data":[{}],"has_more":{more},"last_id":"{}"}}"#,
                page.join(","),
                last.unwrap_or_default()
            ));
        }
        let mut parts = rest[1..].split('/');
        let (id, what) = (parts.next().unwrap(), parts.next());
        if self.deleted.borrow().iter().any(|d| d == id) {
            return Response::new(404).body("{}");
        }
        if let Some((_, status, after)) = self.broken.borrow().as_ref().filter(|b| b.0 == id) {
            return Response::new(*status)
                .header("retry-after", *after)
                .body("out of order");
        }
        let mut batches = self.batches.borrow_mut();
        let Some(b) = batches.iter_mut().find(|b| b.id == id) else {
            return Response::new(404).body("{}");
        };
        match (method.as_str(), what) {
            ("GET", None) => {
                match self.stuck_after.get() {
                    Some(n) if b.canceled && !b.ended => self.finish(b, n),
                    None if !b.ended => self.finish(b, usize::MAX),
                    _ => {}
                }
                Response::json(Mock::describe(b))
            }
            ("POST", Some("cancel")) => {
                b.canceled = true;
                Response::json(Mock::describe(b))
            }
            ("GET", Some("results")) => {
                assert!(b.ended);
                let mut lines = b.results.clone();
                if let Some(n) = self.cut_results.take() {
                    lines.truncate(n);
                }
                drop(batches);
                let (tx, body) = Body::channel();
                giong::spawn(async move {
                    for (i, line) in lines.iter().enumerate() {
                        if self.hold_results.get() == Some(i) {
                            self.held.set(self.held.get() + 1);
                            std::future::pending::<()>().await;
                        }
                        // In pieces that are not lines.
                        let line = format!("{line}\n");
                        let (a, b) = line.as_bytes().split_at(i % line.len());
                        for piece in [a, b] {
                            if tx.send(piece.to_vec()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
                Response::new(200).body(body)
            }
            ("DELETE", None) => {
                assert!(b.ended, "a running batch cannot be deleted");
                self.deleted.borrow_mut().push(id.to_owned());
                Response::json("{}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// Works on the items of `b` as OpenAI does: answers in one file, errors
    /// in another, and nothing about items a cancellation cut off.
    fn finish_openai(&self, b: &mut MockBatch, worked_on: usize) {
        let mut files = [String::new(), String::new()];
        for (id, request) in b.items.iter().take(worked_on).rev() {
            let (file, rest) = match (self.work)(request) {
                Outcome::Message(text, t) => {
                    let body = completion(&text, self.bill(t));
                    (
                        0,
                        format!(
                            r#""response":{{"status_code":200,"request_id":"r","body":{body}}},"error":null"#
                        ),
                    )
                }
                Outcome::Error(kind) => {
                    let status = if kind == "invalid_request_error" {
                        400
                    } else {
                        500
                    };
                    (
                        1,
                        format!(
                            r#""response":{{"status_code":{status},"request_id":"r","body":{{"error":{{"message":"about it"}}}}}},"error":null"#
                        ),
                    )
                }
                Outcome::Expired => {
                    b.expired = true;
                    (
                        1,
                        r#""response":null,"error":{"code":"batch_expired","message":"too late"}"#
                            .to_owned(),
                    )
                }
            };
            files[file].push_str(&format!(
                "{{\"id\":\"batch_req_1\",\"custom_id\":\"{id}\",{rest}}}\n"
            ));
        }
        for (i, text) in files.into_iter().enumerate().filter(|(_, f)| !f.is_empty()) {
            let id = self.keep(text);
            b.output[i] = format!("\"{id}\"");
        }
    }

    fn keep(&self, text: String) -> String {
        let id = format!(
            "file-{}",
            self.asked.borrow().len() * 10 + self.files.borrow().len()
        );
        assert!(self.files.borrow_mut().insert(id.clone(), text).is_none());
        id
    }

    fn describe_openai(&self, b: &MockBatch) -> String {
        let status = match (b.ended, b.canceled) {
            _ if b.items.len() > self.room.get() => "failed",
            (true, true) => "cancelled",
            (true, _) if b.expired => "expired",
            (true, _) => "completed",
            (_, true) => "cancelling",
            _ => "in_progress",
        };
        let or_null = |s: &str| {
            if s.is_empty() {
                "null".to_owned()
            } else {
                s.to_owned()
            }
        };
        let made = if b.made.starts_with("2999") {
            32_472_144_000u64
        } else {
            978_307_200
        };
        format!(
            r#"{{"id":"{}","object":"batch","status":"{status}","created_at":{made},"input_file_id":{},"output_file_id":{},"error_file_id":{},"metadata":{},"errors":{{"object":"list","data":[{{"code":"token_limit_exceeded","message":"full","line":null}}]}}}}"#,
            b.id,
            giong_json::to_string(b.asked.get("input_file_id").unwrap_or(&Value::Null)),
            or_null(&b.output[0]),
            or_null(&b.output[1]),
            giong_json::to_string(b.asked.get("metadata").unwrap_or(&Value::Null)),
        )
    }

    async fn answer_openai(self: Rc<Mock>, req: Request) -> Response {
        assert_eq!(req.header_str("authorization"), Some("Bearer sk-test"));
        assert_eq!(req.header_str("x-api-key"), None);
        let (method, path) = (req.method().to_owned(), req.path().to_owned());
        self.asked.borrow_mut().push(format!("{method} {path}"));
        let parts: Vec<&str> = path["/v1/".len()..].split('/').collect();
        let missing = || Response::new(404).body("{}");
        match (method.as_str(), parts.as_slice()) {
            ("POST", ["files"]) if self.refuse_file.take() => Response::new(500).body("{}"),
            ("POST", ["files"]) => {
                let kind = req.header_str("content-type").unwrap();
                let boundary = kind.strip_prefix("multipart/form-data; boundary=").unwrap();
                let body = std::str::from_utf8(req.body()).unwrap();
                let end = format!("\r\n--{boundary}--\r\n");
                let parts = body.strip_suffix(end.as_str()).unwrap();
                let parts: Vec<_> = parts.split(&format!("--{boundary}\r\n")).collect();
                assert_eq!(parts[0], "");
                assert!(parts[1].contains("name=\"purpose\"\r\n\r\nbatch\r\n"));
                let file = parts.last().unwrap();
                assert!(file.contains("name=\"file\"; filename=\"giong-"));
                let (_, lines) = file.split_once("\r\n\r\n").unwrap();
                let id = self.keep(lines.to_owned());
                Response::json(format!("{{\"id\":\"{id}\",\"object\":\"file\"}}"))
            }
            ("POST", ["batches"]) => {
                let asked = giong_json::parse_bytes(req.body()).unwrap();
                assert_eq!(asked["completion_window"], "24h");
                let file = self.files.borrow()[asked["input_file_id"].as_str().unwrap()].clone();
                let items = file.lines().map(|line| {
                    let v = giong_json::parse(line).unwrap();
                    assert_eq!(
                        (&v["method"], &v["url"]),
                        (&"POST".into(), &asked["endpoint"])
                    );
                    (
                        v["custom_id"].as_str().unwrap().to_owned(),
                        v["body"].clone(),
                    )
                });
                let items = items.collect();
                let (status, made) = self.submits.borrow_mut().pop().unwrap_or((200, true));
                if made {
                    self.add("2999-01-01T00:00:00Z", items);
                    self.batches.borrow_mut().last_mut().unwrap().asked = asked;
                }
                if self.hold_submits.get() {
                    self.held.set(self.held.get() + 1);
                    std::future::pending::<()>().await;
                }
                if status == 200 {
                    let batches = self.batches.borrow();
                    Response::json(self.describe_openai(batches.last().unwrap()))
                } else {
                    Response::new(status).body(r#"{"error":{"message":"not today"}}"#)
                }
            }
            ("GET", ["batches"]) => {
                let batches = self.batches.borrow();
                let all: Vec<_> = batches
                    .iter()
                    .rev()
                    .map(|b| self.describe_openai(b))
                    .collect();
                Response::json(format!(
                    r#"{{"data":[{}],"has_more":false}}"#,
                    all.join(",")
                ))
            }
            (_, ["batches", id, rest @ ..]) => {
                let mut batches = self.batches.borrow_mut();
                let Some(b) = batches.iter_mut().find(|b| b.id == *id) else {
                    return missing();
                };
                match (rest, self.stuck_after.get()) {
                    (["cancel"], _) => b.canceled = true,
                    _ if b.ended || b.items.len() > self.room.get() => {}
                    (_, Some(n)) if b.canceled => self.finish(b, n),
                    (_, None) => self.finish(b, usize::MAX),
                    _ => {}
                }
                Response::json(self.describe_openai(b))
            }
            ("GET", ["files", id, "content"]) => {
                let Some(text) = self.files.borrow().get(*id).cloned() else {
                    return missing();
                };
                let hold = self.hold_results.get();
                let (tx, body) = Body::channel();
                giong::spawn(async move {
                    for (i, line) in text.split_inclusive('\n').enumerate() {
                        if hold == Some(i) {
                            self.held.set(self.held.get() + 1);
                            std::future::pending::<()>().await;
                        }
                        if tx.send(line.as_bytes().to_vec()).await.is_err() {
                            return;
                        }
                    }
                });
                Response::new(200).body(body)
            }
            ("DELETE", ["files", id]) => match self.files.borrow_mut().remove(*id) {
                Some(_) => Response::json("{}"),
                None => missing(),
            },
            other => panic!("{other:?}"),
        }
    }

    async fn submit(&self, body: &[u8]) -> Response {
        let body = giong_json::parse_bytes(body).unwrap();
        let items: Vec<(String, Value)> = body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["custom_id"].as_str().unwrap().to_owned(),
                    r["params"].clone(),
                )
            })
            .collect();
        let ids: HashSet<_> = items.iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), items.len(), "every custom_id is unique");
        for (id, _) in &items {
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            assert!(id.len() <= 64 && id.chars().all(plain), "{id}");
        }
        let planned = self.submits.borrow_mut().pop();
        let (status, made) = planned.unwrap_or((200, true));
        let id = made.then(|| self.add("2999-01-01T00:00:00Z", items));
        if self.hold_submits.get() {
            self.held.set(self.held.get() + 1);
            std::future::pending::<()>().await;
        }
        match id {
            Some(id) if status == 200 => {
                let batches = self.batches.borrow();
                Response::json(Mock::describe(batches.iter().find(|b| b.id == id).unwrap()))
            }
            _ => Response::new(status)
                .header("retry-after", "1")
                .body(r#"{"error":{"message":"not today"}}"#),
        }
    }
}

fn model(engine: Engine, url: &str) -> Model {
    Model::new("extractor").price(PRICE()).backend(
        Backend::url(url)
            .engine(engine)
            .engine_model("claude-test")
            .api_key("sk-test")
            .slots(4)
            .batch(true),
    )
}

fn gateway(url: &str) -> Gateway {
    gateway_to(Engine::Anthropic, url)
}

fn gateway_to(engine: Engine, url: &str) -> Gateway {
    Gateway::builder()
        .model(model(engine, url))
        .build()
        .unwrap()
}

fn job(id: &str, text: &str) -> Job {
    Job::new(id, "extractor", Api::Messages, ask(text))
        .finish_within(DAY)
        .provider_may_store(true)
}

/// `job` in the API of `engine`'s batches.
fn job_to(engine: Engine, id: &str, text: &str) -> Job {
    if engine == Engine::Anthropic {
        return job(id, text);
    }
    Job::new(id, "extractor", Api::ChatCompletions, ask(text))
        .finish_within(DAY)
        .provider_may_store(true)
}

/// The run's log with the times of its lines moved `by` seconds back.
fn move_back(dir: &Dir, by: u64) {
    let mut log = String::new();
    for line in dir.log().lines() {
        let mut v = giong_json::parse(line).unwrap();
        if let Some(at) = v.get("at").and_then(Value::as_u64) {
            v["at"] = Value::from(at - by);
        }
        log.push_str(&giong_json::to_string(&v));
        log.push('\n');
    }
    std::fs::write(dir.0.join("jobs.jsonl"), log).unwrap();
}

async fn until(what: impl Fn() -> bool) {
    while !what() {
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

#[test]
fn jobs_that_may_wait_and_be_stored_go_in_a_batch_at_its_price() {
    run(async {
        let dir = Dir::new("lanes");
        let mock = Mock::new(|req| match prompt(req).as_str() {
            "wrong" => Outcome::Error("invalid_request_error"),
            text => Outcome::Message(text.to_owned(), tokens(1000, 10, 100, 50)),
        });
        let url = mock.serve();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        for j in [
            job("secret-id-1", "fine"),
            job("secret-id-2", "again"),
            job("secret-id-3", "wrong"),
            job("now", "now").finish_within(Duration::ZERO),
            job("soon", "soon").finish_within(Duration::from_secs(7000)),
            job("private", "private").provider_may_store(false),
            // The provider's batches take its own API alone.
            Job::new("openai", "extractor", Api::ChatCompletions, ask("openai"))
                .finish_within(DAY)
                .provider_may_store(true),
        ] {
            jobs.add(j).await.unwrap();
        }
        let log = dir.log();
        jobs.add(job("secret-id-1", "fine")).await.unwrap();
        assert_eq!(dir.log(), log, "the same again changes nothing");
        let lanes = RefCell::new(HashMap::new());
        let report = jobs
            .run(|a| {
                lanes
                    .borrow_mut()
                    .insert(a.id().to_owned(), (a.lane(), a.attempt()));
                match (text_of(a).as_str(), a.attempt()) {
                    ("again", 1) => Err("once more".into()),
                    _ => Ok(()),
                }
            })
            .await
            .unwrap();
        assert_eq!((report.accepted(), report.waiting()), (6, 0));
        let (id, why) = &report.gave_up()[0];
        assert_eq!(id, "secret-id-3");
        assert!(why.contains("invalid_request_error: about it"), "{why}");
        let lanes = lanes.into_inner();
        for (id, want) in [
            ("secret-id-1", (Lane::Batch, 1)),
            ("secret-id-2", (Lane::Batch, 2)),
            ("now", (Lane::Realtime, 1)),
            ("soon", (Lane::Realtime, 1)),
            ("private", (Lane::Realtime, 1)),
            ("openai", (Lane::Realtime, 1)),
        ] {
            assert_eq!(lanes[id], want, "{id}");
        }
        assert_eq!(
            mock.prompts(),
            [vec!["fine", "again", "wrong"], vec!["again"]]
        );
        for b in mock.batches.borrow().iter() {
            for (id, request) in &b.items {
                assert!(!id.contains("secret"), "the ID stays here");
                assert_eq!(request["model"], "claude-test");
            }
        }
        assert_eq!(mock.deleted.borrow().len(), 2, "nothing is left there");

        let batch = tokens(3000, 30, 300, 150);
        let realtime = tokens(4000, 40, 400, 200);
        assert_eq!(report.tokens(Lane::Batch), batch);
        assert_eq!(report.tokens(Lane::Realtime), realtime);
        let want = cost(realtime) + cost(batch) / 2.0;
        assert!((report.cost().unwrap() - want).abs() < 1e-12);

        // Another start of the program finds nothing to do.
        let asked = mock.asked.borrow().len();
        drop(jobs);
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 6);
        assert_eq!(mock.asked.borrow().len(), asked);
    });
}

#[test]
fn an_item_not_worked_on_uses_no_attempt_and_one_that_failed_does() {
    run(async {
        let dir = Dir::new("items");
        let seen = RefCell::new(HashMap::<String, u32>::new());
        let mock = Mock::new(move |req| {
            let text = prompt(req);
            let mut seen = seen.borrow_mut();
            let n = seen.entry(text.clone()).or_default();
            *n += 1;
            match (text.as_str(), *n) {
                ("late", 1 | 2) => Outcome::Expired,
                ("shaky" | "broken", 1) => Outcome::Error("api_error"),
                _ => Outcome::Message(text, tokens(1, 0, 0, 1)),
            }
        });
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        jobs.add(job("a", "late").max_attempts(1)).await.unwrap();
        jobs.add(job("b", "shaky").max_attempts(2)).await.unwrap();
        jobs.add(job("c", "broken").max_attempts(1)).await.unwrap();
        let report = jobs.run(any).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (2, 0));
        assert_eq!(report.gave_up()[0].0, "c");
        assert!(report.gave_up()[0].1.contains("api_error"));
        assert_eq!(mock.prompts().len(), 3);
        assert!(mock.realtime.borrow().is_empty());
    });
}

#[test]
fn results_cut_short_are_asked_for_again() {
    run(async {
        let dir = Dir::new("cut-results");
        let mock = Mock::echo();
        mock.cut_results.set(Some(1));
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        for id in ["a", "b", "c"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        let judged = Cell::new(0);
        let accept = |_: &_| {
            judged.set(judged.get() + 1);
            Ok(())
        };
        assert_eq!(jobs.run(accept).await.unwrap().accepted(), 3);
        assert_eq!((judged.get(), mock.prompts().len()), (3, 1));
        assert_eq!(jobs.report().tokens(Lane::Batch), tokens(300, 0, 0, 30));
    });
}

#[test]
fn an_error_that_is_every_jobs_ends_the_run() {
    run(async {
        let dir = Dir::new("stop");
        let mock = Mock::new(|_| Outcome::Error("not_found_error"));
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        jobs.add(job("a", "x")).await.unwrap();
        jobs.add(job("b", "y")).await.unwrap();
        let e = jobs.run(any).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::EngineFailed);
        assert!(e.detail().contains("not_found_error"), "{e}");
        assert_eq!((jobs.report().waiting(), mock.prompts().len()), (2, 1));
    });
}

#[test]
fn a_batch_refused_leaves_the_jobs_and_a_limit_is_waited_for() {
    run(async {
        let dir = Dir::new("refused-batch");
        let mock = Mock::echo();
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        for id in ["a", "b"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        mock.submits.borrow_mut().push((400, false));
        let e = jobs.run(any).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BatchRefused, "{e}");
        assert!(
            e.detail().contains("400") && e.detail().contains("not today"),
            "{e}"
        );
        assert_eq!(jobs.report().waiting(), 2);
        mock.submits.borrow_mut().push((401, false));
        let e = jobs.run(any).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UpstreamKeyRefused, "{e}");
        assert!(
            !e.detail().contains("not today"),
            "its text may quote the key"
        );
        // Two that say that nothing was made: no search for a lost batch.
        mock.submits
            .borrow_mut()
            .extend([(429, false), (529, false)]);
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 2);
        assert_eq!(mock.prompts().len(), 1);
        let searched = mock
            .asked
            .borrow()
            .iter()
            .any(|a| a == "GET /v1/messages/batches");
        assert!(!searched);
    });
}

#[test]
fn a_batch_whose_time_is_up_is_canceled_and_the_rest_goes_realtime() {
    run(async {
        let dir = Dir::new("cutoff");
        let mock = Mock::echo();
        mock.stuck_after.set(Some(2));
        let url = mock.serve();
        let jobs = Rc::new(Jobs::open(gateway(&url), &dir.0).unwrap());
        for id in ["a", "b", "c", "d", "e"] {
            jobs.add(job(id, id).finish_within(Duration::from_secs(3 * 3600)))
                .await
                .unwrap();
        }
        let going = {
            let jobs = jobs.clone();
            giong::spawn(async move { jobs.run(any).await })
        };
        until(|| mock.asked("GET") >= 2).await;
        assert_eq!(
            mock.asked("POST /v1/messages/batches/"),
            0,
            "not canceled yet"
        );
        going.abort();
        assert!(going.await.unwrap_err().is_cancelled());
        assert_eq!(jobs.report().waiting(), 5);
        drop(jobs);

        // Two hours and 40 minutes later.
        move_back(&dir, 160 * 60);
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        let report = jobs.run(any).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (5, 0));
        assert_eq!(report.tokens(Lane::Batch), tokens(200, 0, 0, 20));
        assert_eq!(report.tokens(Lane::Realtime), tokens(300, 0, 0, 30));
        assert_eq!(mock.asked("POST /v1/messages/batches/msgbatch_0/cancel"), 1);
        assert_eq!(mock.prompts().len(), 1);
        assert_eq!(mock.deleted.borrow().len(), 1);
    });
}

#[test]
fn a_batch_whose_submission_got_no_answer_is_found_and_not_sent_twice() {
    run(async {
        let dir = Dir::new("lost");
        let mock = Mock::echo();
        // Batches of someone else: one of another size, one of the same,
        // and one from long ago with an ID of a later page.
        let theirs = |n: usize, tag: &str| -> Vec<(String, Value)> {
            let request = giong_json::parse(&ask("theirs")).unwrap();
            (0..n)
                .map(|i| (format!("{tag}-{i}"), request.clone()))
                .collect()
        };
        mock.add("2001-01-01T00:00:00Z", theirs(2, "old"));
        mock.add("2999-01-01T00:00:00Z", theirs(3, "x"));
        // Taken, and answered with a 500.
        mock.submits.borrow_mut().push((500, true));
        let url = mock.serve();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        for id in ["a", "b"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        for b in mock.batches.borrow_mut().iter_mut() {
            mock.finish(b, usize::MAX);
        }
        let ours = Rc::new(Cell::new(false));
        let (m, seen) = (mock.clone(), ours.clone());
        giong::spawn(async move {
            // Another of the same size that is not ours, made after it.
            until(|| m.batches.borrow().len() == 3).await;
            let request = giong_json::parse(&ask("theirs")).unwrap();
            m.add(
                "2999-01-01T00:00:00Z",
                vec![("y-0".into(), request.clone()), ("y-1".into(), request)],
            );
            seen.set(true);
        });
        let report = jobs.run(any).await.unwrap();
        assert!(ours.get());
        assert_eq!(report.accepted(), 2);
        assert_eq!(report.tokens(Lane::Batch), tokens(200, 0, 0, 20));
        assert_eq!(mock.asked("POST"), 1);
        assert_eq!(
            mock.deleted.borrow().as_slice(),
            ["msgbatch_2"],
            "ours alone"
        );
    });
}

#[test]
fn a_batch_that_was_never_taken_is_sent_by_the_next_run() {
    run(async {
        let dir = Dir::new("never-taken");
        let mock = Mock::echo();
        let url = mock.serve();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        for id in ["a", "b"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        drop(jobs);
        // The process died between the log's line and the request.
        let path = dir.0.join("jobs.jsonl");
        let line = format!(
            "{{\"event\":\"submitting\",\"tag\":\"00ff\",\"model\":\"extractor\",\"url\":\"{url}\",\"at\":{},\"jobs\":[\"a\",\"b\"]}}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        );
        std::fs::write(&path, dir.log() + &line).unwrap();
        move_back(&dir, 130);
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        assert_eq!(jobs.report().waiting(), 2);
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 2);
        assert_eq!(mock.prompts().len(), 1);
        drop(jobs);

        // And its backend is gone from the configuration.
        std::fs::write(&path, "{\"giong_jobs\":1}\n").unwrap();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        for id in ["a", "b"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        drop(jobs);
        std::fs::write(&path, dir.log() + &line).unwrap();
        let other = gateway("http://127.0.0.1:9");
        let e = Jobs::open(other, &dir.0)
            .unwrap()
            .run(any)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config);
        assert!(e.detail().contains(&url), "{e}");
    });
}

/// Two batches: the jobs' deadlines are far from each other.
async fn add_two_batches(jobs: &Jobs) {
    for (id, hours) in [("a", 5), ("b", 5), ("c", 20)] {
        let within = Duration::from_secs(hours * 3600);
        jobs.add(job(id, id).finish_within(within)).await.unwrap();
    }
}

#[test]
fn a_batch_that_fails_holds_back_no_other() {
    run(async {
        let dir = Dir::new("one-fails");
        let mock = Mock::echo();
        *mock.broken.borrow_mut() = Some(("msgbatch_0".into(), 500, "0"));
        let url = mock.serve();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        add_two_batches(&jobs).await;
        let order = RefCell::new(Vec::new());
        let accept = |a: &giong_gateway::Answer| {
            order.borrow_mut().push(a.id().to_owned());
            // The first is well again once the other is done.
            *mock.broken.borrow_mut() = None;
            Ok(())
        };
        assert_eq!(jobs.run(accept).await.unwrap().accepted(), 3);
        assert_eq!(mock.prompts(), [vec!["a", "b"], vec!["c"]]);
        assert_eq!(order.borrow()[0], "c");
        assert_eq!(mock.deleted.borrow().len(), 2);
    });
}

#[test]
fn a_batch_given_up_ends_the_run_when_the_others_are_done() {
    run(async {
        for (status, after, what) in [
            // Longer than a run waits for an answer.
            (500, "3600", "was answered 500"),
            (404, "0", "of another workspace"),
        ] {
            let dir = Dir::new(&format!("given-up-{status}"));
            let mock = Mock::echo();
            *mock.broken.borrow_mut() = Some(("msgbatch_0".into(), status, after));
            let url = mock.serve();
            let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
            add_two_batches(&jobs).await;
            let e = jobs.run(any).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::EngineFailed);
            assert!(e.detail().contains(what), "{e}");
            let report = jobs.report();
            assert_eq!((report.accepted(), report.waiting()), (1, 2));
            assert_eq!(mock.prompts().len(), 2, "not sent again");
            assert!(mock.realtime.borrow().is_empty());
            if status == 500 {
                // It was the provider's trouble, and it is over.
                *mock.broken.borrow_mut() = None;
                assert_eq!(jobs.run(any).await.unwrap().accepted(), 3);
                assert_eq!(mock.prompts().len(), 2);
                continue;
            }
            // As the error says: their time is up, so they wait for it no
            // longer.
            for id in ["a", "b"] {
                let within = Duration::from_secs(1500);
                jobs.add(job(id, id).finish_within(within)).await.unwrap();
            }
            assert_eq!(jobs.run(any).await.unwrap().accepted(), 3);
            assert_eq!(mock.prompts().len(), 2);
            assert_eq!(mock.realtime.borrow().len(), 2);
        }
    });
}

#[test]
fn jobs_that_are_due_do_not_wait_for_a_batch_given_up() {
    run(async {
        let dir = Dir::new("given-up-due");
        let mock = Mock::echo();
        mock.stuck_after.set(Some(0));
        let url = mock.serve();
        let jobs = Rc::new(Jobs::open(gateway(&url), &dir.0).unwrap());
        add_two_batches(&jobs).await;
        let going = {
            let jobs = jobs.clone();
            giong::spawn(async move { jobs.run(any).await })
        };
        until(|| mock.asked("GET") >= 2).await;
        going.abort();
        assert!(going.await.unwrap_err().is_cancelled());
        drop(jobs);

        move_back(&dir, 280 * 60);
        *mock.broken.borrow_mut() = Some(("msgbatch_0".into(), 500, "3600"));
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        let accept = |a: &giong_gateway::Answer| {
            if a.id() == "b" {
                // The other batch runs until these two are done.
                assert_eq!(a.lane(), Lane::Realtime);
                mock.stuck_after.set(None);
            }
            Ok(())
        };
        let report = jobs.run(accept).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (3, 0));
        assert_eq!(report.tokens(Lane::Realtime), tokens(200, 0, 0, 20));
        assert_eq!(mock.prompts().len(), 2);
    });
}

#[test]
fn a_batch_canceled_by_someone_else_uses_an_attempt() {
    run(async {
        for engine in [Engine::Anthropic, Engine::OpenAi] {
            let dir = Dir::new(&format!("canceled-{engine:?}"));
            let mock = Mock::of(engine, |req| {
                Outcome::Message(prompt(req), tokens(100, 0, 0, 10))
            });
            mock.stuck_after.set(Some(1));
            let jobs = Jobs::open(gateway_to(engine, &mock.serve()), &dir.0).unwrap();
            for (id, attempts) in [("a", 1), ("b", 1), ("c", 2)] {
                let job = job_to(engine, id, id).max_attempts(attempts);
                jobs.add(job).await.unwrap();
            }
            let m = mock.clone();
            giong::spawn(async move {
                until(|| !m.batches.borrow().is_empty()).await;
                m.batches.borrow_mut()[0].canceled = true;
                until(|| m.batches.borrow()[0].ended).await;
                m.stuck_after.set(None);
            });
            let report = jobs.run(any).await.unwrap();
            assert_eq!((report.accepted(), report.waiting()), (2, 0));
            let (id, why) = &report.gave_up()[0];
            assert_eq!((id.as_str(), report.gave_up().len()), ("b", 1));
            assert!(why.contains("canceled"), "{why}");
            assert_eq!(mock.prompts(), [vec!["a", "b", "c"], vec!["c"]]);
        }
    });
}

#[test]
fn a_batch_lost_and_not_listed_yet_is_not_sent_again() {
    run(async {
        let dir = Dir::new("unlisted");
        let mock = Mock::echo();
        mock.unlisted.set(true);
        // Taken, and answered with a 500.
        mock.submits.borrow_mut().push((500, true));
        let url = mock.serve();
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        for id in ["a", "b"] {
            jobs.add(job(id, id)).await.unwrap();
        }
        // In the run that sent it, and in the next.
        let mut jobs = Rc::new(jobs);
        for searches in [1, 2] {
            let going = {
                let jobs = jobs.clone();
                giong::spawn(async move { jobs.run(any).await })
            };
            until(|| mock.asked("GET /v1/messages/batches") >= searches).await;
            giong::time::sleep(Duration::from_millis(500)).await;
            going.abort();
            assert!(going.await.unwrap_err().is_cancelled());
            assert_eq!(mock.asked("POST"), 1);
            drop(jobs);
            jobs = Rc::new(Jobs::open(gateway(&url), &dir.0).unwrap());
        }
        mock.unlisted.set(false);
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 2);
        assert_eq!(mock.asked("POST"), 1);
        assert!(mock.realtime.borrow().is_empty());
    });
}

#[test]
fn a_job_added_again_keeps_the_time_it_was_first_given() {
    run(async {
        let dir = Dir::new("first-time");
        let mock = Mock::echo();
        let url = mock.serve();
        let add = |hours: u64| {
            let within = Duration::from_secs(hours * 3600);
            let (dir, url) = (&dir, &url);
            async move {
                let jobs = Jobs::open(gateway(url), &dir.0).unwrap();
                jobs.add(job("a", "a").finish_within(within)).await.unwrap();
            }
        };
        add(3).await;
        move_back(&dir, 160 * 60);
        add(3).await;
        add(4).await;
        // 80 minutes are left: no time for a batch.
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 1);
        assert!(mock.prompts().is_empty());
        assert_eq!(mock.realtime.borrow().len(), 1);
    });
}

#[test]
fn a_batch_has_jobs_due_within_an_hour_and_32_mib_at_most() {
    run(async {
        let dir = Dir::new("sizes");
        let mock = Mock::echo();
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        for (id, minutes) in [("a", 300), ("d", 421), ("b", 358), ("c", 362)] {
            let within = Duration::from_secs(minutes * 60);
            jobs.add(job(id, id).finish_within(within)).await.unwrap();
        }
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 4);
        assert_eq!(mock.prompts(), [vec!["a", "b"], vec!["c", "d"]]);

        let text = "x".repeat(7 << 20);
        for i in 0..6 {
            jobs.add(job(&format!("large-{i}"), &text)).await.unwrap();
        }
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 10);
        let sizes: Vec<usize> = mock.prompts().iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 2, 4, 2]);
    });
}

/// Answers every prompt with itself: the first writes 1,000 tokens to the
/// prompt cache, and the others read them, but for the first after four
/// realtime ones: a batch has to write them too. The jobs `expire` expire
/// once.
fn caching(engine: Engine, output: u64, expire: std::ops::Range<usize>) -> Rc<Mock> {
    let calls = Cell::new(0);
    let expired = RefCell::new(HashSet::new());
    Mock::of(engine, move |req| {
        let text = prompt(req);
        if expire.contains(&text.parse().unwrap()) && expired.borrow_mut().insert(text.clone()) {
            return Outcome::Expired;
        }
        calls.set(calls.get() + 1);
        let t = match calls.get() {
            1 | 5 => tokens(0, 1000, 0, output),
            _ => tokens(0, 0, 1000, output),
        };
        Outcome::Message(text, t)
    })
}

/// Jobs `n`, with `left` to finish, whose shared start is marked for the
/// prompt cache.
async fn add_marked(jobs: &Jobs, n: std::ops::Range<usize>, left: Duration) {
    add_marked_to(jobs, |_| "extractor", n, left).await;
}

/// The same, each for the model that `model` names.
async fn add_marked_to(
    jobs: &Jobs,
    model: impl Fn(usize) -> &'static str,
    n: std::ops::Range<usize>,
    left: Duration,
) {
    for i in n {
        let body = ask(&format!("{i}")).replace(
            "{\"max_tokens\"",
            "{\"cache_control\":{\"type\":\"ephemeral\"},\"max_tokens\"",
        );
        let job = Job::new(format!("{i}"), model(i), Api::Messages, body);
        jobs.add(job.finish_within(left).provider_may_store(true))
            .await
            .unwrap();
    }
}

/// How many jobs each batch had.
fn sizes(mock: &Mock) -> Vec<usize> {
    mock.prompts().iter().map(Vec::len).collect()
}

#[test]
fn the_lane_is_the_one_whose_cache_makes_it_cheaper() {
    // The answers' tokens decide: 1,000 of the prompt are read from the cache
    // after the first request. A first batch of 16 shows what batches read
    // when the realtime lane could be the cheaper one. In it are the jobs 4
    // to 19.
    let cases = [
        ("batches-read-it", 10, true, 0..0, &[16, 30][..], 4),
        ("batches-do-not", 10, false, 0..0, &[16], 34),
        ("some-of-it-expired", 10, true, 4..6, &[16, 32], 4),
        ("some-expired-unread", 10, false, 4..6, &[16], 36),
        ("all-of-it-expired", 10, true, 4..20, &[16], 50),
        ("dearer", 1000, false, 0..0, &[46], 4),
    ];
    for (name, output, cached, expire, batches, realtime) in cases {
        run(async move {
            let dir = Dir::new(name);
            let mock = |expire| {
                let mock = caching(Engine::Anthropic, output, expire);
                mock.no_cache_in_batches.set(!cached);
                mock
            };
            let first = mock(expire);
            let jobs = Jobs::open(gateway(&first.serve()), &dir.0).unwrap();
            add_marked(&jobs, 0..50, DAY).await;
            assert_eq!(jobs.run(any).await.unwrap().accepted(), 50);
            assert_eq!(sizes(&first), batches, "{name}");
            assert_eq!(first.realtime.borrow().len(), realtime, "{name}");
            drop(jobs);

            // The process died right after the first batch: the next run
            // comes to the same from the log.
            let log = dir.log();
            let end = log.find("{\"event\":\"ended\"").unwrap();
            let end = end + log[end..].find('\n').unwrap() + 1;
            std::fs::write(dir.0.join("jobs.jsonl"), &log[..end]).unwrap();
            let then = mock(0..0);
            let jobs = Jobs::open(gateway(&then.serve()), &dir.0).unwrap();
            assert_eq!(jobs.run(any).await.unwrap().accepted(), 50, "{name}");
            assert_eq!(sizes(&then), batches[1..], "{name}");
            assert_eq!(then.realtime.borrow().len(), realtime - 4, "{name}");
        });
    }
}

#[test]
fn the_first_batch_is_waited_for_also_by_the_next_run() {
    run(async {
        let dir = Dir::new("first-batch");
        let mock = caching(Engine::Anthropic, 10, 0..0);
        mock.stuck_after.set(Some(0));
        let url = mock.serve();
        let jobs = Rc::new(Jobs::open(gateway(&url), &dir.0).unwrap());
        add_marked(&jobs, 0..50, DAY).await;
        let looks = || mock.asked("GET /v1/messages/batches/msgbatch_0");
        for _ in 0..2 {
            let before = looks();
            let run = {
                let jobs = jobs.clone();
                giong::spawn(async move { jobs.run(any).await })
            };
            until(|| looks() >= before + 2).await;
            run.abort();
            assert!(run.await.unwrap_err().is_cancelled());
            assert_eq!((sizes(&mock), mock.realtime.borrow().len()), (vec![16], 4));
        }
        mock.stuck_after.set(None);
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 50);
        assert_eq!(
            (sizes(&mock), mock.realtime.borrow().len()),
            (vec![16, 30], 4)
        );
    });
}

#[test]
fn jobs_whose_time_gets_short_do_not_wait_for_the_first_batch() {
    run(async {
        let dir = Dir::new("first-batch-late");
        let mock = caching(Engine::Anthropic, 10, 0..0);
        mock.stuck_after.set(Some(0));
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        // Under 2 hours are left in 6 seconds.
        let left = Duration::from_secs(2 * 3600 + 6);
        add_marked(&jobs, 0..50, left).await;
        let started = std::time::Instant::now();
        let run = giong::spawn(async move { jobs.run(any).await });
        until(|| mock.realtime.borrow().len() == 34).await;
        // The realtime lane is told: by itself it looks once a minute.
        assert!(started.elapsed() < Duration::from_secs(40));
        run.abort();
        assert_eq!(sizes(&mock), [16]);
    });
}

#[test]
fn the_first_batch_has_a_quarter_of_the_jobs() {
    run(async {
        let dir = Dir::new("first-batch-quarter");
        let mock = caching(Engine::Anthropic, 10, 0..0);
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        // An earlier batch as small as this says too little.
        add_marked(&jobs, 0..3, DAY).await;
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 3);
        add_marked(&jobs, 3..127, DAY).await;
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 127);
        assert_eq!(sizes(&mock), [3, 30, 90]);
    });
}

#[test]
fn a_model_has_one_first_batch_under_all_its_names() {
    run(async {
        let dir = Dir::new("first-batch-alias");
        let mock = caching(Engine::Anthropic, 10, 0..0);
        let gateway = Gateway::builder()
            .model(model(Engine::Anthropic, &mock.serve()).alias("a"))
            .build()
            .unwrap();
        let jobs = Jobs::open(gateway, &dir.0).unwrap();
        let name = |i| if i % 2 == 0 { "extractor" } else { "a" };
        add_marked_to(&jobs, name, 0..90, DAY).await;
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 90);
        // A batch has jobs of one name.
        assert_eq!(sizes(&mock), [21, 22, 43]);
        assert_eq!(mock.realtime.borrow().len(), 4);
    });
}

#[test]
fn models_that_wait_for_their_first_batches_leave_each_other_asleep() {
    run(async {
        let dir = Dir::new("first-batches");
        let mocks = [(); 2].map(|()| caching(Engine::Anthropic, 10, 0..0));
        let urls = mocks.each_ref().map(|mock| {
            mock.stuck_after.set(Some(0));
            mock.serve()
        });
        let other = Model::new("other").price(PRICE()).backend(
            Backend::url(&urls[1])
                .engine(Engine::Anthropic)
                .api_key("sk-test")
                .batch(true),
        );
        let gateway = Gateway::builder()
            .model(model(Engine::Anthropic, &urls[0]))
            .model(other)
            .build()
            .unwrap();
        let jobs = Jobs::open(gateway, &dir.0).unwrap();
        let name = |i| if i % 2 == 0 { "extractor" } else { "other" };
        add_marked_to(&jobs, name, 0..100, DAY).await;
        let run = giong::spawn(async move { jobs.run(any).await });
        until(|| mocks.iter().all(|mock| sizes(mock).len() == 1)).await;
        // They look at their batches after a second, two and four, and do
        // nothing else: some 10 polls of tasks for each look.
        let polls = || giong::handle().pulse(0).polls;
        let before = polls();
        giong::time::sleep(Duration::from_secs(2)).await;
        let polls = polls() - before;
        assert!(polls < 1000, "{polls} polls while nothing happened");
        for mock in &mocks {
            assert_eq!((sizes(mock), mock.realtime.borrow().len()), (vec![16], 4));
        }
        run.abort();
    });
}

#[test]
fn a_first_batch_that_was_never_taken_is_sent_again() {
    run(async {
        let dir = Dir::new("first-batch-lost");
        let mock = caching(Engine::Anthropic, 10, 0..0);
        let jobs = Jobs::open(gateway(&mock.serve()), &dir.0).unwrap();
        add_marked(&jobs, 0..50, DAY).await;
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 50);
        drop(jobs);
        // The process died between the log's line and the request.
        let log = dir.log();
        let end = log.find("{\"event\":\"submitting\"").unwrap();
        let end = end + log[end..].find('\n').unwrap() + 1;
        // The cache is still warm.
        let then = Mock::of(Engine::Anthropic, |req| {
            Outcome::Message(prompt(req), tokens(0, 0, 1000, 10))
        });
        let url = then.serve();
        let first = giong_json::parse(log[..end].lines().last().unwrap()).unwrap();
        let log = log[..end].replace(first["url"].as_str().unwrap(), &url);
        std::fs::write(dir.0.join("jobs.jsonl"), log).unwrap();
        move_back(&dir, 130);
        let jobs = Jobs::open(gateway(&url), &dir.0).unwrap();
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 50);
        assert_eq!(
            (sizes(&then), then.realtime.borrow().len()),
            (vec![16, 30], 0)
        );
    });
}

#[test]
fn a_first_batch_that_comes_to_nothing_leaves_the_realtime_lane() {
    run(async {
        let dir = Dir::new("first-batch-refused");
        let mock = caching(Engine::OpenAi, 10, 0..0);
        mock.room.set(10);
        let jobs = Jobs::open(gateway_to(Engine::OpenAi, &mock.serve()), &dir.0).unwrap();
        for i in 0..50 {
            let job = job_to(Engine::OpenAi, &format!("{i}"), &format!("{i}"));
            jobs.add(job).await.unwrap();
        }
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 50);
        assert_eq!((sizes(&mock), mock.realtime.borrow().len()), (vec![16], 50));
    });
}

#[test]
fn openais_batches_are_files_of_one_api_each() {
    run(async {
        let dir = Dir::new("openai");
        let mock = Mock::of(Engine::OpenAi, |req| match prompt(req).as_str() {
            "wrong" => Outcome::Error("invalid_request_error"),
            text => Outcome::Message(text.to_owned(), tokens(1000, 10, 100, 50)),
        });
        let jobs = Jobs::open(gateway_to(Engine::OpenAi, &mock.serve()), &dir.0).unwrap();
        let of = |id: &str, api, body: String| {
            let job = Job::new(id, "extractor", api, body);
            job.finish_within(DAY).provider_may_store(true)
        };
        // A body on more than one line is one line of the file.
        let long = ask("chat").replace(',', ",\r\n  ");
        for job in [
            of("secret-1", Api::ChatCompletions, long),
            of("secret-2", Api::Responses, ask("responses")),
            of("secret-3", Api::ChatCompletions, ask("wrong")),
            of("other", Api::ChatCompletions, ask("now")).provider_may_store(false),
        ] {
            jobs.add(job).await.unwrap();
        }
        let report = jobs.run(any).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (3, 0));
        let (id, why) = &report.gave_up()[0];
        assert_eq!(id, "secret-3");
        assert!(why.contains("400: about it"), "{why}");
        assert_eq!(report.tokens(Lane::Batch), tokens(2000, 20, 200, 100));
        assert_eq!(report.tokens(Lane::Realtime), tokens(1000, 10, 100, 50));
        assert_eq!(mock.prompts(), [vec!["chat", "wrong"], vec!["responses"]]);
        for b in mock.batches.borrow().iter() {
            let tag = b.asked["metadata"]["giong_jobs_tag"].as_str().unwrap();
            for (id, request) in &b.items {
                assert!(id.starts_with(tag) && !id.contains("secret"), "{id}");
                assert_eq!(request["model"], "claude-test");
            }
        }
        assert!(mock.files.borrow().is_empty(), "nothing is left there");
    });
}

#[test]
fn openais_lost_batch_is_known_by_its_tag_and_a_canceled_one_gives_what_it_has() {
    run(async {
        let dir = Dir::new("openai-lost");
        let mock = Mock::of(Engine::OpenAi, |req| {
            Outcome::Message(prompt(req), tokens(100, 0, 0, 10))
        });
        mock.stuck_after.set(Some(2));
        mock.submits.borrow_mut().push((500, true));
        let url = mock.serve();
        let jobs = Rc::new(Jobs::open(gateway_to(Engine::OpenAi, &url), &dir.0).unwrap());
        for id in ["a", "b", "c"] {
            let job = job_to(Engine::OpenAi, id, id);
            jobs.add(job.finish_within(Duration::from_secs(3 * 3600)))
                .await
                .unwrap();
        }
        let going = {
            let jobs = jobs.clone();
            giong::spawn(async move { jobs.run(any).await })
        };
        // Another run's, made after it: of as many jobs, and not to be taken.
        until(|| !mock.batches.borrow().is_empty()).await;
        let theirs = ["x", "y", "z"].map(|id| (format!("00ff-{id}"), Value::Null));
        mock.add("2999-01-01T00:00:00Z", theirs.into());
        mock.batches.borrow_mut()[1].asked = giong_json::parse(
            r#"{"input_file_id":"file-theirs","metadata":{"giong_jobs_tag":"00ff"}}"#,
        )
        .unwrap();
        let file = ("file-theirs".to_owned(), String::new());
        mock.files.borrow_mut().extend([file]);
        // Found while it still runs.
        until(|| dir.log().contains("\"event\":\"submitted\"")).await;
        going.abort();
        assert!(going.await.unwrap_err().is_cancelled());
        drop(jobs);
        move_back(&dir, 160 * 60);
        let jobs = Jobs::open(gateway_to(Engine::OpenAi, &url), &dir.0).unwrap();
        let report = jobs.run(any).await.unwrap();
        assert_eq!(report.accepted(), 3);
        assert_eq!(report.tokens(Lane::Batch), tokens(200, 0, 0, 20));
        assert_eq!(report.tokens(Lane::Realtime), tokens(100, 0, 0, 10));
        assert_eq!(mock.asked("POST /v1/batches/msgbatch_0/cancel"), 1);
        assert_eq!(mock.asked("POST /v1/batches/msgbatch_1/cancel"), 0);
        assert_eq!(mock.batches.borrow().len(), 2);
        let left: Vec<_> = mock.files.borrow().keys().cloned().collect();
        assert_eq!(left, ["file-theirs"]);
    });
}

#[test]
fn openai_keeps_no_file_of_a_batch_it_refused() {
    run(async {
        let dir = Dir::new("openai-refused");
        let mock = Mock::of(Engine::OpenAi, |req| {
            Outcome::Message(prompt(req), tokens(1, 0, 0, 1))
        });
        let jobs = Jobs::open(gateway_to(Engine::OpenAi, &mock.serve()), &dir.0).unwrap();
        jobs.add(job_to(Engine::OpenAi, "a", "a")).await.unwrap();
        mock.submits.borrow_mut().push((400, false));
        let e = jobs.run(any).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BatchRefused, "{e}");
        assert_eq!(mock.asked("POST /v1/files"), 1);
        assert!(mock.files.borrow().is_empty());

        // A file that did not arrive: no batch was asked for, so none is
        // looked for.
        mock.refuse_file.set(true);
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 1);
        assert_eq!(mock.asked("POST /v1/files"), 3);
        let lists = mock.asked.borrow();
        assert!(!lists.iter().any(|a| a == "GET /v1/batches"));
        assert!(mock.files.borrow().is_empty());
    });
}

#[test]
fn a_batch_openai_has_no_room_for_is_made_smaller() {
    run(async {
        let dir = Dir::new("openai-room");
        let mock = Mock::of(Engine::OpenAi, |_| {
            Outcome::Message("ok".into(), tokens(1, 0, 0, 1))
        });
        mock.room.set(2);
        let jobs = Jobs::open(gateway_to(Engine::OpenAi, &mock.serve()), &dir.0).unwrap();
        for i in 0..4 {
            let job = job_to(Engine::OpenAi, &format!("{i}"), &"long ".repeat(20_000));
            jobs.add(job).await.unwrap();
        }
        assert_eq!(jobs.run(any).await.unwrap().accepted(), 4);
        let sizes: Vec<_> = mock.prompts().iter().map(Vec::len).collect();
        assert_eq!(sizes, [4, 2, 2]);
        assert!(mock.files.borrow().is_empty());

        // Not one job fits.
        mock.room.set(0);
        jobs.add(job_to(Engine::OpenAi, "x", "x")).await.unwrap();
        let e = jobs.run(any).await.unwrap_err();
        assert!(e.detail().contains("token_limit_exceeded: full"), "{e}");
        assert_eq!(jobs.report().waiting(), 1);
    });
}

// ------------------------------------------------------------- the trial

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
    let engine = match std::env::var("GIONG_JOBS_ENGINE").unwrap().as_str() {
        "OpenAi" => Engine::OpenAi,
        _ => Engine::Anthropic,
    };
    giong::block_on(async move {
        let jobs = Jobs::open(gateway_to(engine, &url), dir).unwrap();
        let records = records();
        for (i, r) in records.iter().enumerate() {
            if i == stop_at {
                std::future::pending::<()>().await;
            }
            jobs.add(job_to(engine, &r.id, &r.text)).await.unwrap();
        }
        let want: HashMap<_, _> = records.iter().map(|r| (r.id.as_str(), &r.want)).collect();
        jobs.run(|a| check(a, want[a.id()])).await.unwrap();
    });
}

/// Killed with half the records added, once the provider has the batch and
/// before the run knows, and while its results come in. No kill comes while a
/// realtime request is under way, on however slow a machine: that one would
/// be sent again, as `Jobs` says (`tests/jobs.rs` has those kills).
fn trial(engine: Engine) {
    run(async move {
        let dir = Dir::new(&format!("batch-trial-{engine:?}"));
        let wants: Vec<String> = records().into_iter().map(|r| r.want).collect();
        let sent = RefCell::new(HashMap::<usize, u32>::new());
        let count = Cell::new(0);
        // Records 3, 23, ... fail once, 7, 27, ... expire once, and 11, 31,
        // ... get half an answer.
        let mock = Mock::of(engine, move |req| {
            let text = prompt(req);
            assert!(!text.contains("record-"), "the ID stays here");
            let i: usize = text["Note ".len()..text.find(':').unwrap()]
                .parse()
                .unwrap();
            let mut sent = sent.borrow_mut();
            let n = sent.entry(i).or_default();
            *n += 1;
            match (i % 20, *n) {
                (3, 1) => return Outcome::Error("api_error"),
                (7, 1) => return Outcome::Expired,
                _ => {}
            }
            // Each answer is charged a sum of its own.
            let k = count.replace(count.get() + 1);
            let t = tokens(1000 + k, k % 3, 10 * k, 40 + k % 7);
            let want = &wants[i];
            let half = i % 20 == 11 && *n == 1;
            let text = if half { &want[..want.len() / 2] } else { want };
            Outcome::Message(text.to_owned(), t)
        });
        let url = mock.serve();
        let child = |stop_at: usize| {
            Command::new(std::env::current_exe().unwrap())
                .args(["trial_child", "--exact", "--ignored", "--nocapture"])
                .env("GIONG_JOBS_URL", &url)
                .env("GIONG_JOBS_DIR", &dir.0)
                .env("GIONG_JOBS_ENGINE", format!("{engine:?}"))
                .env("GIONG_JOBS_STOP_AT", stop_at.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let kill = |mut c: std::process::Child| {
            c.kill().unwrap();
            c.wait().unwrap();
        };
        let path = dir.0.join("jobs.jsonl");
        let lines = |event: &str| match std::fs::read_to_string(&path) {
            Ok(log) => log.matches(&format!("\"event\":\"{event}\"")).count(),
            Err(_) => 0,
        };

        // It stands still with half of them added.
        let c = child(50);
        until(|| lines("added") == 50).await;
        kill(c);
        assert_eq!(mock.asked("POST") + mock.realtime.borrow().len(), 0);

        // The provider has the batch, and its reply is on no one's disk.
        mock.hold_submits.set(true);
        let c = child(usize::MAX);
        until(|| mock.held.get() == 1).await;
        // The record that failed realtime is sent again after a second: that
        // is on the disk, or it does not get through any more.
        until(|| lines("answered") + lines("failed") == mock.realtime.borrow().len()).await;
        kill(c);
        mock.hold_submits.set(false);
        assert_eq!((lines("submitting"), lines("submitted")), (1, 0));

        // The results are cut off after line 70, and some are on the disk.
        let before = lines("accepted");
        mock.hold_results.set(Some(70));
        let c = child(usize::MAX);
        until(|| mock.held.get() >= 2 && lines("accepted") > before).await;
        kill(c);
        mock.hold_results.set(None);
        let before = accepted(&dir);
        assert!((1..RECORDS).contains(&before.len()), "{}", before.len());

        // The rest, in this process.
        let jobs = Jobs::open(gateway_to(engine, &url), &dir.0).unwrap();
        let records = records();
        for r in &records {
            jobs.add(job_to(engine, &r.id, &r.text)).await.unwrap();
        }
        let want: HashMap<_, _> = records.iter().map(|r| (r.id.as_str(), &r.want)).collect();
        let report = jobs.run(|a| check(a, want[a.id()])).await.unwrap();
        assert_eq!((report.accepted(), report.waiting()), (RECORDS, 0));
        assert_eq!(report.gave_up(), []);
        assert_eq!(accepted(&dir).len(), RECORDS);

        // One batch of all, and one of the 15 that came to nothing.
        let sizes: Vec<usize> = mock.prompts().iter().map(Vec::len).collect();
        let realtime = mock.realtime.borrow().len();
        if engine == Engine::OpenAi {
            // Its prompt cache is always on: four records went realtime
            // first, to compare the prices. One of them failed.
            assert_eq!(sizes[0], RECORDS - 4);
            assert!(sizes.len() <= 3 && realtime >= 4, "{sizes:?}, {realtime}");
        } else {
            assert_eq!((sizes.as_slice(), realtime), (&[RECORDS, 15][..], 0));
        }
        // No record was asked for again but those 15.
        assert_eq!(sizes.iter().sum::<usize>() + realtime, RECORDS + 15);
        match engine {
            Engine::OpenAi => assert!(mock.files.borrow().is_empty()),
            _ => assert_eq!(mock.deleted.borrow().len(), 2),
        }

        // Every token the provider charged is in the report, once.
        let mut want = 0.0;
        for (lane, factor) in [(Lane::Realtime, 1.0), (Lane::Batch, 0.5)] {
            let mut sum = Tokens::default();
            for (_, t) in mock.billed.borrow().iter().filter(|(l, _)| *l == lane) {
                sum.input += t.input;
                sum.cache_write += t.cache_write;
                sum.cache_read += t.cache_read;
                sum.output += t.output;
            }
            assert_eq!(report.tokens(lane), sum);
            want += cost(sum) * factor;
        }
        assert!((report.cost().unwrap() - want).abs() < 1e-9);
        println!(
            "batches of {sizes:?}, {realtime} realtime, {} answers charged, {:.6} per accepted",
            mock.billed.borrow().len(),
            report.cost_per_accepted().unwrap()
        );
    });
}

#[test]
fn a_hundred_records_in_batches_survive_three_kills() {
    trial(Engine::Anthropic);
}

#[test]
fn a_hundred_records_in_openais_batches_survive_three_kills() {
    trial(Engine::OpenAi);
}
