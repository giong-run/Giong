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

use crate::buildbox::flags_of;
use crate::code::Code;
use crate::project::{cargo, Project};
use crate::report::{Finding, Severity};
use crate::watch::{glob, SKIP};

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
    /// Most of the project differs: how many of its files, of how many, both
    /// counted in all of it, whichever packages were chosen. It is written in
    /// a style of its own, or for another rustfmt than the one here (a
    /// nightly one, or one with options), so `giong fix` leaves it.
    pub own_style: Option<(usize, usize)>,
}

/// Runs `cargo fmt --check` on the workspace (or the packages that
/// `cargo_args` choose), as CI does. `None` when it cannot say: rustfmt is
/// not installed, it could not read the code (the compiler says why), or
/// `cargo_args` choose no package of the project. Compiles nothing and takes
/// none of cargo's locks, so it runs beside a build.
pub fn check(project: &Project, cargo_args: &[String]) -> Option<Unformatted> {
    let differing = |cargo_args: &[String]| {
        let (ok, stdout) = cargo_fmt(project, cargo_args, &["--check"], &["-l"])?;
        let (files, outside) = listed(&project.root, &stdout);
        (ok || !files.is_empty() || !outside.is_empty()).then_some((files, outside))
    };
    let (files, outside) = differing(cargo_args)?;
    // The style is that of the project, whichever of its packages are chosen.
    let n = if files.is_empty() || packages(project, cargo_args)?.is_empty() {
        files.len()
    } else {
        differing(&[])?.0.len()
    };
    let own_style = (n > FEW)
        .then(|| (n, rust_files(project).max(n)))
        .filter(|(n, total)| n * 2 > *total);
    Some(Unformatted {
        files,
        outside,
        own_style,
    })
}

/// How many Rust files the project has, its tests included.
fn rust_files(project: &Project) -> usize {
    let mut dirs: Vec<PathBuf> = project
        .packages()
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
    let chosen = packages(project, cargo_args)?;
    let mut cmd = cargo();
    cmd.arg("fmt")
        .args(args)
        .args(chosen.iter().flat_map(|p| ["--package", p]))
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
/// way it takes them (`-p api`, `-papi`, `--package=api@1.0.0`, `--workspace
/// --exclude 'old-*'`, `--manifest-path api/Cargo.toml`): `cargo fmt` takes
/// only the name by itself, and formats every package without one. Empty when
/// they choose the whole project, and `None` when they choose nothing of it:
/// formatting everything then would write to files that nobody meant.
fn packages(project: &Project, cargo_args: &[String]) -> Option<Vec<String>> {
    let (mut chosen, mut excluded, mut manifest) = (Vec::new(), Vec::new(), Vec::new());
    let mut all = false;
    // What follows `--` is for clippy or rustc.
    let mut args = cargo_args.iter().take_while(|a| *a != "--");
    while let Some(word) = args.next() {
        for (flag, value) in flags_of(word) {
            let of_kind = match &*flag {
                "--workspace" | "--all" => {
                    all = true;
                    continue;
                }
                "-p" | "--package" => &mut chosen,
                "--exclude" => &mut excluded,
                "--manifest-path" => &mut manifest,
                _ => continue,
            };
            of_kind.extend(value.or_else(|| args.next().map(String::as_str)));
        }
    }
    let members: Vec<(&str, &str)> = project
        .packages()
        .filter_map(|p| Some((p["name"].as_str()?, p["manifest_path"].as_str()?)))
        .collect();
    // cargo runs in the root of the project, so a relative path starts there.
    let file = |path: &str| fs::canonicalize(project.root.join(path)).ok();
    let at = match manifest.pop() {
        // The manifest of the root chooses what none does.
        Some(path) if file(path) != file("Cargo.toml") => {
            let at = Some(file(path)?);
            Some(members.iter().find(|m| file(m.1) == at)?.0)
        }
        _ => None,
    };
    let any_is = |specs: &[&str], name: &str| {
        specs.iter().any(|spec| {
            let spec = spec.split('@').next().unwrap_or(spec);
            glob(spec.as_bytes(), name.as_bytes())
        })
    };
    let names: Vec<String> = members
        .iter()
        .map(|m| m.0)
        .filter(|name| {
            all || if chosen.is_empty() {
                at.is_none() || at == Some(*name)
            } else {
                any_is(&chosen, name)
            }
        })
        // One that names nothing leaves nothing out: cargo only warns of it.
        .filter(|name| !any_is(&excluded, name))
        .map(String::from)
        .collect();
    match names.len() {
        0 => None,
        n if n == members.len() => Some(Vec::new()),
        _ => Some(names),
    }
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

/// The project's own file that checks the formatting: its CI, a hook, a
/// Makefile.
pub fn asked_by(root: &Path) -> Option<&'static str> {
    const FILES: &[&str] = &[
        ".gitlab-ci.yml",
        ".pre-commit-config.yaml",
        "Makefile",
        "justfile",
    ];
    let checks = |path: &Path| fs::read_to_string(path).is_ok_and(|t| checks_format(&t));
    let workflows = fs::read_dir(root.join(".github/workflows"));
    if workflows
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| checks(&e.path()))
    {
        return Some("the CI in .github/workflows");
    }
    FILES.iter().copied().find(|f| checks(&root.join(f)))
}

