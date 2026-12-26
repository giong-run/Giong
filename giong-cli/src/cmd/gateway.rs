//! `giong gateway` and `giong serve`: the giong-gateway command, run with
//! the same words. The gateway is a service on the giong runtime, which this
//! command does not link (it builds with the standard library alone), so it
//! comes as a command of its own: `cargo install giong-gateway`.
//!
//! On Unix the gateway replaces this process (Ctrl+C and SIGTERM reach it
//! directly); on Windows it runs as a child and its exit status is passed on.

use std::path::PathBuf;
use std::process::Command as Process;

use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::code::Code;
use crate::report::{Failure, Report};

pub const GATEWAY: Command = Command {
    name: "gateway",
    summary: "serve local model engines behind OpenAI's and Anthropic's APIs",
    usage: "giong gateway [--config <file>] [--listen <addr>]\n\n\
            Runs giong-gateway with the models of a configuration file (gateway.json by \
            default): OpenAI's API (/v1/chat/completions, /v1/completions, /v1/models) and \
            Anthropic's (/v1/messages) in front of llama.cpp, Ollama, MLX, vLLM and SGLang, \
            with a queue, routing, rate limits and /metrics. It listens on 127.0.0.1:4000 unless \
            --listen says otherwise; an address other machines reach needs API keys in the \
            file. The giong-gateway command comes from cargo install giong-gateway.",
    flags: &[
        Flag {
            name: "config",
            kind: Kind::Value,
            help: "the gateway's configuration file (default: gateway.json)",
        },
        Flag {
            name: "listen",
            kind: Kind::Value,
            help: "the address to listen on (default: 127.0.0.1:4000)",
        },
    ],
    max_words: 0,
    run: run_gateway,
};

pub const SERVE: Command = Command {
    name: "serve",
    summary: "serve one local model on 127.0.0.1:4000, starting its engine",
    usage: "giong serve <model> [--engine <engine>] [--port <port>]\n\n\
            Serves one model behind OpenAI's and Anthropic's APIs on 127.0.0.1 (port 4000 by \
            default). The model is a .gguf file (run by llama.cpp's llama-server), a Hugging \
            Face id such as Qwen/Qwen3-0.6B-GGUF (MLX on macOS, else llama.cpp, else vLLM; \
            the engine downloads it) or an Ollama name such as qwen3:8b. --engine picks one of \
            llama.cpp, ollama, mlx, vllm and sglang. The engine starts on the first request and \
            stops with the gateway. Runs giong-gateway serve, from cargo install giong-gateway.",
    flags: &[
        Flag {
            name: "engine",
            kind: Kind::Value,
            help: "llama.cpp, ollama, mlx, vllm or sglang (default: picked for the model)",
        },
        Flag {
            name: "port",
            kind: Kind::Value,
            help: "the gateway's port on 127.0.0.1 (default: 4000)",
        },
    ],
    max_words: 1,
    run: run_serve,
};

/// Both serve until stopped, printing as they go: there is no report to
/// give as one JSON document.
fn no_json(args: &Args) -> Result<(), Failure> {
    if args.json() {
        return Err(Failure::new(
            Code::USAGE,
            format!(
                "giong {} serves until it is stopped and has no JSON report",
                args.command
            ),
            format!("run giong {} without --json", args.command),
        ));
    }
    Ok(())
}

fn run_gateway(args: &Args) -> Result<Report, Failure> {
    no_json(args)?;
    let mut argv = Vec::new();
    for name in ["config", "listen"] {
        if let Some(v) = args.value(name) {
            argv.push(format!("--{name}"));
            argv.push(v.to_string());
        }
    }
    hand_over(argv)
}

fn run_serve(args: &Args) -> Result<Report, Failure> {
    no_json(args)?;
    let Some(model) = args.words.first() else {
        return Err(Failure::new(
            Code::USAGE,
            "giong serve needs a model",
            "give a .gguf file, a Hugging Face id (Qwen/Qwen3-0.6B-GGUF) or an Ollama name \
             (qwen3:8b); to run the service of this project instead: giong dev",
        ));
    };
    let mut argv = vec!["serve".to_string(), model.clone()];
    for name in ["engine", "port"] {
        if let Some(v) = args.value(name) {
            argv.push(format!("--{name}"));
            argv.push(v.to_string());
        }
    }
    hand_over(argv)
}

/// The giong-gateway command: next to this one (both come from
/// `cargo install` into the same directory), else on PATH.
fn gateway_program() -> PathBuf {
    let name = format!("giong-gateway{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

fn missing(err: std::io::Error) -> Failure {
    if err.kind() == std::io::ErrorKind::NotFound {
        Failure::new(
            Code::GATEWAY_MISSING,
            "giong-gateway is not next to this command or on PATH",
            "cargo install giong-gateway",
        )
    } else {
        Failure::new(
            Code::GATEWAY_MISSING,
            format!("giong-gateway could not be started: {err}"),
            "run giong-gateway --version to see what is wrong with it, or reinstall it with cargo install giong-gateway",
        )
    }
}

#[cfg(unix)]
fn hand_over(argv: Vec<String>) -> Result<Report, Failure> {
    use std::os::unix::process::CommandExt;
    // Returns only when it could not be run.
    let err = Process::new(gateway_program()).args(argv).exec();
    Err(missing(err))
}

#[cfg(not(unix))]
fn hand_over(argv: Vec<String>) -> Result<Report, Failure> {
    let status = Process::new(gateway_program())
        .args(argv)
        .status()
        .map_err(missing)?;
    // The gateway printed what went wrong; its status is the command's.
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateway_is_looked_for_next_to_this_command_then_on_path() {
        let p = gateway_program();
        let name = format!("giong-gateway{}", std::env::consts::EXE_SUFFIX);
        assert!(p.ends_with(&name), "{}", p.display());
    }

    #[test]
    fn json_is_refused_as_they_serve_until_stopped() {
        let args = crate::args::parse(
            &[
                "serve".to_string(),
                "qwen3:8b".to_string(),
                "--json".to_string(),
            ],
            SERVE.flags,
            SERVE.max_words,
        )
        .unwrap();
        let f = run_serve(&args).unwrap_err();
        assert!(f.to_string().starts_with("GIONG-E5000"), "{f}");
        assert!(f.to_string().contains("without --json"), "{f}");
    }

    #[test]
    fn a_missing_gateway_says_how_to_install_it() {
        let f = missing(std::io::Error::from(std::io::ErrorKind::NotFound));
        let text = f.to_string();
        assert!(text.starts_with("GIONG-E5099"), "{text}");
        assert!(text.contains("cargo install giong-gateway"), "{text}");
    }
}
