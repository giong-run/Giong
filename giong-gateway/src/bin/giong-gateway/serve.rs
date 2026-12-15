//! `giong-gateway serve <model>`: which engine runs the model, and how it
//! is started.
//!
//! The model is a GGUF file (given to llama.cpp's `llama-server -m`), a
//! Hugging Face id such as `Qwen/Qwen3-0.6B-GGUF` (MLX's
//! `mlx_lm.server` on macOS, else `llama-server -hf`, else `vllm serve`,
//! each downloading it on its first start) or an Ollama name such as
//! `qwen3:8b` (the Ollama server already running on 127.0.0.1:11434, else
//! `ollama serve` on a port of its own).

use std::path::{Path, PathBuf};
use std::time::Duration;

use giong_gateway::{Backend, Engine, ErrorKind, Gateway, Launch, Model};

/// The engines `--engine` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChoice {
    LlamaCpp,
    Ollama,
    Mlx,
    Vllm,
    Sglang,
}

impl EngineChoice {
    pub fn parse(name: &str) -> Option<EngineChoice> {
        Some(match name.to_ascii_lowercase().as_str() {
            "llama.cpp" | "llama_cpp" | "llama-cpp" | "llamacpp" => EngineChoice::LlamaCpp,
            "ollama" => EngineChoice::Ollama,
            "mlx" => EngineChoice::Mlx,
            "vllm" => EngineChoice::Vllm,
            "sglang" => EngineChoice::Sglang,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            EngineChoice::LlamaCpp => "llama.cpp",
            EngineChoice::Ollama => "Ollama",
            EngineChoice::Mlx => "MLX",
            EngineChoice::Vllm => "vLLM",
            EngineChoice::Sglang => "SGLang",
        }
    }

    /// The command that starts it.
    fn program(self, windows: bool) -> &'static str {
        match self {
            EngineChoice::LlamaCpp => "llama-server",
            EngineChoice::Ollama => "ollama",
            EngineChoice::Mlx => "mlx_lm.server",
            EngineChoice::Vllm => "vllm",
            EngineChoice::Sglang if windows => "python",
            EngineChoice::Sglang => "python3",
        }
    }

    /// How to install it, for the error that says it is missing.
    fn install(self, macos: bool) -> &'static str {
        match self {
            EngineChoice::LlamaCpp if macos => "brew install llama.cpp",
            EngineChoice::LlamaCpp => {
                "install llama.cpp (a release from github.com/ggml-org/llama.cpp, or your \
                 package manager) so llama-server is on PATH"
            }
            EngineChoice::Ollama => "install Ollama from ollama.com/download",
            EngineChoice::Mlx => "pip install mlx-lm (Apple silicon only)",
            EngineChoice::Vllm => "pip install vllm",
            EngineChoice::Sglang => "pip install sglang",
        }
    }
}

/// What `serve` looks at on this machine.
pub struct Machine {
    pub macos: bool,
    pub windows: bool,
    /// The engine commands found on PATH.
    pub found: Vec<&'static str>,
    /// An Ollama server answers on 127.0.0.1:11434.
    pub ollama_running: bool,
}

impl Machine {
    pub fn this() -> Machine {
        let windows = cfg!(windows);
        let found = [
            "llama-server",
            "ollama",
            "mlx_lm.server",
            "vllm",
            if windows { "python" } else { "python3" },
        ]
        .into_iter()
        .filter(|p| on_path(p))
        .collect();
        let ollama_running = std::net::TcpStream::connect_timeout(
            &([127, 0, 0, 1], 11434).into(),
            Duration::from_millis(300),
        )
        .is_ok();
        Machine {
            macos: cfg!(target_os = "macos"),
            windows,
            found,
            ollama_running,
        }
    }

    fn has(&self, e: EngineChoice) -> bool {
        self.found.contains(&e.program(self.windows))
    }
}

fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        dir.join(program).is_file()
            || (cfg!(windows) && dir.join(format!("{program}.exe")).is_file())
    })
}

/// How the model is served.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The model's name in requests.
    pub name: String,
    pub engine: EngineChoice,
    pub engine_label: String,
    /// The command the gateway starts, or what it uses that already runs.
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `None`: the engine already runs at `url`.
    pub start_timeout: Option<Duration>,
    pub url: String,
    pub engine_model: Option<String>,
    pub slots: u32,
}

