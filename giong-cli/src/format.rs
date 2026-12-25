//! The project's source against `cargo fmt`: `giong check` says which files
//! differ, and `giong fix` and `giong new` format them.
//!
//! The CI that `giong new` writes begins with `cargo fmt --check`, as most
//! Rust projects' does, so a change that only `giong check` had seen failed
//! there first. rustfmt itself decides: its `rustfmt.toml` counts, and a
//! project with `disable_all_formatting = true` in it has nothing to say.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::code::Code;
use crate::project::{cargo, Project};
use crate::report::{Finding, Severity};
use crate::watch::SKIP;

/// Up to this many files that differ are a change to format, whatever the
/// rest of the project looks like.
const FEW: usize = 10;

/// How many files a finding names.
const NAMED: usize = 5;

/// The files that differ from what `cargo fmt` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unformatted {
    /// Relative to the project, with `/`, sorted.
    pub files: Vec<String>,
    /// Those outside the project, by their full path: `#[path]` can name one,
    /// and `cargo fmt` follows it. `giong fix` writes nothing out there.
    pub outside: Vec<String>,
    /// The file of the project that runs `cargo fmt` or rustfmt (its CI).
    pub asked_by: Option<&'static str>,
    /// Most of the project differs and nothing in it asks for rustfmt: it
    /// is written in a style of its own, so `giong fix` leaves it. With how
    /// many Rust files the project has.
    pub own_style: Option<usize>,
}

/// Runs `cargo fmt --check` on the workspace (or the packages that
/// `cargo_args` name with `-p`), as CI does. `None` when it cannot say:
/// rustfmt is not installed, or it could not read the code (the compiler
/// says why). Compiles nothing and takes none of cargo's locks, so it runs
/// beside a build.
pub fn check(project: &Project, cargo_args: &[String]) -> Option<Unformatted> {
    let (ok, stdout) = cargo_fmt(project, cargo_args, &["--check"], &["-l"])?;
    let (files, outside) = listed(&project.root, &stdout);
    if files.is_empty() && outside.is_empty() && !ok {
        return None;
    }
    let asked_by = asked_by(&project.root);
    let own_style = if files.len() <= FEW || asked_by.is_some() || configured(&project.root) {
        None
    } else {
        let total = rust_files(project, &packages(cargo_args));
        (files.len() * 2 > total).then_some(total.max(files.len()))
    };
    Some(Unformatted {
        files,
        outside,
        asked_by,
        own_style,
    })
}

/// How many Rust files the packages `chosen` have (all of the project's when
/// none is), their tests included.
fn rust_files(project: &Project, chosen: &[String]) -> usize {
    let mut dirs: Vec<PathBuf> = project
        .packages()
        .filter(|p| chosen.is_empty() || chosen.iter().any(|c| p["name"] == c.as_str()))
        .filter_map(|p| p["manifest_path"].as_str())
        .filter_map(|m| Path::new(m).parent().map(Path::to_path_buf))
        .collect();
    let mut n = 0;
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let (path, name) = (e.path(), e.file_name());
            let name = name.to_string_lossy();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_file() && name.ends_with(".rs") {
                n += 1;
            } else if kind.is_dir()
                && !SKIP.contains(&name.as_ref())
                && !name.starts_with('.')
                && !path.join("CACHEDIR.TAG").exists()
                // Another package: counted by itself when it is the project's.
                && !path.join("Cargo.toml").is_file()
            {
                dirs.push(path);
            }
        }
    }
    n
}

/// What `cargo fmt` would change, as rustfmt prints it, with the paths
/// relative to the project.
pub fn diff(project: &Project, cargo_args: &[String]) -> Option<String> {
    let (_, text) = cargo_fmt(project, cargo_args, &["--check"], &["--color", "never"])?;
    let root = format!("{}{}", project.root.display(), std::path::MAIN_SEPARATOR);
    Some(text.replace(&format!("Diff in {root}"), "Diff in "))
}

