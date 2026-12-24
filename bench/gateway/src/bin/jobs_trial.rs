//! 100 made-up customer records through `giong_gateway::Jobs`, against a
//! provider's own API: one way of running them, chosen by the arguments.
//!
//! jobs_trial ARM URL MODEL KEY_FILE RUN_DIR
//!
//! ARM is realtime, realtime-cache, batch, batch-cache or auto. The first
//! four say where every job goes and whether the instructions the jobs
//! share are marked for the prompt cache; `auto` marks them, gives `Jobs`
//! the prices, and lets it choose. Run again with the same RUN_DIR it goes on
//! with what is left: a record that has an accepted answer is not sent
//! again.
//!
//! Settings: PRICE ("input output cache-write cache-read" in USD per million
//! tokens, the write at the arm's own cache time), CACHE_TTL (5m or 1h),
//! SLOTS (realtime requests at once), RECORDS (the first so many), and
//! BODY_EXTRA (JSON members added to each request, with a comma at the end).
//!
//! The records are those of giong-gateway's own trial against a mock
//! (tests/jobs_common). An answer is accepted when it is JSON alone with
//! every field right. Prints one line, `name=value` fields.

use std::collections::HashMap;
use std::time::Duration;

use giong_gateway::{Answer, Api, Backend, Engine, Gateway, Job, Jobs, Lane, Model, Price};

#[path = "../../../../giong-gateway/tests/jobs_common/mod.rs"]
mod jobs_common;
use jobs_common::records;

/// What every job is told: over the 512 tokens from which Claude's models
/// cache a prompt.
const INSTRUCTIONS: &str = include_str!("../jobs_instructions.txt");

fn setting(name: &str, default: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => default.to_owned(),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [arm, url, model, key_file, dir] = a.as_slice() else {
        panic!("jobs_trial ARM URL MODEL KEY_FILE RUN_DIR");
    };
    let (batch, cache) = match arm.as_str() {
        "realtime" => (false, false),
        "realtime-cache" => (false, true),
        "batch" => (true, false),
        "batch-cache" | "auto" => (true, true),
        other => panic!("no arm {other}"),
    };
    let price: Vec<f64> = setting("PRICE", "")
        .split_whitespace()
        .map(|p| p.parse().expect("PRICE is four numbers"))
        .collect();
    let [input, output, write, read] = price[..] else {
        panic!("PRICE is four numbers");
    };
    let slots: u32 = setting("SLOTS", "4").parse().unwrap();
    let count: usize = setting("RECORDS", "100").parse().unwrap();
    let ttl = setting("CACHE_TTL", "5m");
    let extra = std::env::var("BODY_EXTRA").unwrap_or_default();

    let mut served = Model::new("trial").backend(
        Backend::url(url)
            .engine(Engine::Anthropic)
            .engine_model(model)
            .api_key_file(key_file)
            .slots(slots)
            .batch(batch),
    );
    if arm == "auto" {
        // With prices `Jobs` compares the lanes; without, the arm is as named.
        served = served.price(Price::per_mtok(input, output).cache(write, read));
    }
    let gateway = Gateway::builder().model(served).build().unwrap();

    let mut system = String::new();
    giong_json::write_str(&mut system, INSTRUCTIONS);
    let mark = if cache {
        format!(r#","cache_control":{{"type":"ephemeral","ttl":"{ttl}"}}"#)
    } else {
        String::new()
    };
    let mut records = records();
    records.truncate(count);
    let want: HashMap<_, _> = records.iter().map(|r| (r.id.as_str(), &r.want)).collect();

    giong::block_on(async {
        let jobs = Jobs::open(gateway, dir).unwrap();
        for r in &records {
            let mut text = String::new();
            giong_json::write_str(&mut text, &r.text);
            let body = format!(
                r#"{{{extra}"max_tokens":400,"system":[{{"type":"text","text":{system}{mark}}}],"messages":[{{"role":"user","content":{text}}}]}}"#
            );
            let mut job = Job::new(&r.id, "trial", Api::Messages, body);
            if batch {
                job = job
                    .finish_within(Duration::from_secs(24 * 3600))
                    .provider_may_store(true);
            }
            jobs.add(job).await.unwrap();
        }
        let done = jobs.run(|a| check(a, want[a.id()])).await;
        if let Err(e) = &done {
            eprintln!("{arm}: the run ended early, and goes on when started again: {e}");
        }
        let report = jobs.report();
        for (id, why) in report.gave_up() {
            eprintln!("{arm}: gave up {id}: {why}");
        }
        let (r, b) = (report.tokens(Lane::Realtime), report.tokens(Lane::Batch));
        let cost = |t: giong_gateway::Tokens| {
            (t.input as f64 * input
                + t.cache_write as f64 * write
                + t.cache_read as f64 * read
                + t.output as f64 * output)
                / 1e6
        };
        let usd = cost(r) + cost(b) / 2.0;
        println!(
            "arm={arm} model={model} records={} accepted={} waiting={} gave_up={} \
             realtime_input={} realtime_write={} realtime_read={} realtime_output={} \
             batch_input={} batch_write={} batch_read={} batch_output={} usd={usd:.6} \
             usd_per_accepted={:.6}",
            records.len(),
            report.accepted(),
            report.waiting(),
            report.gave_up().len(),
            r.input,
            r.cache_write,
            r.cache_read,
            r.output,
            b.input,
            b.cache_write,
            b.cache_read,
            b.output,
            usd / report.accepted() as f64,
        );
        if done.is_err() {
            std::process::exit(1);
        }
    });
}

/// Whether the answer's text is JSON alone, with every field right.
fn check(answer: &Answer, want: &str) -> Result<(), String> {
    let v = giong_json::parse(answer.body()).map_err(|e| e.to_string())?;
    let blocks = v.get("content").and_then(|c| c.as_array());
    let text: String = blocks
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("text")?.as_str())
        .collect();
    let got = giong_json::parse(text.trim()).map_err(|e| {
        let stop = v.get("stop_reason").and_then(|s| s.as_str());
        format!("not JSON ({e}), stop_reason {stop:?}: {text:.200}")
    })?;
    if got == giong_json::parse(want).unwrap() {
        Ok(())
    } else {
        Err(format!("wrong: {text:.300}"))
    }
}