impl Plan {
    pub fn gateway(&self) -> Result<Gateway, giong_gateway::Error> {
        let engine = match self.engine {
            EngineChoice::LlamaCpp => Engine::LlamaCpp,
            EngineChoice::Ollama => Engine::Ollama,
            EngineChoice::Mlx => Engine::Mlx,
            EngineChoice::Vllm => Engine::Vllm,
            EngineChoice::Sglang => Engine::Sglang,
        };
        let mut backend = Backend::url(&self.url).engine(engine).slots(self.slots);
        if let Some(m) = &self.engine_model {
            backend = backend.engine_model(m);
        }
        if let Some(timeout) = self.start_timeout {
            let mut launch = Launch::command(&self.program)
                .args(&self.args)
                .start_timeout(timeout);
            for (k, v) in &self.env {
                launch = launch.env(k, v);
            }
            backend = backend.launch(launch);
        }
        // A request may wait for the engine's first start (a download, a
        // model loaded from disk) as long as the start may take.
        let wait = self.start_timeout.unwrap_or(Duration::from_secs(60)) + Duration::from_secs(60);
        Gateway::builder()
            .model(Model::new(&self.name).backend(backend))
            .queue(1024, wait)
            .build()
    }
}

/// What the model names.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    File(PathBuf),
    HuggingFace,
    Ollama,
}

fn kind(model: &str) -> Kind {
    let path = Path::new(model);
    if model.to_ascii_lowercase().ends_with(".gguf")
        || path.is_file()
        || model.starts_with(['/', '.', '~', '\\'])
        || path.is_absolute()
    {
        return Kind::File(path.to_path_buf());
    }
    if model.contains('/') {
        Kind::HuggingFace
    } else {
        Kind::Ollama
    }
}

/// Picks the engine and its command line, or says why there is none.
pub fn plan(model: &str, engine: Option<EngineChoice>, m: &Machine) -> Result<Plan, String> {
    let kind = kind(model);
    let engine = match engine {
        Some(e) => {
            allowed(&kind, e, model)?;
            e
        }
        None => pick(&kind, model, m)?,
    };
    let program = engine.program(m.windows).to_string();
    let downloads = Duration::from_secs(3600);
    let loads = Duration::from_secs(300);
    let local = "http://127.0.0.1:{port}".to_string();
    let words = |w: &[&str]| -> Vec<String> { w.iter().map(|s| s.to_string()).collect() };
    let mut plan = Plan {
        name: model.to_string(),
        engine,
        engine_label: engine.label().to_string(),
        program,
        args: Vec::new(),
        env: Vec::new(),
        start_timeout: Some(loads),
        url: local,
        engine_model: None,
        slots: 4,
    };
    match (engine, &kind) {
        (EngineChoice::LlamaCpp, Kind::File(path)) => {
            if !path.is_file() {
                return Err(config(format!(
                    "{} is not a file",
                    path.display()
                ), "give the path of a .gguf file, or a Hugging Face id such as Qwen/Qwen3-0.6B-GGUF"));
            }
            plan.name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| model.to_string());
            plan.args = vec!["-m".to_string(), path.display().to_string()];
            plan.args.extend(words(&[
                "--host",
                "127.0.0.1",
                "--port",
                "{port}",
                "--parallel",
                "4",
            ]));
        }
        (EngineChoice::LlamaCpp, _) => {
            plan.args = vec!["-hf".to_string(), model.to_string()];
            plan.args.extend(words(&[
                "--host",
                "127.0.0.1",
                "--port",
                "{port}",
                "--parallel",
                "4",
            ]));
            plan.start_timeout = Some(downloads);
        }
        (EngineChoice::Mlx, _) => {
            plan.args = vec!["--model".to_string(), model.to_string()];
            plan.args
                .extend(words(&["--host", "127.0.0.1", "--port", "{port}"]));
            plan.start_timeout = Some(downloads);
            plan.slots = 1;
        }
        (EngineChoice::Vllm, _) => {
            plan.args = vec!["serve".to_string(), model.to_string()];
            plan.args
                .extend(words(&["--host", "127.0.0.1", "--port", "{port}"]));
            plan.start_timeout = Some(downloads);
            plan.slots = 64;
        }
        (EngineChoice::Sglang, _) => {
            plan.args = words(&["-m", "sglang.launch_server", "--model-path", model]);
            plan.args
                .extend(words(&["--host", "127.0.0.1", "--port", "{port}"]));
            plan.start_timeout = Some(downloads);
            plan.slots = 64;
        }
        (EngineChoice::Ollama, _) => {
            if matches!(kind, Kind::HuggingFace) {
                plan.engine_model = Some(format!("hf.co/{model}"));
            }
            if m.ollama_running {
                plan.program = "the Ollama server on 127.0.0.1:11434".to_string();
                plan.engine_label = "Ollama (already running)".to_string();
                plan.url = "http://127.0.0.1:11434".to_string();
                plan.start_timeout = None;
            } else {
                plan.args = words(&["serve"]);
                plan.env = vec![
                    ("OLLAMA_HOST".to_string(), "127.0.0.1:{port}".to_string()),
                    ("OLLAMA_NUM_PARALLEL".to_string(), "4".to_string()),
                ];
            }
        }
    }
    if plan.start_timeout.is_some() && !m.has(engine) {
        return Err(not_found(engine, m));
    }
    Ok(plan)
}

