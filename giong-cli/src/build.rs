//! Runs `cargo build` / `cargo check` / `cargo clippy` with JSON messages and
//! turns the compiler's diagnostics into findings.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::code::Code;
use crate::leash::{kill_tree, leashed, let_go, Priority};
use crate::project::{cargo, cargo_missing};
use crate::report::{Edit, Failure, Finding, Severity};

/// What one cargo run produced.
#[derive(Debug, Default)]
pub struct Outcome {
    pub ok: bool,
    pub findings: Vec<Finding>,
    /// Rendered diagnostics, for people, errors first.
    pub rendered: Vec<String>,
    /// Executables built (path, target name).
    pub executables: Vec<(PathBuf, String)>,
    pub took: Duration,
    /// The last lines cargo itself wrote to stderr (dependency resolution,
    /// a manifest error), for when it failed before compiling.
    pub stderr_tail: Vec<String>,
    /// Cargo's own warnings about a manifest (its lints, such as
    /// `cargo::unused_dependencies`), which it writes as text on stderr.
    pub manifest: Vec<Finding>,
}

/// How [`run`] asks cargo for its messages. `giong dev --warm` passes the
/// same to the `giong check` it runs ahead.
pub const MESSAGE_FORMAT: &str = "--message-format=json-diagnostic-rendered-ansi";

/// How often [`run_unless`] asks whether to give the build up.
const ASK_EVERY: Duration = Duration::from_millis(25);

/// `cargo <subcommand> --message-format=json <args>` in `dir`.
pub fn run(dir: &Path, subcommand: &str, args: &[String]) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let mut cmd = cargo();
    set_up(&mut cmd, dir, subcommand, args);
    let mut child = cmd.spawn().map_err(cargo_missing)?;
    let err_thread = read_stderr(&mut child);
    let mut out = Outcome::default();
    let stdout = child.stdout.take().expect("piped");
    for line in lossy_lines(stdout) {
        message(&line, dir, &mut out);
    }
    let status = child.wait().map_err(cargo_missing)?;
    finish(&mut out, status, err_thread, start);
    Ok(out)
}

/// [`run`], but given up, with every process cargo started, as soon as
/// `give_up` says so (then `None`). It is asked every [`ASK_EVERY`].
pub fn run_unless(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Option<Outcome>, Failure> {
    let start = Instant::now();
    let program = cargo().get_program().to_os_string();
    let mut cmd = leashed(&program, Priority::Normal);
    set_up(&mut cmd, dir, subcommand, args);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        // No `sh` to hold the leash.
        Err(_) => return run(dir, subcommand, args).map(Some),
    };
    let err_thread = read_stderr(&mut child);
    let stdout = child.stdout.take().expect("piped");
    let (lines, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in lossy_lines(stdout) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    let mut out = Outcome::default();
    let mut asked = Instant::now();
    loop {
        match read.recv_timeout(ASK_EVERY.saturating_sub(asked.elapsed())) {
            Ok(line) => message(&line, dir, &mut out),
            Err(RecvTimeoutError::Timeout) => {}
            // Cargo's messages end when cargo does.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if asked.elapsed() >= ASK_EVERY {
            if give_up() {
                kill_tree(&mut child);
                return Ok(None);
            }
            asked = Instant::now();
        }
    }
    let_go(&mut child);
    let status = child.wait().map_err(cargo_missing)?;
    // What `sh` says when there is no such program.
    if status.code() == Some(127) && out.findings.is_empty() {
        return Err(cargo_missing(std::io::ErrorKind::NotFound.into()));
    }
    finish(&mut out, status, err_thread, start);
    Ok(Some(out))
}

fn set_up(cmd: &mut Command, dir: &Path, subcommand: &str, args: &[String]) {
    cmd.arg(subcommand)
        .arg(MESSAGE_FORMAT)
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The unit tests build small projects inside `cargo test`: not with the
    // outer run's sanitizer flags or target directory.
    #[cfg(test)]
    crate::cmd::test::without_outer_build(cmd);
}

/// The last lines of cargo's standard error, and its warnings about a
/// manifest among them.
type Stderr = std::thread::JoinHandle<(Vec<String>, Vec<Finding>)>;

fn read_stderr(child: &mut Child) -> Stderr {
    let stderr = child.stderr.take().expect("piped");
    std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        let mut manifest = ManifestWarnings::default();
        for line in lossy_lines(stderr) {
            manifest.line(&line);
            tail.push(line);
            if tail.len() > 40 {
                tail.remove(0);
            }
        }
        (tail, manifest.finish())
    })
}

