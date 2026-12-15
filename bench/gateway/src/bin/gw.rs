//! The gateway in front of one backend.
//!
//! gw PORT WORKERS UPSTREAM SLOTS

use giong_gateway::{Backend, Engine, Gateway, Model};

fn main() -> std::io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let port: u16 = a[1].parse().unwrap();
    let workers: usize = a[2].parse().unwrap();
    let slots: u32 = a[4].parse().unwrap();
    let gateway = Gateway::builder()
        .model(Model::new("m").backend(Backend::url(&a[3]).engine(Engine::LlamaCpp).slots(slots)))
        .queue(100_000, std::time::Duration::from_secs(60))
        .max_body(64 << 20)
        .build()?;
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
