//! The Cargo project a command works on, found the way cargo finds it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use giong_json::Value;

use crate::code::Code;
use crate::dotenv;
use crate::manifest;
use crate::report::Failure;
use crate::watch::plain;

/// A Cargo project: the package or workspace that contains the current
/// directory.
#[derive(Debug, Clone)]
pub struct Project {
    /// The directory of the outermost Cargo.toml (the workspace root, or the package).
    pub root: PathBuf,
    /// Where cargo writes builds.
    pub target_dir: PathBuf,
    /// Where cargo keeps intermediate build files (`build.build-dir`): the
    /// target directory unless that is configured.
    pub build_dir: PathBuf,
    /// `cargo metadata` (without dependencies resolved twice).
    pub metadata: Value,
}

/// The nearest directory at or above `start` that holds a Cargo.toml.
pub fn find_manifest_dir(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| d.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

impl Project {
    /// The workspace root cargo names (where Cargo.lock is), else `root`.
    pub fn workspace_root(&self) -> PathBuf {
        self.metadata["workspace_root"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone())
    }

    /// The project around the current directory, read with `cargo metadata`.
    pub fn here() -> Result<Project, Failure> {
        let cwd = std::env::current_dir().map_err(|e| {
            Failure::new(
                Code::NOT_A_PROJECT,
                format!("the current directory cannot be read: {e}"),
                "run giong from inside a project",
            )
        })?;
        Project::at(&cwd)
    }

    pub fn at(dir: &Path) -> Result<Project, Failure> {
        if find_manifest_dir(dir).is_none() {
            return Err(Failure::new(
                Code::NOT_A_PROJECT,
                format!("no Cargo.toml in {} or above it", dir.display()),
                "run giong inside a project, or start one with giong new <name>",
            ));
        }
        Project::read(dir, &[])
    }

    /// The project that cargo, started in `dir`, builds with `args`, which
    /// have a `--manifest-path`, and what else a manifest may need to be read
    /// (`-Z`). Only cargo can say: it goes by the path as it is written, so by
    /// way of a link that may be another project than the one around the place
    /// where the link leads.
    pub fn of_manifest(dir: &Path, args: &[String]) -> Result<Project, Failure> {
        Project::read(dir, args)
    }

    fn read(dir: &Path, args: &[String]) -> Result<Project, Failure> {
        let out = Project::asks(dir, args).output().map_err(cargo_missing)?;
        Project::said(&out)
    }

    /// The cargo that says what the project around `dir` is.
    pub fn asks(dir: &Path, args: &[String]) -> Command {
        let mut cmd = cargo();
        cmd.args(["metadata", "--format-version", "1", "--no-deps"])
            .args(args)
            .current_dir(dir);
        cmd
    }

    /// The project, by what the cargo of [`Project::asks`] said.
    pub fn said(out: &Output) -> Result<Project, Failure> {
        if !out.status.success() {
            let err = crate::build::plain(&String::from_utf8_lossy(&out.stderr));
            // The line of a mistake in the file: ` --> Cargo.toml:4:2`.
            let place = err.lines().find_map(|l| l.trim().strip_prefix("--> "));
            let place = place.map_or(String::new(), |p| format!(" ({p})"));
            let toolchain = err.lines().find_map(crate::build::of_half_a_toolchain);
            return Err(Failure::new(
                Code::CARGO_FAILED,
                format!("cargo metadata failed: {}{place}", first_error(&err)),
                toolchain
                    .unwrap_or_else(|| "fix Cargo.toml (cargo metadata says what is wrong)".into()),
            ));
        }
        let metadata: Value = giong_json::parse_bytes(&out.stdout).map_err(|e| {
            Failure::new(
                Code::CARGO_FAILED,
                format!("cargo metadata printed something that is not JSON: {e}"),
                "update cargo: rustup update stable",
            )
        })?;
        let root = PathBuf::from(metadata["workspace_root"].as_str().unwrap_or("."));
        let target_dir = PathBuf::from(
            metadata["target_directory"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| root.join("target").display().to_string()),
        );
        let build_dir = metadata["build_directory"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| target_dir.clone());
        Ok(Project {
            root,
            target_dir,
            build_dir,
            metadata,
        })
    }

    /// The folders of the settings (`.env`) of the package around the
    /// current directory: the workspace's root and the package's own
    /// ([`dotenv::folders`]).
    pub fn settings_here(&self) -> Vec<PathBuf> {
        let package = std::env::current_dir()
            .ok()
            .and_then(|cwd| find_manifest_dir(&cwd))
            .unwrap_or_else(|| self.root.clone());
        dotenv::folders(&self.root, &package)
    }

    /// The packages of the workspace (not the dependencies).
    pub fn packages(&self) -> impl Iterator<Item = &Value> {
        self.metadata["packages"].as_array().into_iter().flatten()
    }

    /// The directories of [`Project::packages`].
    pub fn package_dirs(&self) -> Vec<PathBuf> {
        self.packages()
            .filter_map(|p| Path::new(p["manifest_path"].as_str()?).parent())
            .map(Path::to_path_buf)
            .collect()
    }

    /// The text of the root Cargo.toml.
    pub fn manifest(&self) -> String {
        fs::read_to_string(self.root.join("Cargo.toml")).unwrap_or_default()
    }
}

/// [`Project::settings_here`] for the package in `dir`, without a
/// [`Project`]. Cargo is asked for the workspace only when the package names
/// one, or there is a Cargo.toml above that could be one. When it gives no
/// answer (it is not installed, or the Cargo.toml of another member does not
/// parse right now), what the Cargo.toml files say is taken: `giong db` would
/// otherwise go over to another SQLite file until cargo reads the workspace
/// again.
pub fn settings_folders(dir: &Path) -> Vec<PathBuf> {
    let named = workspace_named(dir);
    let mut above = dir.ancestors().skip(1);
    let root = if named.is_some() || above.any(|d| d.join("Cargo.toml").is_file()) {
        let project = Project::at(dir).map(|p| p.root);
        project.ok().or(named).or_else(|| workspace_above(dir))
    } else {
        None
    };
    dotenv::folders(root.as_deref().unwrap_or(dir), dir)
}

/// Every Cargo.toml that can have a say in what cargo builds with
/// `--manifest-path <manifest>`, as far as the texts tell: that one, the one
/// that it names as its workspace, and all above.
pub fn manifests_around(manifest: &Path) -> Vec<PathBuf> {
    // cargo goes by the path as it is written. Where a link in it leads is one
    // more place to look at.
    let real = fs::canonicalize(manifest).unwrap_or_else(|_| manifest.to_path_buf());
    let mut all = Vec::new();
    for m in [manifest.to_path_buf(), plain(manifest), real] {
        let Some(dir) = m.parent() else { continue };
        all.extend(workspace_named(dir).map(|d| d.join("Cargo.toml")));
        all.extend(dir.ancestors().map(|d| d.join("Cargo.toml")));
        all.push(m);
    }
    all.sort();
    all.dedup();
    all
}

/// The workspace that the Cargo.toml of the package in `dir` names
/// (`package.workspace`), as one does that does not lie below it. `None` when
/// there is none: what `giong db up` makes would take the place it is to have.
pub fn workspace_named(dir: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let named = manifest::strings_of(&text, "package.workspace").pop()?;
    Some(plain(&dir.join(named))).filter(|d| d.join("Cargo.toml").is_file())
}

/// The nearest directory at or above `dir` whose Cargo.toml has a
/// `[workspace]` table that does not exclude `dir`, read from the text. As
/// for cargo, a member named by its own path is not excluded.
fn workspace_above(dir: &Path) -> Option<PathBuf> {
    let holds = |d: &&Path| {
        fs::read_to_string(d.join("Cargo.toml")).is_ok_and(|text| {
            let has = |setting: &str| {
                let paths = manifest::strings_of(&text, setting);
                paths.iter().any(|p| dir.starts_with(d.join(p)))
            };
            text.lines()
                .any(|l| l.trim_start().starts_with("[workspace"))
                && (!has("workspace.exclude") || has("workspace.members"))
        })
    };
    dir.ancestors().find(holds).map(Path::to_path_buf)
}

/// The most packages [`declared_packages`] follows.
const MAX_DECLARED: usize = 500;

/// The directories of the packages that the Cargo.toml files in `from` name
/// by path, and those that theirs name, `from` included. Read from the text:
/// it is for a build that failed, when cargo may not have come to the
/// package whose fix would mend it (its Cargo.toml does not parse, or it is
/// not there yet).
pub fn declared_packages(from: impl IntoIterator<Item = PathBuf>) -> BTreeSet<PathBuf> {
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    let mut next: Vec<PathBuf> = from.into_iter().collect();
    while let Some(dir) = next.pop() {
        if found.len() >= MAX_DECLARED || !found.insert(dir.clone()) {
            continue;
        }
        let text = fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
        for path in manifest::path_values(&text) {
            let named = plain(&dir.join(path));
            // A target's file, or a folder that is no package.
            let other = named.is_file() || (named.is_dir() && !named.join("Cargo.toml").is_file());
            if !other {
                next.push(named);
            }
        }
    }
    found
}

/// `cargo`, as the environment names it (`CARGO` when run through cargo).
pub fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// The file of this `giong`, to run it again. One that was replaced while it
/// runs, as `giong upgrade --self` and `cargo install` do under a `giong mcp`
/// that an agent keeps for hours, is named by its path, where the new one is:
/// Linux tells the old file, which has no name any more, as `giong (deleted)`.
pub fn this_giong() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    if let Some(path) = exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        if !exe.exists() {
            return Ok(PathBuf::from(path));
        }
    }
    Ok(exe)
}

