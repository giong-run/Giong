//! `giong check`: everything wrong with the project, in one report — the
//! compiler's errors and warnings, clippy's lints when clippy is installed,
//! whether the code is formatted ([`crate::format`]), the dependencies that
//! need Tokio ([`super::doctor::tokio_findings`]) and giong's own checks of
//! the source ([`crate::lint`]).
//!
//! Machine-applicable suggestions become edits that `giong fix` applies.
//! While `giong dev` runs, its last build is reported too.

use std::path::{Path, PathBuf};

use giong_json::{json, Value};

use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::build;
use crate::buildbox::{Switch, NO_SANDBOX, SANDBOX};
use crate::code::Code;
use crate::format;
use crate::host;
use crate::lint;
use crate::project::Project;
use crate::report::{Failure, Finding, Report, Severity};

pub const COMMAND: Command = Command {
    name: "check",
    summary: "compiler errors, clippy lints and giong's own checks, in one report",
    usage: "giong check [--no-clippy] [--sandbox | --no-sandbox] [-- cargo arguments]\n\n\
            Runs cargo clippy (or cargo check without clippy, or with --no-clippy) on every \
            target of the project, and giong's checks of the source: blocking calls in async \
            code (GIONG-E5006), listeners bound to a host name (GIONG-E5007), RefCell borrows \
            held across an .await (GIONG-E5008), dependencies that need the Tokio runtime \
            (GIONG-E5004). It also says when cargo fmt --check would fail (GIONG-E5078), once \
            for the whole project. Fixes that can be applied as they are come as edits (giong \
            fix applies them). Arguments after -- go to cargo, such as -- --features x.",
    flags: &[
        Flag {
            name: "no-clippy",
            kind: Kind::Switch,
            help: "run cargo check even when clippy is installed",
        },
        SANDBOX,
        NO_SANDBOX,
    ],
    max_words: 0,
    run,
};

fn run(args: &Args) -> Result<Report, Failure> {
    let project = Project::here()?;
    let sandbox = Switch::of(args, &project, &args.rest)?;
    sandbox.say();
    let wanted = !args.has("no-clippy");
    // `giong dev --warm` runs the same command ahead (src/cmd/warm.rs); a
    // warm build that runs now makes way rather than hold cargo's lock.
    super::warm::make_way(&project.root);
    let mut r = Report::new("check");
    // The formatting is looked at while cargo builds: it takes a fraction of
    // a second, and the report comes no later for it.
    let ((clippy, built), unformatted) = std::thread::scope(|s| {
        // In the packages that cargo is given, or a file of another one would
        // pass here and fail in CI.
        let fmt = s.spawn(|| format::check(&project, &cargo_args_with(&args.rest)));
        let built = compile(&project, wanted, &args.rest, &sandbox);
        (built, fmt.join().ok().flatten())
    });
    let (cargo_findings, took) = built?;
    let mut source = source_findings(&project);
    source.extend(super::doctor::tokio_findings(&project));
    let cargo_findings = drop_covered(cargo_findings, &source);
    let compiler = cargo_findings.len();
    for f in cargo_findings
        .into_iter()
        .chain(source.iter().cloned())
        .chain(
            unformatted
                .as_ref()
                .and_then(|u| u.finding(format::asked_by(&project.root))),
        )
    {
        r.push(f);
    }
    r.data(
        "tool",
        json!(if clippy {
            "cargo clippy"
        } else {
            "cargo check"
        }),
    );
    r.data("build_sandbox", sandbox.to_json());
    r.data("took_ms", json!(took.as_millis() as u64));
    r.data("compiler_findings", json!(compiler));
    r.data("giong_findings", json!(source.len()));
    // Null when cargo fmt could not say (rustfmt is not installed).
    r.data(
        "unformatted",
        json!(unformatted.as_ref().map(format::Unformatted::all)),
    );
    if let Some(dev) = dev_build(&project.root) {
        r.data("dev", dev);
    }
    let errors = r
        .findings()
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let others = r.findings().len() - errors;
    r.line(if r.findings().is_empty() {
        format!(
            "No problems found ({}{}, {}giong's checks).",
            if clippy {
                "cargo clippy"
            } else {
                "cargo check"
            },
            sandbox.words(),
            if unformatted.is_some() {
                "cargo fmt, "
            } else {
                ""
            }
        )
    } else {
        format!(
            "{errors} {}, {others} other {}{}:",
            if errors == 1 { "error" } else { "errors" },
            if others == 1 { "finding" } else { "findings" },
            if sandbox.is_on() {
                " (built in the sandbox)"
            } else {
                ""
            }
        )
    });
    if !clippy && !args.has("no-clippy") {
        r.line("(clippy is not installed: rustup component add clippy adds its lints)");
    }
    Ok(r)
}

/// What `cargo clippy` finds, or `cargo check` when clippy is not `wanted` or
/// not installed, and whether it was clippy. Asking whether it is installed
/// starts four programs one after the other where rustup installed cargo, and
/// every check would wait for them: so it is asked only after a run that
/// ended before the compiler said anything, as one without clippy does.
fn compile(
    project: &Project,
    wanted: bool,
    cargo_args: &[String],
    sandbox: &Switch,
) -> (bool, Result<Checked, Failure>) {
    if wanted {
        let built = cargo_findings(project, "clippy", cargo_args, sandbox);
        let refused = built
            .as_ref()
            .is_ok_and(|(findings, _)| findings.iter().any(|f| f.code == Code::CARGO_FAILED));
        if !refused || clippy_installed(&project.root) {
            return (true, built);
        }
    }
    (false, cargo_findings(project, "check", cargo_args, sandbox))
}

