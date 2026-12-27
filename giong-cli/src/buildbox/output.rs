//! What giong takes from the output of a build in the sandbox.
//!
//! A procedural macro is code inside the compiler, so whatever a compiler
//! says may be the macro's, and what looks like a line of cargo's may be too.
//! `giong dev` starts a program that such a line names and `giong fix` writes
//! what one suggests, both outside the sandbox. So the directories, the
//! programs and the packages are those `cargo metadata` named before the
//! build, which runs no crate's code. A line may pick among them, or make
//! giong more careful, and nothing else.

use std::fs;
use std::path::{Component, Path, PathBuf};

use giong_json::Value;

use super::real;
use crate::report::Edit;

/// The project, from `cargo metadata`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Known {
    target_dir: PathBuf,
    /// The directory of each package, and whether it is the project's own.
    packages: Vec<(PathBuf, bool)>,
    /// The names of their programs.
    programs: Vec<String>,
    /// The ids of the procedural macro crates that are the user's own and
    /// may use no crate of others.
    own_macros: Vec<String>,
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}

impl Known {
    /// `target_dir` is the real path of the target directory.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn of(meta: &Value, target_dir: &Path) -> Known {
        let mut known = Known {
            target_dir: target_dir.to_path_buf(),
            ..Known::default()
        };
        let packages: Vec<(PathBuf, &Value)> = meta["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| Some((real(Path::new(p["manifest_path"].as_str()?).parent()?), p)))
            .collect();
        let own = |p: &Value| p["source"].is_null();
        // By what the manifests say and not by the graph, which leaves out
        // what a feature adds. A crate's tests are not in its library.
        let all_own = |dir: &Path| {
            let (mut seen, mut left) = (vec![dir.to_path_buf()], vec![dir.to_path_buf()]);
            while let Some(dir) = left.pop() {
                let found = packages.iter().find(|(d, p)| *d == dir && own(p));
                let Some(uses) = found.and_then(|(_, p)| p["dependencies"].as_array()) else {
                    return false;
                };
                for dep in uses.iter().filter(|d| d["kind"] != "dev") {
                    let Some(dir) = dep["path"].as_str().map(real) else {
                        return false;
                    };
                    if !seen.contains(&dir) {
                        seen.push(dir.clone());
                        left.push(dir);
                    }
                }
            }
            true
        };
        for (dir, p) in &packages {
            known.packages.push((dir.clone(), own(p)));
            for t in p["targets"].as_array().into_iter().flatten() {
                let is = |kind: &str| own(p) && strings(&t["kind"]).any(|k| k == kind);
                if is("bin") {
                    known.programs.extend(t["name"].as_str().map(String::from));
                } else if is("proc-macro") && all_own(dir) {
                    known.own_macros.extend(p["id"].as_str().map(String::from));
                }
            }
        }
        known
    }

    /// The programs among `said`, the paths and names in cargo's messages
    /// about a build in the profile directory `profile`, each at the place
    /// where cargo puts it. An error when one is anywhere else, or when two
    /// messages do not agree: cargo's own message about a program it built is
    /// always there, so a forged one can stop giong and not lead it.
    pub fn programs(
        &self,
        profile: &str,
        said: Vec<(PathBuf, String)>,
    ) -> Result<Vec<(PathBuf, String)>, String> {
        let mut out: Vec<(PathBuf, String)> = Vec::new();
        for (path, name) in said {
            // A crate may have written both: neither may steer a terminal.
            let clean = |s: &str| s.replace(crate::build::steers, "?");
            let (shown, called) = (clean(&path.to_string_lossy()), clean(&name));
            let Some(place) = self.place(profile, &path, &name) else {
                return Err(format!(
                    "the build's output says that the program {called} is {shown}, which is no \
                     program of this project where cargo puts them"
                ));
            };
            match out.iter().find(|(_, n)| *n == name) {
                Some((other, _)) if *other != place => {
                    return Err(format!(
                        "the build's output says that the program {called} is {shown}, and also \
                         that it is {}",
                        clean(&other.to_string_lossy())
                    ))
                }
                Some(_) => {}
                None => out.push((place, name)),
            }
        }
        Ok(out)
    }