/// Whether `--engine` can run what the model names.
fn allowed(kind: &Kind, e: EngineChoice, model: &str) -> Result<(), String> {
    match (kind, e) {
        (Kind::File(_), EngineChoice::LlamaCpp) => Ok(()),
        (Kind::File(_), _) => Err(config(
            format!("{model} is a file, and serve gives files to llama.cpp only"),
            "use --engine llama.cpp, or give a Hugging Face id",
        )),
        (Kind::Ollama, EngineChoice::Ollama) => Ok(()),
        (Kind::Ollama, _) => Err(config(
            format!("{model:?} is an Ollama name, not a file or a Hugging Face id (org/name)"),
            "use --engine ollama, or give a .gguf file or a Hugging Face id",
        )),
        (Kind::HuggingFace, _) => Ok(()),
    }
}

/// The engine for the model when `--engine` is not given.
fn pick(kind: &Kind, model: &str, m: &Machine) -> Result<EngineChoice, String> {
    let lower = model.to_ascii_lowercase();
    let order: &[EngineChoice] = match kind {
        Kind::File(_) => &[EngineChoice::LlamaCpp],
        Kind::Ollama => &[EngineChoice::Ollama],
        // A GGUF repository (or a quantization after ':') is llama.cpp's;
        // an MLX one, MLX's.
        Kind::HuggingFace if lower.contains("gguf") || model.contains(':') => {
            &[EngineChoice::LlamaCpp]
        }
        Kind::HuggingFace if lower.contains("mlx") => &[EngineChoice::Mlx],
        Kind::HuggingFace if m.macos => &[
            EngineChoice::Mlx,
            EngineChoice::LlamaCpp,
            EngineChoice::Vllm,
        ],
        Kind::HuggingFace => &[EngineChoice::LlamaCpp, EngineChoice::Vllm],
    };
    let usable = |e: EngineChoice| m.has(e) || (e == EngineChoice::Ollama && m.ollama_running);
    order
        .iter()
        .copied()
        .find(|&e| usable(e))
        .ok_or_else(|| not_found(order[0], m))
}

fn not_found(e: EngineChoice, m: &Machine) -> String {
    let kind = ErrorKind::EngineNotFound;
    format!(
        "GIONG-E{n:04}: {}: {} ({}) is not on PATH. Fix: {}, or name another engine with \
         --engine. See https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
        kind.summary(),
        e.program(m.windows),
        e.label(),
        e.install(m.macos),
        n = kind.number(),
    )
}

