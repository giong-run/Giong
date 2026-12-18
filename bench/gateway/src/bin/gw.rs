//! The gateway in front of one backend.
//!
//! gw PORT WORKERS UPSTREAM SLOTS [ENGINE]
//! gw --config FILE PORT WORKERS
//!
//! ENGINE is llama_cpp (the default: both APIs passed through) or mlx (an
//! Anthropic request is translated to OpenAI's API and its answer back).
//! With `--config`, the gateway is read from a configuration file
//! (`Gateway::from_config`), for several backends and a routing policy.
//! Otherwise `GW_POLICY` (prefix_affinity, the default, least_loaded or
//! round_robin) sets the policy, to measure what routing costs, and
//! `GW_RECEIPTS=KEY,LOG_DIR` turns signed receipts on, to measure theirs.

use giong_gateway::{Backend, Engine, Gateway, Model, Policy, Receipts};

fn main() -> std::io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    if a[1] == "--config" {
        let gateway = Gateway::from_config(&a[2])?;
        return serve(gateway, a[3].parse().unwrap(), a[4].parse().unwrap());
    }
    let port: u16 = a[1].parse().unwrap();
    let workers: usize = a[2].parse().unwrap();
    let slots: u32 = a[4].parse().unwrap();
    let engine = match a.get(5).map(String::as_str) {
        None | Some("llama_cpp") => Engine::LlamaCpp,
        Some("mlx") => Engine::Mlx,
        Some(other) => panic!("ENGINE is llama_cpp or mlx, not {other}"),
    };
    let policy = match std::env::var("GW_POLICY").as_deref() {
        Err(_) | Ok("prefix_affinity") => Policy::PrefixAffinity,
        Ok("least_loaded") => Policy::LeastLoaded,
        Ok("round_robin") => Policy::RoundRobin,
        Ok(other) => {
            panic!("GW_POLICY is prefix_affinity, least_loaded or round_robin, not {other}")
        }
    };
    let mut builder = Gateway::builder()
        .model(
            Model::new("m")
                .policy(policy)
                .backend(Backend::url(&a[3]).engine(engine).slots(slots)),
        )
        .queue(100_000, std::time::Duration::from_secs(60))
        .max_body(64 << 20);
    if let Ok(r) = std::env::var("GW_RECEIPTS") {
        let (key, log) = r.split_once(',').expect("GW_RECEIPTS is KEY,LOG_DIR");
        builder = builder.receipts(Receipts::new(key, log));
    }
    let gateway = builder.build()?;
    serve(gateway, port, workers)
}

fn serve(gateway: Gateway, port: u16, workers: usize) -> std::io::Result<()> {
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()?
        .run(move |_| {
            let gateway = gateway.clone();
            async move {
                let addr = format!("127.0.0.1:{port}").parse().unwrap();
                if let Err(e) = gateway.serve(addr).await {
                    eprintln!("{e}");
                }
            }
        })
}