/// Whether a line of a CI file, a hook or a Makefile has `cargo fmt` or
/// `rustfmt` with `--check`, which refuses code that is not formatted, by
/// whatever toolchain (`cargo +nightly fmt`). In a comment it refuses nothing.
fn checks_format(text: &str) -> bool {
    let text = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let code = text.lines().filter_map(|line| line.split('#').next());
    code.flat_map(|line| line.split(['&', ';', '|']))
        .filter_map(|command| {
            let call = |tool| command.split_once(tool).map(|(_, args)| args);
            let of_toolchain = || {
                let (_, args) = call("cargo +")?.split_once(' ')?;
                args.trim_start().strip_prefix("fmt")
            };
            call("cargo fmt")
                .or_else(|| call("rustfmt"))
                .or_else(of_toolchain)
        })
        .any(|args| {
            args.split([' ', ',', ']', '"', '\''])
                .any(|w| w == "--check")
        })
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
    /// when none does. A remark for a project in a style of its own, unless
    /// `asked_by` names what in it runs the check ([`asked_by`]).
    pub fn finding(&self, asked_by: Option<&str>) -> Option<Finding> {
        let all = self.all();
        let title = match (self.own_style, all.len()) {
            (_, 0) => return None,
            (Some((n, total)), _) => {
                format!("the project does not follow cargo fmt: {n} of its {total} files differ")
            }
            (None, 1) => "a file is not formatted as cargo fmt writes it".to_string(),
            (None, n) => format!("{n} files are not formatted as cargo fmt writes them"),
        };
        let severity = if self.own_style.is_some() && asked_by.is_none() {
            Severity::Info
        } else {
            Severity::Warning
        };
        let names = named(&all);
        let fix = match (self.own_style, asked_by) {
            (Some(_), Some(_)) => {
                "cargo fmt formats all of it (best in a commit of its own), with the toolchain \
                 and the options of that check; giong fix does not, because most files differ"
            }
            (Some(_), None) => {
                "cargo fmt formats all of it (best in a commit of its own); to keep the \
                 project's own style, put disable_all_formatting = true in rustfmt.toml, \
                 which also ends this finding"
            }
            _ if self.outside.is_empty() => {
                "cargo fmt formats them (giong fix does too, with its other fixes)"
            }
            _ => "cargo fmt formats them; giong fix does not, because some are outside the project",
        };
        Some(
            Finding::new(Code::NOT_FORMATTED, severity, title)
                .detail(match asked_by {
                    Some(who) => format!("{names}; {who} asks for cargo fmt too"),
                    None => names,
                })
                .fix(fix),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;

    fn unformatted(n: usize, own_style: bool) -> Unformatted {
        Unformatted {
            files: (0..n).map(|i| format!("src/f{i}.rs")).collect(),
            outside: Vec::new(),
            own_style: own_style.then_some((n, n + 3)),
        }
    }

    #[test]
    fn many_files_are_one_finding() {
        assert_eq!(unformatted(0, false).finding(None), None);
        let one = unformatted(1, false).finding(None).unwrap();
        assert_eq!(
            (one.severity, one.detail.as_str()),
            (Severity::Warning, "src/f0.rs")
        );
        let many = unformatted(40, false).finding(Some("Makefile")).unwrap();
        assert!(many.title.starts_with("40 files "), "{}", many.title);
        assert!(
            many.detail
                .ends_with("src/f4.rs and 35 more; Makefile asks for cargo fmt too"),
            "{}",
            many.detail
        );
        // A project in a style of its own hears it once, as a fact.
        let own = unformatted(40, true).finding(None).unwrap();
        assert_eq!(own.severity, Severity::Info);
        assert!(own.fix.contains("disable_all_formatting"), "{}", own.fix);
        // It fails its own check: with the way that works there.
        let own = unformatted(40, true).finding(Some("Makefile")).unwrap();
        assert_eq!(own.severity, Severity::Warning);
        assert!(own.fix.contains("giong fix does not"), "{}", own.fix);
    }

    #[test]
    fn the_packages_chosen_for_cargo_check_are_the_ones_formatted() {
        let dir = std::env::temp_dir().join(format!("giong-chosen-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut members = Vec::new();
        for name in ["api", "db", "old-api"] {
            let manifest = dir.join(name).join("Cargo.toml");
            fs::create_dir_all(dir.join(name)).unwrap();
            fs::write(&manifest, "").unwrap();
            members.push(json!({"name": name, "manifest_path": manifest.display().to_string()}));
        }
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        fs::create_dir_all(dir.join("elsewhere")).unwrap();
        fs::write(dir.join("elsewhere/Cargo.toml"), "").unwrap();
        let project = Project {
            root: dir.clone(),
            target_dir: dir.join("target"),
            build_dir: dir.join("target"),
            metadata: json!({"packages": members}),
        };
        let chosen = |args: &str| {
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            packages(&project, &args).map(|names| names.join(" "))
        };
        for (args, names) in [
            ("", ""),
            ("--features p --profile dev -- -p api", ""),
            ("--features x -p api --package=db --locked", "api db"),
            // As cargo takes them too: `giong fix -- -papi` formatted every
            // package of the workspace.
            ("-papi -p=db", "api db"),
            ("--package db@1.0.0", "db"),
            ("-p *api", "api old-api"),
            ("--workspace", ""),
            ("--workspace --exclude old-api", "api db"),
            ("--all --exclude=old-*", "api db"),
            ("--exclude old-api", "api db"),
            ("--manifest-path api/Cargo.toml", "api"),
            ("--manifest-path=./Cargo.toml", ""),
            ("--manifest-path api/Cargo.toml -p db", "db"),
            // And as newer ones do.
            ("-m api/Cargo.toml", "api"),
            ("-qmapi/Cargo.toml", "api"),
            ("-qp api -vFp", "api"),
            ("--manifest-path api/Cargo.toml --workspace", ""),
            // cargo only warns of an exclude that matches nothing.
            ("--workspace --exclude gone", ""),
            ("--workspace --exclude gone --exclude db", "api old-api"),
            // A dependency chosen beside a package is not the project's.
            ("-p api -p serde", "api"),
        ] {
            assert_eq!(chosen(args).as_deref(), Some(names), "{args}");
        }
        // Nothing of this project, or nothing that is understood: not all of
        // it instead.
        for args in [
            "-p serde",
            "-p file:///x/api#1.0.0",
            "--workspace --exclude *",
            "--manifest-path elsewhere/Cargo.toml",
            "--manifest-path elsewhere/Cargo.toml --workspace",
            "--manifest-path gone/Cargo.toml",
        ] {
            assert_eq!(chosen(args), None, "{args}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_ci_that_checks_the_formatting_is_found() {
        let dir = std::env::temp_dir().join(format!("giong-format-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        fs::write(dir.join(".github/workflows/a.yml"), "run: cargo test\n").unwrap();
        assert_eq!(asked_by(&dir), None);
        fs::write(dir.join("Makefile"), "lint:\n\tcargo fmt --check\n").unwrap();
        assert_eq!(asked_by(&dir), Some("Makefile"));
        fs::write(
            dir.join(".github/workflows/b.yml"),
            "run: cargo fmt --check\n",
        )
        .unwrap();
        assert_eq!(asked_by(&dir), Some("the CI in .github/workflows"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_check_of_the_formatting_is_told_from_its_name() {
        for text in [
            "      - run: cargo fmt --check",
            "      - run: \"cargo fmt --all -- --check\" # first",
            "      - run: |\r\n          cd api && cargo fmt --check\r\n",
            "      - run: cargo test; cargo fmt \\\n          -- --check",
            "script: [cargo fmt --check, cargo test]",
            "        entry: cargo fmt --all -- --check",
            "\t@rustfmt --edition 2021 --check src/lib.rs",
            "      - run: cargo +nightly fmt --all -- --check",
        ] {
            assert!(checks_format(text), "{text}");
        }
        for text in [
            "# cargo fmt --check is not for us",
            "      - run: cargo test # and no cargo fmt --check",
            "        components: clippy, rustfmt",
            "\tcp rustfmt.toml api/",
            // It changes the code and refuses none.
            "\tcargo fmt",
            "\tcargo fmt && cargo check --check-cfg x",
            "\tcargo fmt && prettier --check .",
            "      - run: cargo +nightly check --check-cfg x",
        ] {
            assert!(!checks_format(text), "{text}");
        }
    }
}