fn message(line: &str, dir: &Path, out: &mut Outcome) {
    if let Ok(v) = giong_json::parse(line) {
        absorb(&v, dir, out);
    }
}

fn finish(out: &mut Outcome, status: ExitStatus, stderr: Stderr, start: Instant) {
    (out.stderr_tail, out.manifest) = stderr.join().unwrap_or_default();
    out.ok = status.success();
    out.took = start.elapsed();
    if !out.ok && !out.findings.iter().any(|f| f.severity == Severity::Error) {
        // cargo failed before the compiler said anything: a manifest error,
        // a dependency that cannot be fetched.
        let msg = out
            .stderr_tail
            .iter()
            .find(|l| l.contains("error"))
            .cloned()
            .unwrap_or_else(|| "cargo failed".into());
        out.findings.push(
            Finding::new(Code::CARGO_FAILED, Severity::Error, strip_ansi(&msg))
                .detail(strip_ansi(&out.stderr_tail.join("\n")))
                .fix(
                    "fix what cargo reports (run the same cargo command by hand to see all of it)",
                ),
        );
    }
}

/// Cargo's warnings about a manifest, from its stderr: a block that starts
/// with `warning: ` and points at a `Cargo.toml` line (` --> Cargo.toml:7:1`),
/// up to the next message or status line.
#[cfg(test)]
fn manifest_findings(lines: impl Iterator<Item = String>) -> Vec<Finding> {
    let mut m = ManifestWarnings::default();
    for l in lines {
        m.line(&l);
    }
    m.finish()
}

#[derive(Default)]
struct ManifestWarnings {
    /// The lines of the warning being read.
    block: Vec<String>,
    found: Vec<Finding>,
}

impl ManifestWarnings {
    fn line(&mut self, line: &str) {
        let line = strip_ansi(line);
        let status = line.starts_with("    ") && line.trim_start().starts_with(char::is_uppercase);
        if line.starts_with("warning: ") || line.starts_with("error") || status {
            self.end();
        }
        // "warning: `x` (manifest) generated 1 warning" sums up: not one.
        let starts = line.starts_with("warning: ") && !line.contains(" generated ");
        if starts || (!self.block.is_empty() && !status) {
            self.block.push(line);
        }
    }

    fn end(&mut self) {
        let block = std::mem::take(&mut self.block);
        let Some(first) = block.first() else { return };
        let place = block.iter().find_map(|l| {
            let at = l.trim_start().strip_prefix("--> ")?;
            let mut parts = at.rsplitn(3, ':');
            let column: u32 = parts.next()?.trim().parse().ok()?;
            let line: u32 = parts.next()?.parse().ok()?;
            let file = parts.next()?;
            (file == "Cargo.toml"
                || file.ends_with("/Cargo.toml")
                || file.ends_with("\\Cargo.toml"))
            .then(|| (file.to_string(), line, column))
        });
        let Some((file, line, column)) = place else {
            return;
        };
        let text = first.trim_start_matches("warning: ").to_string();
        // "= note: `cargo::unused_dependencies` is set to `warn` by default"
        let lint = block.iter().find_map(|l| {
            let rest = l.trim_start().strip_prefix("= note: `")?;
            let (name, _) = rest.split_once('`')?;
            name.starts_with("cargo::").then(|| name.to_string())
        });
        let title = match lint {
            Some(lint) => format!("{text} [{lint}]"),
            None => text,
        };
        let fix = block
            .iter()
            .find_map(|l| l.trim_start().strip_prefix("help: "))
            .map_or_else(
                || "cargo's message above says what to change in the manifest".to_string(),
                |h| format!("{h} (in {file})"),
            );
        self.found.push(
            Finding::new(Code::COMPILER_WARNING, Severity::Warning, title)
                .detail(block.join("\n").trim_end().to_string())
                .fix(fix)
                .at(file, line, column),
        );
    }

