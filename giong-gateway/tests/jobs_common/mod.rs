//! What the tests of runs of jobs share: a folder, the mock provider's
//! answers, and the 100 made-up customer records of the trials.
#![allow(dead_code)]

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use giong_gateway::{Answer, Price, Tokens};
use giong_json::Value;

/// A folder of the test's own, removed when it ends.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("giong-jobs-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Dir(dir)
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("jobs.jsonl")).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run<F: Future<Output = ()>>(f: F) {
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(120), f)
            .await
            .expect("the test took over 120 s");
    });
}

/// The mock's answer on the Messages API.
pub fn message(text: &str, t: Tokens) -> String {
    let mut quoted = String::new();
    giong_json::write_str(&mut quoted, text);
    format!(
        r#"{{"id":"msg_1","type":"message","role":"assistant","model":"m","content":[{{"type":"text","text":{quoted}}}],"stop_reason":"end_turn","usage":{{"input_tokens":{},"cache_creation_input_tokens":{},"cache_read_input_tokens":{},"output_tokens":{}}}}}"#,
        t.input, t.cache_write, t.cache_read, t.output
    )
}

/// The mock's answer on the Chat Completions API.
pub fn completion(text: &str, t: Tokens) -> String {
    let mut quoted = String::new();
    giong_json::write_str(&mut quoted, text);
    format!(
        r#"{{"id":"chatcmpl-1","object":"chat.completion","choices":[{{"index":0,"message":{{"role":"assistant","content":{quoted}}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":{},"prompt_tokens_details":{{"cached_tokens":{},"cache_write_tokens":{}}},"completion_tokens":{}}}}}"#,
        t.input + t.cache_write + t.cache_read,
        t.cache_read,
        t.cache_write,
        t.output
    )
}

pub fn tokens(input: u64, cache_write: u64, cache_read: u64, output: u64) -> Tokens {
    let mut t = Tokens::default();
    t.input = input;
    t.cache_write = cache_write;
    t.cache_read = cache_read;
    t.output = output;
    t
}

pub const PRICE: fn() -> Price = || Price::per_mtok(4.0, 20.0).cache(5.0, 0.2);

pub fn cost(t: Tokens) -> f64 {
    (t.input as f64 * 4.0
        + t.cache_write as f64 * 5.0
        + t.cache_read as f64 * 0.2
        + t.output as f64 * 20.0)
        / 1e6
}

/// A request whose prompt is `text`, without a model.
pub fn ask(text: &str) -> String {
    format!(r#"{{"max_tokens":200,"messages":[{{"role":"user","content":"{text}"}}]}}"#)
}

pub fn prompt(body: &Value) -> String {
    body["messages"][0]["content"].as_str().unwrap().to_owned()
}

pub fn text_of(answer: &Answer) -> String {
    let v = giong_json::parse(answer.body()).unwrap();
    if let Some(text) = v.pointer("/choices/0/message/content") {
        return text.as_str().unwrap().to_owned();
    }
    v["content"][0]["text"].as_str().unwrap().to_owned()
}

pub fn any(_: &Answer) -> Result<(), String> {
    Ok(())
}

pub const RECORDS: usize = 100;
/// A made-up customer record: what the model reads, and what it should find.
pub struct Record {
    pub id: String,
    pub text: String,
    pub want: String,
}

/// The trial's records, always the same ones.
pub fn records() -> Vec<Record> {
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
pub fn check(answer: &Answer, want: &str) -> Result<(), String> {
    let got = giong_json::parse(&text_of(answer)).map_err(|e| e.to_string())?;
    let want = giong_json::parse(want).unwrap();
    if got == want {
        Ok(())
    } else {
        Err(format!("got {got:?}"))
    }
}

/// The IDs the run in `dir` has as accepted: each may be there once.
pub fn accepted(dir: &Dir) -> HashSet<String> {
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