    /// `<target dir>/<profile>/<name>` or `<target dir>/<target>/<profile>/<name>`,
    /// if `path` is that and a plain file is there, not a link. No crate's
    /// code can write in those directories: it has its `OUT_DIR`, which is
    /// further down, and a private one.
    fn place(&self, profile: &str, path: &Path, name: &str) -> Option<PathBuf> {
        if !self.programs.iter().any(|p| p == name) || path.file_name()? != name {
            return None;
        }
        let dir = fs::canonicalize(path.parent()?).ok()?;
        let below = dir.strip_prefix(&self.target_dir).ok()?;
        let parts: Vec<Component> = below.components().collect();
        let is_profile = |c: &Component| c.as_os_str() == profile;
        match parts.as_slice() {
            [p] | [_, p] if is_profile(p) => {}
            _ => return None,
        }
        let place = dir.join(name);
        let plain = fs::symlink_metadata(&place).is_ok_and(|m| m.is_file());
        plain.then_some(place)
    }

    /// The procedural macros of others that a compiler of this build loaded,
    /// from cargo's messages. A macro can add a line to those, which only
    /// makes this list longer; it cannot take one away.
    pub fn strangers<'a>(&self, messages: impl Iterator<Item = &'a Value>) -> Vec<String> {
        let mut out: Vec<String> = messages
            .filter(|v| v["reason"] == "compiler-artifact")
            .filter(|v| strings(&v["target"]["kind"]).any(|k| k == "proc-macro"))
            .filter(|v| {
                let id = v["package_id"].as_str().unwrap_or("");
                !self.own_macros.iter().any(|own| own == id)
            })
            .map(|v| {
                let name = v["target"]["name"].as_str().unwrap_or("a crate");
                name.replace(crate::build::steers, "?")
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Whether `dir` is the directory of a package that is the project's own,
    /// or a dependency by its path.
    pub fn is_own(&self, dir: &Path) -> bool {
        let dir = real(dir);
        self.packages.iter().any(|(d, own)| *own && *d == dir)
    }

    /// Whether a suggestion in `message`, one of cargo's messages, may be
    /// applied as `edit`, whose file is relative to `root` or absolute: only
    /// to the Rust source of the package that was compiled, which is one of
    /// the project's own.
    pub fn may_edit(&self, message: &Value, root: &Path, edit: &Edit) -> bool {
        // With a nightly compiler a crate words this one itself, in its
        // `#[deprecated(suggestion = "...")]`: another name, or it is no such.
        let name = |c: char| c.is_alphanumeric() || matches!(c, '_' | ':');
        if message["message"]["code"]["code"] == "deprecated" && !edit.replacement.chars().all(name)
        {
            return false;
        }
        let package = message["manifest_path"]
            .as_str()
            .and_then(|m| Path::new(m).parent())
            .map(real);
        let Ok(file) = fs::canonicalize(root.join(&edit.file)) else {
            return false;
        };
        // The innermost package around the file is the one it is part of.
        let around = self
            .packages
            .iter()
            .filter(|(dir, _)| file.starts_with(dir))
            .max_by_key(|(dir, _)| dir.components().count());
        around.is_some_and(|(dir, own)| *own && Some(dir) == package.as_ref())
            && !file.starts_with(&self.target_dir)
            && file.extension().is_some_and(|e| e == "rs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("giong-output-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        real(dir)
    }

    fn write(path: PathBuf) -> PathBuf {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();
        path
    }

    /// Only the project's own programs, and only where cargo puts them.
    #[test]
    fn a_program_is_what_cargo_built_and_not_what_a_line_names() {
        let dir = scratch("programs");
        let target = dir.join("target");
        let known = Known {
            target_dir: target.clone(),
            programs: vec!["app".into(), "tool".into()],
            ..Known::default()
        };
        let app = write(target.join("debug/app"));
        let cross = write(target.join("x86_64-unknown-linux-musl/debug/app"));
        let said = |paths: &[&Path]| -> Vec<(PathBuf, String)> {
            let one = |p: &&Path| (p.to_path_buf(), "app".to_string());
            paths.iter().map(one).collect()
        };
        for good in [&app, &cross] {
            let found = known.programs("debug", said(&[good, good])).unwrap();
            assert_eq!(found, said(&[good]));
        }
        // Another profile's, a crate's own output by a like name or path, a
        // unit's file that cargo did not put there as a program.
        let bad = [
            write(target.join("release/app")),
            write(target.join("debug/build/evil-1/out/app")),
            write(target.join("debug/build/evil-1/out/payload.sh")),
            write(target.join("debug/build/evil-1/out/debug/app")),
            write(target.join("debug/deps/app")),
            write(target.join("app")),
            write(dir.join("debug/app")),
            target.join("debug/build/../app/../../../debug/app"),
            target.join("musl/debug/app"),
            PathBuf::from("app"),
            PathBuf::from("/"),
        ];
        for path in &bad {
            let e = known.programs("debug", said(&[path])).unwrap_err();
            assert!(e.contains("no program of this project"), "{e}");
            // Whatever cargo itself says before or after it.
            assert!(known.programs("debug", said(&[&app, path])).is_err());
            assert!(known.programs("debug", said(&[path, &app])).is_err());
        }
        // One that cargo built, but not now: the two do not agree.
        for two in [[&*app, &*cross], [&*cross, &*app]] {
            let e = known.programs("debug", said(&two)).unwrap_err();
            assert!(e.contains("and also"), "{e}");
        }
        // A program that is not of this project, by its name.
        let other = write(target.join("debug/other"));
        let e = known.programs("debug", vec![(other, "other".into())]);
        assert!(e.is_err());
        let e = known.programs("debug", vec![(app.clone(), "tool".into())]);
        assert!(e.is_err());
        let e = known.programs("debug", vec![("/x\u{1b}[2J".into(), "a\nb".into())]);
        assert!(!e.unwrap_err().contains(char::is_control));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_a_program_that_cargo_built() {
        use std::os::unix::fs::symlink;
        let dir = scratch("links");
        let target = dir.join("target");
        let known = Known {
            target_dir: target.clone(),
            programs: vec!["app".into()],
            ..Known::default()
        };
        let made = write(target.join("debug/build/evil-1/out/debug/app"));
        fs::create_dir_all(target.join("release")).unwrap();
        symlink(&made, target.join("release/app")).unwrap();
        symlink(made.ancestors().nth(2).unwrap(), target.join("musl")).unwrap();
        for (profile, path) in [("release", "release/app"), ("debug", "musl/debug/app")] {
            let said = vec![(target.join(path), "app".to_string())];
            assert!(known.programs(profile, said).is_err(), "{path}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A project with a macro crate of its own (`up`), one that can be built
    /// with a downloaded crate (`mixed`), one that uses that one (`over`), and
    /// a downloaded macro (`theirs`).
    fn metadata(root: &Path) -> Value {
        let path = |dir: &str| root.join(dir).to_string_lossy().into_owned();
        let registry = json!("registry+https://github.com/rust-lang/crates.io-index");
        let package = |id: &str, dir: &str, kind: &str, uses: Value| {
            let own = !dir.starts_with("vendor");
            json!({
                "id": id, "name": id, "dependencies": uses,
                "source": if own { Value::Null } else { registry.clone() },
                "manifest_path": root.join(dir).join("Cargo.toml").to_string_lossy(),
                "targets": [{"name": id, "kind": [kind]}],
            })
        };
        let at = |dir: &str| json!({"path": path(dir), "kind": Value::Null});
        let theirs = |kind: Value| json!({"source": registry, "kind": kind, "optional": true});
        json!({"packages": [
            package("app", "", "bin", json!([at("crates/up"), theirs(Value::Null)])),
            package("sub", "crates/sub", "lib", json!([])),
            package("up", "crates/up", "proc-macro", json!([at("crates/sub"), theirs(json!("dev"))])),
            package("mixed", "crates/mixed", "proc-macro", json!([theirs(json!("build"))])),
            package("over", "crates/over", "proc-macro", json!([at("crates/mixed")])),
            package("lost", "crates/lost", "proc-macro", json!([at("crates/none")])),
            package("theirs", "vendor/theirs", "proc-macro", json!([])),
            package("syn", "vendor/syn", "lib", json!([])),
        ]})
    }

    /// `giong dev` watches the packages that a build names: no others for a
    /// macro's line.
    #[test]
    fn a_line_names_no_directory_that_is_not_a_package_of_the_users() {
        let known = Known::of(&metadata(Path::new("/p")), Path::new("/p/target"));
        for own in ["/p", "/p/crates/up"] {
            assert!(known.is_own(Path::new(own)), "{own}");
        }
        for other in ["/p/vendor/syn", "/p/crates", "/home/u/.ssh", "/"] {
            assert!(!known.is_own(Path::new(other)), "{other}");
        }
    }

    #[test]
    fn a_macro_is_the_users_own_only_with_all_that_is_in_it() {
        let known = Known::of(&metadata(Path::new("/p")), Path::new("/p/target"));
        assert_eq!(known.programs, ["app"]);
        assert_eq!(known.own_macros, ["up"]);
        let unit = |id: &str, kind: &str| {
            json!({"reason": "compiler-artifact", "package_id": id,
                   "target": {"name": id, "kind": [kind]}})
        };
        let of = |units: &[Value]| known.strangers(units.iter());
        assert!(of(&[unit("up", "proc-macro"), unit("syn", "lib")]).is_empty());
        assert_eq!(of(&[unit("theirs", "proc-macro")]), ["theirs"]);
        assert_eq!(
            of(&[unit("theirs", "proc-macro"), unit("mixed", "proc-macro")]),
            ["mixed", "theirs"]
        );
        // One that cargo metadata did not name (a feature that was off).
        assert_eq!(of(&[unit("new", "proc-macro")]), ["new"]);
    }

    #[test]
    fn a_suggestion_edits_the_source_of_its_own_package() {
        let dir = scratch("edits");
        for f in [
            "src/main.rs",
            "Cargo.toml",
            ".cargo/config.toml",
            "crates/sub/src/lib.rs",
            "vendor/theirs/src/lib.rs",
            "target/debug/build/evil-1/out/gen.rs",
        ] {
            write(dir.join(f));
        }
        let known = Known::of(&metadata(&dir), &dir.join("target"));
        let from = |package: &str| json!({"manifest_path": dir.join(package).join("Cargo.toml").to_string_lossy()});
        let edit = |file: &str, replacement: &str| Edit {
            file: file.into(),
            start: 0,
            end: 0,
            replacement: replacement.into(),
        };
        let may =
            |package: &str, file: &str| known.may_edit(&from(package), &dir, &edit(file, "x;"));
        assert!(may("", "src/main.rs"));
        assert!(may("", dir.join("src/main.rs").to_str().unwrap()));
        assert!(may("crates/sub", "crates/sub/src/lib.rs"));
        for (package, file) in [
            ("", "Cargo.toml"),
            ("", ".cargo/config.toml"),
            ("", "crates/sub/src/lib.rs"),
            ("", "vendor/theirs/src/lib.rs"),
            ("", "target/debug/build/evil-1/out/gen.rs"),
            ("", "src/none.rs"),
            ("crates/sub", "src/main.rs"),
            ("crates/sub", "crates/sub/../../src/main.rs"),
            ("vendor/theirs", "src/main.rs"),
            // A downloaded crate is not the project's, wherever it lies.
            ("vendor/theirs", "vendor/theirs/src/lib.rs"),
            ("nowhere", "src/main.rs"),
        ] {
            assert!(!may(package, file), "{package}: {file}");
        }
        assert!(!known.may_edit(&json!({}), &dir, &edit("src/main.rs", "x;")));
        // The one suggestion that a crate words, by its attribute.
        let mut deprecated = from("");
        deprecated["message"] = json!({"code": {"code": "deprecated"}});
        for (text, may) in [("str::trim_start", true), ("f(); evil", false)] {
            let e = edit("src/main.rs", text);
            assert_eq!(known.may_edit(&deprecated, &dir, &e), may, "{text}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