    fn finish(mut self) -> Vec<Finding> {
        self.end();
        self.found
    }
}

/// The lines of a stream, any bytes that are not UTF-8 replaced: a build script
/// or a test may print anything, and a reader that stopped at the first such line would
/// leave it writing into a closed pipe.
pub(crate) fn lossy_lines(stream: impl std::io::Read) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    std::iter::from_fn(move || {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
        }
    })
}

/// One JSON message of cargo.
pub fn absorb(v: &Value, dir: &Path, out: &mut Outcome) {
    match v["reason"].as_str() {
        Some("compiler-message") => {
            if let Some((finding, rendered)) = diagnostic(&v["message"], dir) {
                // Errors first, in the order they came; `rendered` stays
                // parallel to `findings`.
                let at = if finding.severity == Severity::Error {
                    out.findings
                        .iter()
                        .take_while(|f| f.severity == Severity::Error)
                        .count()
                } else {
                    out.findings.len()
                };
                out.findings.insert(at, finding);
                out.rendered.insert(at, rendered);
            }
        }
        Some("compiler-artifact") => {
            if let Some(exe) = v["executable"].as_str() {
                let name = v["target"]["name"].as_str().unwrap_or("").to_string();
                out.executables.push((PathBuf::from(exe), name));
            }
        }
        _ => {}
    }
}

/// A rustc or clippy diagnostic as a finding (errors and warnings; notes and
/// the "aborting due to" summary are left out).
pub fn diagnostic(m: &Value, dir: &Path) -> Option<(Finding, String)> {
    let level = m["level"].as_str()?;
    let severity = match level {
        "error" | "error: internal compiler error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => return None,
    };
    let text = m["message"].as_str().unwrap_or("").to_string();
    if text.starts_with("aborting due to")
        || text.ends_with("warnings emitted")
        || text.ends_with("warning emitted")
    {
        return None;
    }
    let lint = m["code"]["code"].as_str().unwrap_or("");
    let code = if severity == Severity::Error {
        Code::BUILD_FAILED
    } else if lint.starts_with("clippy::") {
        Code::LINT
    } else {
        Code::COMPILER_WARNING
    };
    let rendered = m["rendered"].as_str().unwrap_or(&text).to_string();
    let plain = strip_ansi(&rendered);
    let title = if lint.is_empty() {
        text.clone()
    } else {
        format!("{text} [{lint}]")
    };
    let mut f = Finding::new(code, severity, title).detail(plain.trim_end().to_string());
    f = f.fix(if lint.starts_with('E') {
        format!(
            "rustc --explain {lint} explains it; the compiler's message above says what to change"
        )
    } else if lint.starts_with("clippy::") {
        // The link clippy itself prints names the docs of the clippy that ran.
        let link = clippy_link(&plain).unwrap_or_else(|| {
            format!(
                "https://rust-lang.github.io/rust-clippy/master/#{}",
                lint.trim_start_matches("clippy::")
            )
        });
        format!("follow clippy's suggestion ({link})")
    } else {
        "the compiler's message above says what to change".to_string()
    });
    let spans = m["spans"].as_array().cloned().unwrap_or_default();
    if let Some(span) = spans.iter().find(|s| s["is_primary"] == true) {
        let file = span["file_name"].as_str().unwrap_or("").to_string();
        f = f.at(
            file,
            span["line_start"].as_u64().unwrap_or(1) as u32,
            span["column_start"].as_u64().unwrap_or(1) as u32,
        );
    }
    // Machine-applicable suggestions become edits giong fix can apply.
    let mut edits = Vec::new();
    collect_edits(m, dir, &mut edits);
    if !edits.is_empty() {
        f = f.edits(edits);
    }
    Some((f, rendered))
}