/// Formats the workspace, or the packages `cargo_args` name. `false` when
/// rustfmt could not.
pub fn write(project: &Project, cargo_args: &[String]) -> bool {
    cargo_fmt(project, cargo_args, &[], &[]).is_some_and(|(ok, _)| ok)
}

/// `cargo fmt <args> -- <rustfmt args>` in the project: whether it
/// succeeded, and its output.
fn cargo_fmt(
    project: &Project,
    cargo_args: &[String],
    args: &[&str],
    rustfmt: &[&str],
) -> Option<(bool, String)> {
    let mut cmd = cargo();
    cmd.arg("fmt")
        .args(args)
        .args(packages(cargo_args).iter().flat_map(|p| ["--package", p]))
        .arg("--")
        .args(rustfmt)
        .current_dir(&project.root)
        .stdin(Stdio::null());
    let out = cmd.output().ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// The names of the packages that arguments for `cargo check` choose, in each
/// way it takes them (`-p api`, `-papi`, `--package=api@1.0.0`): `cargo fmt`
/// takes only the name by itself, and formats every package without one.
fn packages(cargo_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = cargo_args.iter().map(String::as_str);
    while let Some(a) = args.next() {
        let spec = match a {
            // What follows is for clippy or rustc.
            "--" => break,
            "-p" | "--package" => args.next(),
            a => a.strip_prefix("--package=").or_else(|| {
                let joined = a.strip_prefix("-p")?;
                Some(joined.strip_prefix('=').unwrap_or(joined))
            }),
        };
        if let Some(spec) = spec {
            out.push(spec.split('@').next().unwrap_or(spec).to_string());
        }
    }
    out
}

/// The files rustfmt lists, one path a line: those in the project, and those
/// outside it. A file of both the library and a test comes twice.
fn listed(root: &Path, stdout: &str) -> (Vec<String>, Vec<String>) {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let (mut inside, mut outside) = (Vec::new(), Vec::new());
    for line in stdout.lines() {
        // The project may be reached by another name than rustfmt gives
        // (on macOS /var is /private/var, on Windows \\?\C:\).
        let full = match fs::canonicalize(line.trim()) {
            Ok(full) if full.is_file() => full,
            _ => continue,
        };
        match full.strip_prefix(&canonical) {
            Ok(rel) => inside.push(crate::report::portable(rel.display().to_string())),
            Err(_) => {
                let full = full.display().to_string();
                let full = full.strip_prefix(r"\\?\").unwrap_or(&full);
                outside.push(crate::report::portable(full.to_string()));
            }
        }
    }
    for files in [&mut inside, &mut outside] {
        crate::order::sort(files);
        files.dedup();
    }
    (inside, outside)
}

/// Whether the project configures rustfmt.
fn configured(root: &Path) -> bool {
    ["rustfmt.toml", ".rustfmt.toml"]
        .iter()
        .any(|f| root.join(f).is_file())
}

/// The project's own file that runs `cargo fmt`: its CI, a hook, a Makefile.
fn asked_by(root: &Path) -> Option<&'static str> {
    const FILES: &[&str] = &[
        ".gitlab-ci.yml",
        ".pre-commit-config.yaml",
        "Makefile",
        "justfile",
    ];
    let runs_fmt = |path: &Path| {
        fs::read_to_string(path).is_ok_and(|t| t.contains("cargo fmt") || t.contains("rustfmt"))
    };
    let workflows = fs::read_dir(root.join(".github/workflows"));
    if workflows
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| runs_fmt(&e.path()))
    {
        return Some("the CI in .github/workflows");
    }
    FILES.iter().copied().find(|f| runs_fmt(&root.join(f)))
}

