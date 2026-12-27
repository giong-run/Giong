//! The `giong-gateway` command, which `giong gateway` and `giong serve` run:
//!
//! ```text
//! giong-gateway [--config gateway.json] [--listen 127.0.0.1:4000]
//! giong-gateway serve <model> [--engine llama.cpp|ollama|mlx|vllm|sglang] [--port 4000]
//! giong-gateway verify-receipt --public-key public-key.pem receipt.json
//! giong-gateway epp --pool-name <InferencePool> [--pool-namespace <namespace>]
//! ```
//!
//! The first serves the models of a configuration file
//! (`Gateway::from_config`); the second finds an engine for one model,
//! has the gateway start it on the first request, and serves it on
//! loopback. The third checks a signed receipt offline (exit status 0
//! when it holds, 1 when it does not). The fourth is an endpoint picker
//! for a Kubernetes `InferencePool` (`giong-gateway epp --help`). Errors are printed as their
//! `GIONG-E44xx` code, with the fix, and the exit status is 2 whenever it
//! could not serve, as for the `giong` command's failures.

mod serve;

use std::io::Write as _;
use std::net::SocketAddr;
use std::process::ExitCode;

use giong_gateway::Gateway;

const USAGE: &str = "\
giong-gateway [--config <file>] [--listen <addr>]
giong-gateway serve <model> [--engine <engine>] [--port <port>]
giong-gateway verify-receipt --public-key <file> <receipt.json>
giong-gateway epp --pool-name <name> [...]   (giong-gateway epp --help)

Serves OpenAI's API (/v1/chat/completions, /v1/completions, /v1/models)
and Anthropic's (/v1/messages) in front of local model engines.

  --config <file>    the gateway's configuration (default: gateway.json)
  --listen <addr>    where to listen (default: 127.0.0.1:4000); an address
                     other machines reach needs API keys in the file

serve runs one model: a GGUF file (llama.cpp), a Hugging Face id
(MLX on macOS, else llama.cpp, then vLLM), or an Ollama name (qwen3:8b).
The engine is started on the first request and stopped with the gateway.

  --engine <engine>  llama.cpp, ollama, mlx, vllm or sglang (default: picked)
  --port <port>      the gateway's port on 127.0.0.1 (default: 4000)

verify-receipt checks a receipt (the JSON of GET /v1/receipts/<n>, or -
for stdin) against the public key the gateway wrote to its receipts log
folder (public-key.pem): exit 0 when it holds, 1 when it does not.
";

/// A command line that is not valid: printed with the usage, exit 2.
struct Usage(String);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let epp = args.first().map(String::as_str) == Some("epp");
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", if epp { giong_gateway::EPP_USAGE } else { USAGE });
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("giong-gateway {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let run = if epp {
        Ok(epp_command(&args[1..]))
    } else if args.first().map(String::as_str) == Some("serve") {
        serve_command(&args[1..])
    } else if args.first().map(String::as_str) == Some("verify-receipt") {
        match verify_command(&args[1..]) {
            Ok(Ok(Ok(said))) => {
                println!("{said}");
                return ExitCode::SUCCESS;
            }
            Ok(Ok(Err(why))) => {
                eprintln!("receipt does not verify: {why}");
                return ExitCode::from(1);
            }
            Ok(Err(message)) => Ok(Err(message)),
            Err(usage) => Err(usage),
        }
    } else {
        gateway_command(&args)
    };
    match run {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(message)) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(Usage(message)) => {
            eprintln!(
                "GIONG-E4400: the gateway's configuration is not valid: {message}. \
                 Fix: giong-gateway --help shows the command line.\n\n{USAGE}"
            );
            ExitCode::from(2)
        }
    }
}

/// The words of a command line, and its `--name value` pairs.
type Parsed<'a> = (Vec<&'a str>, Vec<(&'a str, &'a str)>);

/// `--name value` pairs, each name at most once, and the words besides.
fn flags<'a>(args: &'a [String], names: &[&'a str]) -> Result<Parsed<'a>, Usage> {
    let mut words = Vec::new();
    let mut values: Vec<(&str, &str)> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let Some(name) = a.strip_prefix("--") else {
            words.push(a.as_str());
            continue;
        };
        let (name, inline) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (name, None),
        };
        let Some(&known) = names.iter().find(|n| **n == name) else {
            return Err(Usage(format!("there is no flag --{name}")));
        };
        let value = match inline {
            Some(v) => v,
            None => it
                .next()
                .map(String::as_str)
                .ok_or_else(|| Usage(format!("--{known} needs a value")))?,
        };
        if values.iter().any(|(n, _)| *n == known) {
            return Err(Usage(format!("--{known} is given twice")));
        }
        values.push((known, value));
    }
    Ok((words, values))
}

fn value<'a>(values: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    values.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