/// The lint's documentation link in clippy's message, for the version that ran.
fn clippy_link(rendered: &str) -> Option<String> {
    let at = rendered.find("https://rust-lang.github.io/rust-clippy/")?;
    let link: String = rendered[at..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '>' | '`'))
        .collect();
    Some(link)
}

/// A file cargo names relative to the workspace, or under it. A rooted path
/// counts as absolute everywhere: on Windows `/home/u/x.rs` has a root but no
/// drive, and `is_absolute` alone would take it for a project file.
fn in_project(path: &Path, dir: &Path) -> bool {
    use std::path::Component;
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let rooted = path
        .components()
        .next()
        .is_some_and(|c| matches!(c, Component::RootDir | Component::Prefix(_)));
    !rooted || path.starts_with(dir)
}

fn collect_edits(m: &Value, dir: &Path, edits: &mut Vec<Edit>) {
    for s in m["spans"].as_array().into_iter().flatten() {
        if s["suggestion_applicability"] == "MachineApplicable" {
            if let (Some(file), Some(start), Some(end), Some(rep)) = (
                s["file_name"].as_str(),
                s["byte_start"].as_u64(),
                s["byte_end"].as_u64(),
                s["suggested_replacement"].as_str(),
            ) {
                // Only files of the project, never of a dependency.
                if !in_project(Path::new(file), dir) {
                    continue;
                }
                edits.push(Edit {
                    file: file.to_string(),
                    start: start as usize,
                    end: end as usize,
                    replacement: rep.to_string(),
                });
            }
        }
    }
    for child in m["children"].as_array().into_iter().flatten() {
        collect_edits(child, dir, edits);
    }
}