/// `a.rs, b.rs and 3 more`.
pub fn named(files: &[String]) -> String {
    let shown = files[..files.len().min(NAMED)].join(", ");
    match files.len().saturating_sub(NAMED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

impl Unformatted {
    /// Every file that differs, the ones outside the project last.
    pub fn all(&self) -> Vec<String> {
        self.files.iter().chain(&self.outside).cloned().collect()
    }

    /// One finding for the whole project, however many files differ; `None`
    /// when none does.
    pub fn finding(&self) -> Option<Finding> {
        let all = self.all();
        let n = all.len();
        if n == 0 {
            return None;
        }
        let names = named(&all);
        if let Some(total) = self.own_style {
            return Some(
                Finding::new(
                    Code::NOT_FORMATTED,
                    Severity::Info,
                    format!(
                        "the project does not follow cargo fmt: {n} of its {total} files differ"
                    ),
                )
                .detail(names)
                .fix(
                    "cargo fmt formats all of it (best in a commit of its own); to keep the \
                     project's own style, put disable_all_formatting = true in rustfmt.toml, \
                     which also ends this finding",
                ),
            );
        }
        Some(
            Finding::new(
                Code::NOT_FORMATTED,
                Severity::Warning,
                if n == 1 {
                    "a file is not formatted as cargo fmt writes it".to_string()
                } else {
                    format!("{n} files are not formatted as cargo fmt writes them")
                },
            )
            .detail(match self.asked_by {
                Some(who) => format!("{names}; {who} asks for cargo fmt too"),
                None => names,
            })
            .fix(if self.outside.is_empty() {
                "cargo fmt formats them (giong fix does too, with its other fixes)"
            } else {
                "cargo fmt formats them; giong fix does not, because some are outside the project"
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unformatted(n: usize, own_style: bool) -> Unformatted {
        Unformatted {
            files: (0..n).map(|i| format!("src/f{i}.rs")).collect(),
            outside: Vec::new(),
            asked_by: None,
            own_style: own_style.then_some(n + 3),
        }
    }

    #[test]
    fn many_files_are_one_finding() {
        assert_eq!(unformatted(0, false).finding(), None);
        let one = unformatted(1, false).finding().unwrap();
        assert_eq!(
            (one.severity, one.detail.as_str()),
            (Severity::Warning, "src/f0.rs")
        );
        let many = unformatted(40, false).finding().unwrap();
        assert!(many.title.starts_with("40 files "), "{}", many.title);
        assert!(
            many.detail.ends_with("src/f4.rs and 35 more"),
            "{}",
            many.detail
        );
        // A project in a style of its own hears it once, as a fact.
        let own = unformatted(40, true).finding().unwrap();
        assert_eq!(own.severity, Severity::Info);
        assert!(own.fix.contains("disable_all_formatting"), "{}", own.fix);
    }

    #[test]
    fn the_packages_chosen_for_cargo_check_are_the_ones_formatted() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(
            packages(&args("--features x -p api --package=db --locked")),
            ["api", "db"]
        );
        // As cargo takes them too: `giong fix -- -papi` formatted every
        // package of the workspace.
        assert_eq!(
            packages(&args("-papi -p=db --package web@1.0.0")),
            ["api", "db", "web"]
        );
        assert!(packages(&args("--features p --profile dev -- -p x")).is_empty());
    }

    #[test]
    fn a_ci_that_runs_cargo_fmt_is_found() {
        let dir = std::env::temp_dir().join(format!("giong-format-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        fs::write(dir.join(".github/workflows/a.yml"), "run: cargo test\n").unwrap();
        assert_eq!(asked_by(&dir), None);
        fs::write(dir.join("Makefile"), "lint:\n\tcargo fmt --check\n").unwrap();
        assert_eq!(asked_by(&dir), Some("Makefile"));
        fs::write(dir.join(".github/workflows/b.yml"), "run: cargo fmt\n").unwrap();
        assert_eq!(asked_by(&dir), Some("the CI in .github/workflows"));
        assert!(!configured(&dir));
        fs::write(dir.join(".rustfmt.toml"), "").unwrap();
        assert!(configured(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }
}