fn config(detail: String, fix: &str) -> String {
    let kind = ErrorKind::Config;
    format!(
        "GIONG-E{n:04}: {}: {detail}. Fix: {fix}. See \
         https://github.com/giong-run/Giong/blob/main/docs/errors/E{n:04}.md",
        kind.summary(),
        n = kind.number(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(found: &[&'static str], macos: bool, ollama_running: bool) -> Machine {
        Machine {
            macos,
            windows: false,
            found: found.to_vec(),
            ollama_running,
        }
    }

    #[test]
    fn a_gguf_file_goes_to_llama_server() {
        let dir = std::env::temp_dir().join(format!("giong-gw-serve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("qwen3-0.6b-q8_0.gguf");
        std::fs::write(&file, b"GGUF").unwrap();
        let p = plan(
            file.to_str().unwrap(),
            None,
            &machine(&["llama-server"], false, false),
        )
        .unwrap();
        assert_eq!(p.engine, EngineChoice::LlamaCpp);
        assert_eq!(p.name, "qwen3-0.6b-q8_0");
        assert_eq!(p.program, "llama-server");
        assert_eq!(p.args[..2], ["-m".to_string(), file.display().to_string()]);
        assert!(p.args.windows(2).any(|w| w == ["--port", "{port}"]));
        assert_eq!(p.url, "http://127.0.0.1:{port}");
        assert!(p.gateway().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_or_engine_is_said() {
        let m = machine(&["llama-server"], false, false);
        let e = plan("/no/such/model.gguf", None, &m).unwrap_err();
        assert!(
            e.starts_with("GIONG-E4400") && e.contains("is not a file"),
            "{e}"
        );
        let e = plan("/no/such/model.gguf", None, &machine(&[], true, false)).unwrap_err();
        assert!(
            e.starts_with("GIONG-E4414") && e.contains("brew install llama.cpp"),
            "{e}"
        );
        let e = plan("Qwen/Qwen3-8B", Some(EngineChoice::Vllm), &m).unwrap_err();
        assert!(e.contains("vllm (vLLM) is not on PATH"), "{e}");
    }

    #[test]
    fn hugging_face_ids_go_to_mlx_on_macos_and_gguf_repos_to_llama_cpp() {
        let all = &["llama-server", "mlx_lm.server", "vllm"][..];
        let mac = machine(all, true, false);
        let linux = machine(all, false, false);
        let engine = |id: &str, m: &Machine| plan(id, None, m).unwrap().engine;
        assert_eq!(engine("Qwen/Qwen3-8B", &mac), EngineChoice::Mlx);
        assert_eq!(engine("Qwen/Qwen3-8B", &linux), EngineChoice::LlamaCpp);
        assert_eq!(
            engine("mlx-community/Qwen3-8B-4bit", &linux),
            EngineChoice::Mlx
        );
        assert_eq!(engine("Qwen/Qwen3-8B-GGUF", &mac), EngineChoice::LlamaCpp);
        assert_eq!(
            engine("unsloth/Qwen3-8B:Q4_K_M", &mac),
            EngineChoice::LlamaCpp
        );
        assert_eq!(
            engine("Qwen/Qwen3-8B", &machine(&["vllm"], false, false)),
            EngineChoice::Vllm
        );
        let p = plan("Qwen/Qwen3-8B-GGUF", None, &mac).unwrap();
        assert_eq!(p.args[..2], ["-hf", "Qwen/Qwen3-8B-GGUF"]);
        assert_eq!(p.name, "Qwen/Qwen3-8B-GGUF");
        assert_eq!(p.start_timeout, Some(Duration::from_secs(3600)));
        let p = plan("Qwen/Qwen3-8B", None, &mac).unwrap();
        assert_eq!((p.program.as_str(), p.slots), ("mlx_lm.server", 1));
    }

    #[test]
    fn ollama_names_use_the_running_server_or_start_one() {
        let p = plan("qwen3:8b", None, &machine(&[], false, true)).unwrap();
        assert_eq!(p.engine, EngineChoice::Ollama);
        assert_eq!(
            (p.url.as_str(), p.start_timeout),
            ("http://127.0.0.1:11434", None)
        );
        let p = plan("qwen3:8b", None, &machine(&["ollama"], false, false)).unwrap();
        assert_eq!(p.args, ["serve"]);
        assert_eq!(
            p.env[0],
            ("OLLAMA_HOST".to_string(), "127.0.0.1:{port}".to_string())
        );
        let p = plan(
            "Qwen/Qwen3-8B-GGUF",
            Some(EngineChoice::Ollama),
            &machine(&[], false, true),
        )
        .unwrap();
        assert_eq!(p.engine_model.as_deref(), Some("hf.co/Qwen/Qwen3-8B-GGUF"));
        let e = plan(
            "qwen3:8b",
            Some(EngineChoice::LlamaCpp),
            &machine(&["llama-server"], false, false),
        )
        .unwrap_err();
        assert!(e.contains("is an Ollama name"), "{e}");
    }

    #[test]
    fn engine_names() {
        for (name, e) in [
            ("llama.cpp", EngineChoice::LlamaCpp),
            ("llama_cpp", EngineChoice::LlamaCpp),
            ("Ollama", EngineChoice::Ollama),
            ("mlx", EngineChoice::Mlx),
            ("vllm", EngineChoice::Vllm),
            ("sglang", EngineChoice::Sglang),
        ] {
            assert_eq!(EngineChoice::parse(name), Some(e));
        }
        assert_eq!(EngineChoice::parse("lmstudio"), None);
    }
}