pub fn cargo_missing(e: std::io::Error) -> Failure {
    Failure::new(
        Code::CARGO_FAILED,
        format!("cargo could not be started: {e}"),
        "install Rust with rustup (https://rustup.rs) and open a new terminal",
    )
}

/// The first line of the error in cargo's output, or its first line.
pub fn first_error(stderr: &str) -> String {
    // CARGO_TERM_COLOR=always (as CI sets) colours the output even when it
    // is captured: `\x1b[1m\x1b[91merror`.
    let stderr = crate::build::plain(stderr);
    let lines: Vec<String> = stderr.lines().map(String::from).collect();
    let error = crate::build::start_of_error(&lines).map(|at| &lines[at]);
    error
        .or_else(|| lines.iter().find(|l| l.trim_start().starts_with("error")))
        .or_else(|| lines.iter().find(|l| !l.trim().is_empty()))
        .map_or("no output", |l| l.trim())
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing in Cargo.toml is wrong when rustup has only a part of the
    /// toolchain.
    #[cfg(unix)]
    #[test]
    fn a_cargo_that_is_not_there_is_no_mistake_of_the_manifest() {
        let failed = |stderr: &str| {
            let out = Output {
                status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr: stderr.into(),
            };
            Project::said(&out).unwrap_err().fix
        };
        let fix = failed("error: missing manifest in toolchain '1.99.0-x86_64-pc-windows-gnu'\n");
        let run = "run rustup toolchain install 1.99.0-x86_64-pc-windows-gnu: ";
        assert!(fix.starts_with(run), "{fix}");
        assert!(failed("error: no targets\n").starts_with("fix Cargo.toml"));
    }

    #[test]
    fn manifest_dir_is_found_above() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        // CI's kernel VMs run the test binaries without the source tree.
        if !here.join("Cargo.toml").exists() {
            eprintln!("skipped: no source tree here");
            return;
        }
        assert_eq!(find_manifest_dir(&here.join("src")).as_deref(), Some(here));
    }

    /// Cargo reads no workspace while one member's Cargo.toml is half
    /// written: the others still belong to it, and `giong db` in one of them
    /// means the same SQLite file as before.
    #[test]
    fn a_member_keeps_its_workspace_while_cargo_cannot_read_it() {
        let d = std::env::temp_dir().join(format!("giong-cli-half-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let package = "[package]\nname = \"api\"\nversion = \"0.1.0\"\n";
        for (at, text) in [
            ("ws", "[workspace]\nmembers = [\"api\", \"web\"]\n"),
            ("ws/api", package),
            ("ws/web", "[pack"),
            ("alone", package),
            ("alone/tools/x", package),
            (
                "some",
                "[workspace]\nmembers = [\"tools/in\"]\nexclude = [\n    # Built alone.\n    \
                 \"tools\",\n]\n",
            ),
            ("some/tools/in", "[pack"),
            ("some/tools/out", "[pack"),
            ("beside", "[workspace]\nmembers = [\"../named\"]\n"),
            ("named", &format!("{package}workspace = \"../beside\"\n")),
            ("cloned", &format!("{package}workspace = \"../not-yet\"\n")),
        ] {
            fs::create_dir_all(d.join(at)).unwrap();
            fs::write(d.join(at).join("Cargo.toml"), text).unwrap();
        }
        let api = d.join("ws/api");
        assert_eq!(settings_folders(&api), [d.join("ws"), api]);
        // Cargo refuses this one for want of a target. No workspace above.
        let x = d.join("alone/tools/x");
        assert_eq!(settings_folders(&x), [x]);
        // As cargo reads `exclude`: a member that is named is no less one.
        let member = d.join("some/tools/in");
        assert_eq!(settings_folders(&member), [d.join("some"), member]);
        let out = d.join("some/tools/out");
        assert_eq!(settings_folders(&out), [out]);
        // The workspace that the package names is not above it.
        let named = d.join("named");
        assert_eq!(settings_folders(&named), [d.join("beside"), named]);
        // One that is not there yet: giong db would make its directory, and
        // git then clones nothing into it.
        let cloned = d.join("cloned");
        assert_eq!(settings_folders(&cloned), [cloned]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn packages_named_by_path_are_followed_through_their_manifests() {
        let d = std::env::temp_dir().join(format!("giong-cli-declared-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let write = |rel: &str, text: &str| {
            let p = d.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };
        write("app/src/main.rs", "");
        write(
            "app/Cargo.toml",
            "[[bin]]\npath = \"src/main.rs\"\n[dependencies]\na = { path = \"../a\" }\n\
             gone = { path = \"../gone\" }\n",
        );
        // `a` does not parse as TOML, and names the app again.
        write(
            "a/Cargo.toml",
            "oops\nb.path = \"./../b\"\napp.path = \"../app\"\n",
        );
        write("b/Cargo.toml", "[package.metadata]\npath = \"data\"\n");
        fs::create_dir_all(d.join("b/data")).unwrap();
        let want = ["a", "app", "b", "gone"].map(|p| d.join(p));
        assert_eq!(declared_packages([d.join("app")]), BTreeSet::from(want));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn first_error_line() {
        assert_eq!(
            first_error("warning: x\nerror: bad thing\n  more"),
            "error: bad thing"
        );
        assert_eq!(first_error("\nsomething\n"), "something");
        assert_eq!(first_error(""), "no output");
        assert_eq!(
            first_error(
                "\x1b[1m\x1b[92m   Compiling\x1b[0m x v0.1.0\n\x1b[1m\x1b[91merror\x1b[0m\x1b[1m: bad thing\x1b[0m\n"
            ),
            "error: bad thing"
        );
        // Cargo goes on without a package that it cannot read in a git
        // repository.
        assert_eq!(
            first_error(
                "error: unclosed table, expected `]`\n --> ../git/a/tests/bad/Cargo.toml:1:9\n\
                 error: no matching package named `nope` found\n"
            ),
            "error: no matching package named `nope` found"
        );
    }
}