/// Removes ANSI colour sequences.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;

    #[test]
    fn diagnostics_become_findings_with_edits() {
        let m = json!({
            "level": "warning",
            "message": "unused variable: `x`",
            "code": {"code": "unused_variables"},
            "rendered": "\u{1b}[33mwarning\u{1b}[0m: unused variable: `x`\n --> src/main.rs:2:9\n",
            "spans": [{"file_name": "src/main.rs", "line_start": 2, "column_start": 9,
                       "is_primary": true, "byte_start": 20, "byte_end": 21,
                       "suggestion_applicability": null, "suggested_replacement": null}],
            "children": [{"level": "help", "message": "prefix it", "spans": [
                {"file_name": "src/main.rs", "byte_start": 20, "byte_end": 21, "is_primary": true,
                 "suggestion_applicability": "MachineApplicable", "suggested_replacement": "_x"}]}]
        });
        let (f, rendered) = diagnostic(&m, Path::new("/p")).unwrap();
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(f.title, "unused variable: `x` [unused_variables]");
        assert!(f.detail.starts_with("warning: unused variable"));
        assert_eq!(f.place.as_ref().unwrap().line, 2);
        assert!(f.fixable);
        assert_eq!(f.edits[0].replacement, "_x");
        assert!(rendered.contains('\u{1b}'));
    }

    #[test]
    fn errors_come_first_and_summaries_are_dropped() {
        let mut out = Outcome::default();
        let warn = json!({"reason": "compiler-message", "message": {"level": "warning", "message": "w", "spans": []}});
        let err = json!({"reason": "compiler-message", "message": {"level": "error", "message": "mismatched types", "code": {"code": "E0308"}, "spans": []}});
        let summary = json!({"reason": "compiler-message", "message": {"level": "error", "message": "aborting due to 1 previous error", "spans": []}});
        let exe = json!({"reason": "compiler-artifact", "executable": "/p/target/debug/app", "target": {"name": "app"}});
        for v in [&warn, &err, &summary, &exe] {
            absorb(v, Path::new("/p"), &mut out);
        }
        assert_eq!(out.findings.len(), 2);
        assert_eq!(out.findings[0].title, "mismatched types [E0308]");
        assert!(out.findings[0].fix.contains("rustc --explain E0308"));
        assert_eq!(
            out.executables,
            [(PathBuf::from("/p/target/debug/app"), "app".to_string())]
        );
    }

    #[test]
    fn edits_outside_the_project_are_ignored() {
        let m = json!({"level": "warning", "message": "m", "spans": [
            {"file_name": "/home/u/.cargo/registry/x.rs", "byte_start": 1, "byte_end": 2, "is_primary": true,
             "suggestion_applicability": "MachineApplicable", "suggested_replacement": "y"}]});
        let (f, _) = diagnostic(&m, Path::new("/p")).unwrap();
        assert!(!f.fixable);
    }

    #[test]
    fn clippy_links_name_the_version_that_ran() {
        let text = "warning: x\n  = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero\n";
        assert_eq!(
            clippy_link(text).as_deref(),
            Some("https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero")
        );
        assert_eq!(clippy_link("warning: x"), None);
    }

    #[test]
    fn only_project_files_take_edits() {
        let p = Path::new("/p");
        assert!(in_project(Path::new("src/main.rs"), p));
        assert!(in_project(Path::new("/p/src/main.rs"), p));
        assert!(!in_project(Path::new("/home/u/.cargo/registry/x.rs"), p));
        assert!(!in_project(Path::new("../other/src/lib.rs"), p));
        assert!(!in_project(Path::new("src/../../x.rs"), p));
    }

    /// Cargo's own lints (`cargo::unused_dependencies`, Cargo 1.100) are
    /// text on stderr, not JSON messages: each becomes a warning at its
    /// manifest line, and nothing else cargo says does.
    #[test]
    fn cargo_lints_on_stderr_become_findings() {
        let stderr = "    Checking ud v0.1.0 (/p)\n\
            warning: unused dependency `dep`\n \
            --> Cargo.toml:7:1\n  |\n7 | dep = { path = \"dep\" }\n  | ^^^^^^^^^^^^^^^^^^^^^^\n  |\n  \
            = note: `cargo::unused_dependencies` is set to `warn` by default\n\
            help: consider removing the dependency on `dep`\n\
            warning: `ud` (manifest) generated 1 warning\n\
            warning: some/other/thing.rs is not a manifest\n --> src/main.rs:1:1\n\
            warning: unused manifest key: package.colour\n\
            \u{1b}[33mwarning\u{1b}[0m: unused dependency `b`\n --> member/Cargo.toml:9:1\n\
            \u{20}   Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.16s\n";
        let found = manifest_findings(stderr.lines().map(String::from));
        assert_eq!(found.len(), 2, "{found:?}");
        let f = &found[0];
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(
            f.title,
            "unused dependency `dep` [cargo::unused_dependencies]"
        );
        let place = f.place.as_ref().unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("Cargo.toml", 7, 1)
        );
        assert!(f.detail.contains("dep = { path"), "{}", f.detail);
        assert!(
            f.fix.contains("consider removing the dependency"),
            "{}",
            f.fix
        );
        assert!(!f.detail.contains("generated 1 warning"), "{}", f.detail);
        let place = found[1].place.as_ref().unwrap();
        assert_eq!((place.file.as_str(), place.line), ("member/Cargo.toml", 9));
        assert_eq!(found[1].title, "unused dependency `b`");
    }

    #[test]
    fn ansi_is_stripped() {
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: x"),
            "error: x"
        );
    }
}