/// The findings of a cargo run, and how long it took.
type Checked = (Vec<Finding>, std::time::Duration);

fn cargo_findings(
    project: &Project,
    subcommand: &str,
    cargo_args: &[String],
    sandbox: &Switch,
) -> Result<Checked, Failure> {
    let outcome = build::run(
        &project.root,
        subcommand,
        &cargo_args_with(cargo_args),
        sandbox,
    )?;
    // The same warning comes once per target that compiles the file (lib and
    // test builds): keep one.
    let mut seen = std::collections::HashSet::new();
    let findings = outcome
        .findings
        .into_iter()
        .chain(outcome.manifest)
        .filter(|f| {
            let place = f.place.as_ref().map(|p| (p.file.clone(), p.line, p.column));
            seen.insert((f.title.clone(), place))
        })
        .collect();
    Ok((findings, outcome.took))
}

/// What `giong check` gives cargo after the subcommand and
/// [`build::MESSAGE_FORMAT`]: every target of the workspace, then the
/// arguments after `--`.
pub(crate) fn cargo_args_with(extra: &[String]) -> Vec<String> {
    let mut args = vec!["--workspace".to_string(), "--all-targets".to_string()];
    args.extend(extra.iter().cloned());
    args
}

/// Clippy's lints that one of giong's checks reports at the same line, with
/// more to say: each problem is reported once.
const COVERED: &[(&str, Code)] = &[(
    "[clippy::await_holding_refcell_ref]",
    Code::BORROW_ACROSS_AWAIT,
)];

fn drop_covered(cargo: Vec<Finding>, source: &[Finding]) -> Vec<Finding> {
    let line = |f: &Finding| {
        f.place
            .as_ref()
            .map(|p| (p.file.replace('\\', "/"), p.line))
    };
    cargo
        .into_iter()
        .filter(|c| {
            !COVERED.iter().any(|(lint, code)| {
                c.title.ends_with(lint)
                    && source
                        .iter()
                        .any(|s| s.code == *code && line(s).is_some() && line(s) == line(c))
            })
        })
        .collect()
}

/// giong's checks over every package's source (with their edits, which
/// `giong fix` applies).
pub fn source_findings(project: &Project) -> Vec<Finding> {
    let dirs: Vec<PathBuf> = project
        .packages()
        .filter_map(|p| p["manifest_path"].as_str())
        .filter_map(|m| Path::new(m).parent().map(Path::to_path_buf))
        .collect();
    let mut out = Vec::new();
    for file in lint::source_files(&dirs) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let shown = file
            .strip_prefix(&project.root)
            .unwrap_or(&file)
            .display()
            .to_string();
        // A bug in a check must not cost the whole report (and the JSON
        // document an agent waits for): that file's own checks are dropped.
        if let Ok(found) = std::panic::catch_unwind(|| lint::check_file(&text, &shown)) {
            out.extend(found);
        }
    }
    out
}

pub(crate) fn clippy_installed(dir: &Path) -> bool {
    // The cargo that runs the check, which `CARGO` may name.
    let cargo = crate::project::cargo();
    let cargo = cargo.get_program().to_string_lossy();
    host::output_in(dir, &cargo, &["clippy", "--version"]).is_some()
}

/// The last build of a `giong dev` that runs in this project.
fn dev_build(root: &Path) -> Option<Value> {
    let v = super::devctl::state_here(root)?;
    Some(json!({"build": v["build"], "service_pid": v["service_pid"], "listen": v["listen"]}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dependency the code never uses: Cargo 1.100 warns about it on
    /// stderr (`cargo::unused_dependencies`), and giong check reports it
    /// rather than "No problems found".
    #[test]
    fn reports_cargo_manifest_warnings() {
        if !crate::cmd::test::cargo_here() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("giong-check-test-{}-ud", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("dep/src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"ud\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\ndep = { path = \"dep\" }\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join("dep/Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("dep/src/lib.rs"), "pub fn f() {}\n").unwrap();
        // Only a cargo that has the lint says anything.
        let mut cmd = crate::project::cargo();
        cmd.args(["check", "--quiet"]).current_dir(&dir);
        crate::cmd::test::without_outer_build(&mut cmd);
        let plain = cmd.output().unwrap();
        let has_lint = String::from_utf8_lossy(&plain.stderr).contains("unused dependency");
        let project = Project::at(&dir).unwrap();
        let (found, _) = cargo_findings(&project, "check", &[], &Switch::off_for_test()).unwrap();
        let unused: Vec<&Finding> = found
            .iter()
            .filter(|f| f.title.contains("unused dependency `dep`"))
            .collect();
        if has_lint {
            assert_eq!(unused.len(), 1, "{found:?}");
            let place = unused[0].place.as_ref().unwrap();
            assert_eq!((place.file.as_str(), place.line), ("Cargo.toml", 7));
        } else {
            eprintln!("this cargo has no unused_dependencies lint");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_problem_giong_explains_is_reported_once() {
        let clippy = |line| {
            Finding::new(
                Code::LINT,
                Severity::Warning,
                "this `RefCell` reference is held across an await point [clippy::await_holding_refcell_ref]",
            )
            .at("src/main.rs", line, 13)
        };
        let ours =
            Finding::new(Code::BORROW_ACROSS_AWAIT, Severity::Error, "b").at("src/main.rs", 7, 13);
        let kept = drop_covered(vec![clippy(7), clippy(9)], &[ours]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].place.as_ref().unwrap().line, 9);
    }
}