/// `giong-gateway [--config <file>] [--listen <addr>]`.
fn gateway_command(args: &[String]) -> Result<Result<(), String>, Usage> {
    let (words, values) = flags(args, &["config", "listen"])?;
    if let Some(w) = words.first() {
        return Err(Usage(format!("unexpected {w:?}")));
    }
    let config = value(&values, "config").unwrap_or("gateway.json");
    let addr = listen_addr(value(&values, "listen").unwrap_or("127.0.0.1:4000"))?;
    let gateway = match Gateway::from_config(config) {
        Ok(g) => g,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let _ = writeln!(
        std::io::stderr(),
        "giong-gateway: serving {config} on http://{addr}"
    );
    for m in gateway.status().models() {
        let _ = writeln!(
            std::io::stderr(),
            "  model {:?}: {} engine(s)",
            m.name(),
            m.backends().len()
        );
    }
    Ok(run(gateway, addr))
}

/// `giong-gateway serve <model> [--engine <engine>] [--port <port>]`.
fn serve_command(args: &[String]) -> Result<Result<(), String>, Usage> {
    let (words, values) = flags(args, &["engine", "port"])?;
    let model = match words.as_slice() {
        [m] => *m,
        [] => {
            return Err(Usage(
                "serve needs a model: a GGUF file, a Hugging Face id or an Ollama name".into(),
            ))
        }
        [_, extra, ..] => {
            return Err(Usage(format!(
                "unexpected {extra:?}: serve takes one model"
            )))
        }
    };
    let engine = match value(&values, "engine") {
        None => None,
        Some(e) => Some(serve::EngineChoice::parse(e).ok_or_else(|| {
            Usage(format!(
                "--engine {e:?} is not one of llama.cpp, ollama, mlx, vllm, sglang"
            ))
        })?),
    };
    let port: u16 = match value(&values, "port") {
        None => 4000,
        Some(p) => p
            .parse()
            .map_err(|_| Usage(format!("--port {p:?} is not a port number")))?,
    };
    let plan = match serve::plan(model, engine, &serve::Machine::this()) {
        Ok(p) => p,
        Err(message) => return Ok(Err(message)),
    };
    let gateway = match plan.gateway() {
        Ok(g) => g,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let _ = writeln!(
        std::io::stderr(),
        "giong-gateway: serving {:?} with {} on http://{addr}\n  \
         OpenAI: POST /v1/chat/completions, Anthropic: POST /v1/messages, model {:?}\n  \
         {} starts on the first request; its output follows.",
        plan.name,
        plan.engine_label,
        plan.name,
        plan.program
    );
    Ok(run(gateway, addr))
}

/// `giong-gateway verify-receipt --public-key <file> <receipt.json>`: what
/// the receipt says, or why it does not hold.
#[allow(clippy::type_complexity)]
fn verify_command(args: &[String]) -> Result<Result<Result<String, String>, String>, Usage> {
    let (words, values) = flags(args, &["public-key"])?;
    let Some(key) = value(&values, "public-key") else {
        return Err(Usage(
            "verify-receipt needs --public-key (public-key.pem in the receipts log folder)".into(),
        ));
    };
    let [receipt] = words.as_slice() else {
        return Err(Usage(
            "verify-receipt takes one receipt file (- for stdin)".into(),
        ));
    };
    let read = |path: &str| -> Result<Vec<u8>, String> {
        let got = if path == "-" {
            let mut b = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut b).map(|_| b)
        } else {
            std::fs::read(path)
        };
        got.map_err(|e| {
            format!(
                "GIONG-E4400: the gateway's configuration is not valid: cannot read {path}: {e}. \
                 Fix: give the path of an existing file."
            )
        })
    };
    let key = match read(key) {
        Ok(k) => k,
        Err(m) => return Ok(Err(m)),
    };
    let receipt = match read(receipt) {
        Ok(r) => r,
        Err(m) => return Ok(Err(m)),
    };
    Ok(Ok(giong_gateway::verify_receipt(&receipt, &key)))
}

fn listen_addr(text: &str) -> Result<SocketAddr, Usage> {
    text.parse().map_err(|_| {
        Usage(format!(
            "--listen {text:?} is not an address such as 127.0.0.1:4000"
        ))
    })
}

/// `giong-gateway epp`: the endpoint picker of one `InferencePool`, until
/// Ctrl+C or SIGTERM.
fn epp_command(args: &[String]) -> Result<(), String> {
    let epp = giong_gateway::Epp::from_args(args).map_err(|e| e.to_string())?;
    let runtime = giong::Builder::new()
        .shutdown_on_signals(true)
        .build()
        .map_err(|e| e.to_string())?;
    let failed = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen = failed.clone();
    runtime
        .run(move |_| {
            let epp = epp.clone();
            let failed = failed.clone();
            async move {
                if let Err(e) = epp.serve().await {
                    let mut f = failed.lock().unwrap_or_else(|e| e.into_inner());
                    if f.is_none() {
                        *f = Some(e.to_string());
                    }
                    giong::handle().shutdown();
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let message = seen.lock().unwrap_or_else(|e| e.into_inner()).take();
    match message {
        Some(m) => Err(m),
        None => Ok(()),
    }
}

/// Serves until Ctrl+C or SIGTERM; the engines started are killed then.
fn run(gateway: Gateway, addr: SocketAddr) -> Result<(), String> {
    #[allow(unused_mut)]
    let mut builder = giong::Builder::new().shutdown_on_signals(true);
    // "seal": true: a sandbox that opens no file by path and keeps
    // connecting, applied as far as the kernel allows; serving then seals
    // it, and fails with GIONG-E4418 unless seccomp was applied and proved.
    #[cfg(target_os = "linux")]
    if gateway.seals() {
        builder = builder.sandbox(giong::sandbox::Sandbox::best_effort());
    }
    let runtime = builder.build().map_err(|e| e.to_string())?;
    let failed = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen = failed.clone();
    runtime
        .run(move |_| {
            let gateway = gateway.clone();
            let failed = failed.clone();
            async move {
                if let Err(e) = gateway.serve(addr).await {
                    let mut f = failed.lock().unwrap_or_else(|e| e.into_inner());
                    if f.is_none() {
                        *f = Some(e.to_string());
                    }
                    giong::handle().shutdown();
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let message = seen.lock().unwrap_or_else(|e| e.into_inner()).take();
    match message {
        Some(m) => Err(m),
        None => Ok(()),
    }
}
