//! What decides whether a build runs in the sandbox: a flag of the command,
//! then the machine (`GIONG_BUILD_SANDBOX`), then the project (a line of its
//! `Cargo.toml`), and off when none of them says anything.
//!
//! The project's line is read in what cargo said of the project, which the
//! commands that build have asked for anyway: which `Cargo.toml` is the root,
//! and what TOML means, are cargo's to say. A line that says neither on nor
//! off is an error, never "off".

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use giong_json::{json, Value};

use super::{about_the_project, cargo_flag, real};
use crate::args::{Args, Flag, Kind};
use crate::code::Code;
use crate::project::{manifests_around, Project};
use crate::report::Failure;
use crate::toml::{self, Item};

// This help is part of the tool list of `giong mcp`, which has a size to keep;
// the other flag is for people only, and so has the words for both.
pub const SANDBOX: Flag = Flag {
    name: "sandbox",
    kind: Kind::Switch,
    help: "build sandboxed",
};
pub const NO_SANDBOX: Flag = Flag {
    name: "no-sandbox",
    kind: Kind::Switch,
    help: "build outside the sandbox (which Linux has): build scripts and macros then get the \
           network and your secrets. With neither flag GIONG_BUILD_SANDBOX=1 or 0 decides, then \
           build-sandbox in Cargo.toml",
};

/// The variable that decides for a machine.
const VARIABLE: &str = "GIONG_BUILD_SANDBOX";
/// The key that decides for a project, in the table `metadata.giong`.
pub const KEY: &str = "build-sandbox";

/// Who decided.
#[derive(Clone, Debug, PartialEq, Eq)]
enum By {
    Nobody,
    Flag,
    Variable,
    /// The line of a `Cargo.toml`: `<path>:<line>`.
    Project(String),
}

/// Whether to build in the sandbox, and who says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switch {
    on: bool,
    by: By,
    /// Whether the command has [`SANDBOX`] and [`NO_SANDBOX`].
    flags: bool,
    /// What a person should know about the decision, a sentence each.
    notes: Vec<String>,
}

/// What the project says: its line, when it has one, and notes.
type Line = (Option<(bool, String)>, Vec<String>);

impl Switch {
    /// Decides for a build of `project` with cargo's arguments `cargo`, for
    /// a command that has the two flags.
    pub fn of(args: &Args, project: &Project, cargo: &[String]) -> Result<Switch, Failure> {
        let flag = match (args.has(SANDBOX.name), args.has(NO_SANDBOX.name)) {
            (true, true) => {
                return Err(Failure::new(
                    Code::USAGE,
                    "--sandbox and --no-sandbox exclude each other",
                    "give one of them",
                ))
            }
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        // `giong check -- --manifest-path <another project's>`: cargo is asked
        // about that one only when its line, or its place, can matter.
        let away = cargo_flag(cargo, "--manifest-path")
            .map(|p| project.root.join(p))
            .filter(|p| !is_of(project, p));
        let at = || Project::of_manifest(&project.root, &about_the_project(cargo));
        let mut other = None;
        let switch = decide(
            flag,
            std::env::var_os(VARIABLE),
            || match &away {
                Some(p) => match at() {
                    Ok(project) => line(other.insert(project)),
                    // Nobody spoke of the sandbox: the build's own cargo then
                    // says what is wrong with that manifest. The line is in the
                    // root of its workspace, which may be any above it.
                    Err(_) if !manifests_around(p).iter().any(|m| has_the_key(m)) => {
                        Ok((None, Vec::new()))
                    }
                    Err(f) => Err(f),
                },
                None => line(project),
            },
            HERE,
        )?;
        let switch = switch.where_it_is_not_read(project, cargo);
        if switch.on && away.is_some() {
            let other = match other {
                Some(o) => o,
                None => at()?,
            };
            // By a link to its directory it is the same project.
            if real(&other.root) != real(&project.root) {
                switch.not_in_it(
                    "--manifest-path of another project",
                    &format!("run giong in {}", other.root.display()),
                )?;
            }
        }
        Ok(switch)
    }

    /// Decides for a command that builds and does not have the flags.
    pub fn without_flags(project: &Project) -> Result<Switch, Failure> {
        let mut s = decide(None, std::env::var_os(VARIABLE), || line(project), HERE)?;
        s.flags = false;
        Ok(s.where_it_is_not_read(project, &[]))
    }

    /// This, for a later build of the same command, decided anew by `of` when
    /// the project's line may have come since: a command can take minutes, and
    /// whoever saves the line may save a new dependency with it. cargo is asked
    /// only when a `Cargo.toml` that has a say has the key in it; one that it
    /// cannot read is an error then. What is on stays on.
    pub fn look_again(
        &self,
        project: &Project,
        cargo: &[String],
        of: impl FnOnce(&Project) -> Result<Switch, Failure>,
    ) -> Result<Switch, Failure> {
        let named = cargo_flag(cargo, "--manifest-path").unwrap_or("Cargo.toml");
        let members = project
            .packages()
            .filter_map(|p| p["manifest_path"].as_str())
            .map(PathBuf::from);
        let mut manifests = manifests_around(&project.root.join(named))
            .into_iter()
            .chain(members);
        if self.on || !self.is_the_projects() || !manifests.any(|m| has_the_key(&m)) {
            return Ok(self.clone());
        }
        of(&Project::at(&project.root)?)
    }

    /// With a note, when nobody has decided and [`VARIABLE`] is in a file that
    /// is for other programs: the tests and the service get what is in `.env`,
    /// and what cargo starts gets the `[env]` of its settings.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut, unused_variables))]
    fn where_it_is_not_read(mut self, project: &Project, cargo: &[String]) -> Switch {
        #[cfg(target_os = "linux")]
        if self.by == By::Nobody {
            let env = project.settings_here().into_iter().map(|d| d.join(".env"));
            let mut env = env.filter(|f| {
                let read = crate::dotenv::read(f);
                read.is_some_and(|(all, _)| all.iter().any(|v| v.key == VARIABLE))
            });
            let file = env
                .next()
                .or_else(|| super::linux::settings_with(&project.root, cargo, &["env", VARIABLE]));
            self.notes.extend(file.map(|f| {
                format!(
                    "{} sets {VARIABLE}, and giong does not read it there: this build runs \
                     without the sandbox (set it in the shell, or write {KEY} = true under \
                     [package.metadata.giong] or [workspace.metadata.giong] in {})",
                    f.display(),
                    project.root.join("Cargo.toml").display(),
                )
            }));
        }
        self
    }

    /// Decides for a build that belongs to no project: only the machine has
    /// a say.
    pub fn of_the_machine() -> Result<Switch, Failure> {
        let mut s = decide(
            None,
            std::env::var_os(VARIABLE),
            || Ok((None, Vec::new())),
            HERE,
        )?;
        s.flags = false;
        Ok(s)
    }

    /// A build without the sandbox, for tests of what comes after it.
    #[cfg(test)]
    pub fn off_for_test() -> Switch {
        decide(Some(false), None, || Ok((None, Vec::new())), HERE).unwrap()
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Whether a change of the project's `Cargo.toml` can change this.
    pub fn is_the_projects(&self) -> bool {
        matches!(self.by, By::Nobody | By::Project(_))
    }

    /// Whether somebody has decided, or one of `manifests` has the key in it
    /// somewhere, also when nobody can read the file as a whole.
    pub fn is_said<'a>(&self, mut manifests: impl Iterator<Item = &'a Path>) -> bool {
        self.by != By::Nobody || manifests.any(has_the_key)
    }

    /// What decided, for a message: "the build sandbox ({who})".
    pub fn who(&self) -> String {
        match &self.by {
            By::Nobody => "nothing asks for it".into(),
            By::Flag if !self.on => "--no-sandbox".into(),
            By::Flag => "--sandbox".into(),
            By::Variable => VARIABLE.into(),
            By::Project(place) => format!("{KEY} in {place}"),
        }
    }

    /// How to build without it, as the end of a sentence.
    pub fn off(&self) -> String {
        let how = match (&self.by, self.flags) {
            (By::Flag, _) => "--no-sandbox in place of --sandbox".into(),
            (_, true) => {
                format!("--no-sandbox for this build, {VARIABLE}=0 for this machine")
            }
            (_, false) => format!("{VARIABLE}=0"),
        };
        format!("build without the sandbox: {how}")
    }

    /// Fails, with the sandbox on, for `what`, which builds in a way that
    /// the sandbox does not cover: a build outside it is never made without
    /// a word.
    pub fn not_in_it(&self, what: &str, instead: &str) -> Result<(), Failure> {
        if !self.on {
            return Ok(());
        }
        Err(Failure::new(
            Code::BUILD_SANDBOX,
            format!("{what} cannot build in the sandbox ({}) yet", self.who()),
            format!("{instead}, or {}", self.off()),
        ))
    }

    /// The same for a build that is not of the project: its line asks for
    /// the sandbox around its own builds, so this one goes on with a word.
    pub fn not_the_projects(&self, what: &str, instead: &str) -> Result<(), Failure> {
        if let (true, By::Project(_)) = (self.on, &self.by) {
            eprintln!(
                "giong: {what} is not built in the sandbox: {} is for the builds of the project",
                self.who()
            );
            return Ok(());
        }
        self.not_in_it(what, instead)
    }

    /// " in the sandbox" after the word for a build, when it is.
    pub fn words(&self) -> &'static str {
        if self.on {
            " in the sandbox"
        } else {
            ""
        }
    }

    /// `build_sandbox` in the output of the commands that build.
    pub fn to_json(&self) -> Value {
        json!({
            "on": self.on,
            "by": match self.by {
                By::Nobody => Value::Null,
                By::Flag => json!("flag"),
                By::Variable => json!("variable"),
                By::Project(_) => json!("project"),
            },
            "notes": self.notes,
        })
    }

    /// What a person should know, a line each: [`Switch::say`] prints them.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Prints the notes on standard error, also with `--json`: a build that
    /// goes on without the sandbox that its project asks for says so.
    pub fn say(&self) {
        for n in &self.notes {
            eprintln!("giong: {n}");
        }
    }
}

/// Whether giong has a sandbox for this system at all.
const HERE: bool = cfg!(target_os = "linux");

fn decide(
    flag: Option<bool>,
    variable: Option<OsString>,
    line: impl FnOnce() -> Result<Line, Failure>,
    here: bool,
) -> Result<Switch, Failure> {
    let decided = |on, by, notes| Switch {
        on,
        by,
        flags: true,
        notes,
    };
    if let Some(on) = flag {
        return Ok(decided(on, By::Flag, Vec::new()));
    }
    if let Some(v) = variable {
        let on = match v.to_str().map(str::trim) {
            Some("1" | "on" | "true" | "yes") => true,
            Some("0" | "off" | "false" | "no") => false,
            _ => {
                return Err(Failure::new(
                    Code::USAGE,
                    format!("{VARIABLE} is {v:?}, which says neither on nor off"),
                    format!("set {VARIABLE} to 1 or 0, or unset it: the project then decides"),
                ))
            }
        };
        return Ok(decided(on, By::Variable, Vec::new()));
    }
    let (line, mut notes) = line()?;
    let Some((on, place)) = line else {
        return Ok(decided(false, By::Nobody, notes));
    };
    if on && !here {
        // A team shares the file, and some of it has no Linux.
        notes.push(format!(
            "{place} asks for the build sandbox, which giong has on Linux only: this build runs \
             without it"
        ));
    }
    Ok(decided(on && here, By::Project(place), notes))
}

/// Whether the key is somewhere in the text of `manifest`.
fn has_the_key(manifest: &Path) -> bool {
    let text = std::fs::read(manifest).unwrap_or_default();
    String::from_utf8_lossy(&text).contains(KEY)
}

/// Whether `manifest` is a `Cargo.toml` of `project`, by the text of the
/// path. No link is followed: cargo follows none either, and takes a
/// `Cargo.toml` that is a link into the project for one of another project.
/// Who is told "no" asks cargo ([`Project::of_manifest`]).
fn is_of(project: &Project, manifest: &Path) -> bool {
    manifest == project.root.join("Cargo.toml")
        || project
            .packages()
            .any(|p| p["manifest_path"].as_str().map(Path::new) == Some(manifest))
}

/// What the project's own `Cargo.toml` says: `[workspace.metadata.giong]` of
/// the root, or `[package.metadata.giong]` of the package there. A member's
/// is not read, and that is said.
fn line(project: &Project) -> Result<Line, Failure> {
    let manifests = || {
        project
            .packages()
            .filter_map(|p| p["manifest_path"].as_str())
    };
    let root = match (manifests().next(), manifests().nth(1)) {
        // A script is a workspace of its own, whatever is beside it.
        (Some(only), None) if !only.ends_with("Cargo.toml") => PathBuf::from(only),
        _ => project.root.join("Cargo.toml"),
    };
    let mut said: Option<(bool, String)> = None;
    let mut members = Vec::new();
    if let Some(of_workspace) = table(&project.metadata) {
        said = value(&root, "workspace", of_workspace)?;
    }
    for p in project.packages() {
        let Some(of_package) = table(p) else {
            continue;
        };
        let manifest = Path::new(p["manifest_path"].as_str().unwrap_or(""));
        if manifest != root {
            // `giong new` writes the table around a line that is a comment.
            if of_package.as_object().map_or(true, |t| !t.is_empty()) {
                members.push(place(manifest, "package", None));
            }
            continue;
        }
        let own = value(&root, "package", of_package)?;
        match (&said, &own) {
            (Some((a, at)), Some((b, and))) if a != b => {
                return Err(Failure::new(
                    Code::BUILD_SANDBOX,
                    format!("{at} and {and} say different things of {KEY}"),
                    "keep the one in [workspace.metadata.giong]",
                ))
            }
            _ => said = said.or(own),
        }
    }
    let mut notes = Vec::new();
    if !members.is_empty() {
        notes.push(format!(
            "{} not read: giong reads [workspace.metadata.giong] in the workspace's {}{}",
            match members.as_slice() {
                [one] => format!("{one} is"),
                many => format!("{} are", many.join(", ")),
            },
            root.display(),
            match said {
                Some(_) => "",
                None => ", which has no line: this build runs without the sandbox",
            }
        ));
    }
    let own = manifests().any(|m| Path::new(m) == root);
    let scope = if own { "package" } else { "workspace" };
    let others = manifests().map(Path::new).filter(|m| *m != root);
    for m in [&*root].into_iter().chain(others) {
        if said.is_some() {
            break;
        }
        if let Some(n) = misplaced(&read(m)) {
            notes.push(format!(
                "{}:{n} has {KEY} in a table that is not read: this build runs without the \
                 sandbox ({KEY} goes under [{scope}.metadata.giong]{})",
                m.display(),
                if m == root {
                    String::new()
                } else {
                    format!(" in {}", root.display())
                }
            ));
        }
    }
    Ok((said, notes))
}

/// The line, from 1, that gives [`KEY`] a value in a table where nobody looks
/// for it: one of giong's in another place (`[metadata.giong]`, `[giong]`) or
/// written another way (`[package.metadata.Giong]`), one around it
/// (`[package]`, `[workspace.metadata]`), or one of cargo's or of docs.rs, which
/// may be the last in the file (`[profile.release]`). cargo says nothing of
/// some of them.
fn misplaced(manifest: &Item) -> Option<usize> {
    const CARGOS: &[&str] = &[
        "badges",
        "bench",
        "bin",
        "build-dependencies",
        "dependencies",
        "dev-dependencies",
        "example",
        "features",
        "hints",
        "lib",
        "lints",
        "patch",
        "profile",
        "target",
        "test",
    ];
    let mut found: Option<usize> = None;
    manifest.walk(&mut |table, e| {
        let is_value = matches!(
            &e.item,
            Item::Bare(v) | Item::Text(v) if v == "true" || v == "false"
        );
        if e.key.replace('_', "-") != KEY || !is_value {
            return;
        }
        let giongs = |w: &&str| w.to_ascii_lowercase().contains("giong");
        // Any other tool's key of this name is its own.
        let wrong = match table {
            ["package" | "workspace", "metadata", "giong", ..] => false,
            _ if table.iter().any(giongs) => true,
            [] | ["metadata"] | ["package" | "workspace", "metadata"] => true,
            ["package" | "workspace", "metadata", "docs", "rs"] => true,
            ["package" | "workspace", "metadata", ..] => false,
            [first, ..] => CARGOS.contains(first) || ["package", "workspace"].contains(first),
        };
        if wrong {
            found = Some(found.map_or(e.line, |n| n.min(e.line)));
        }
    });
    found
}

/// What the text of `manifest` says, as far as it can be read.
fn read(manifest: &Path) -> Item {
    let text = std::fs::read_to_string(manifest).unwrap_or_default();
    if manifest.extension().map_or(true, |e| e == "toml") {
        return toml::parse(&text);
    }
    toml::parse(&frontmatter(&text))
}

/// The manifest in a script (`-Zscript`), at its lines: before all else, but
/// for a `#!` and empty lines, between two lines of as many dashes.
fn frontmatter(text: &str) -> String {
    let dashes = |line: &str| line.bytes().take_while(|b| *b == b'-').count();
    let mut fence = None;
    let mut out = String::new();
    for (n, line) in text.lines().enumerate() {
        match fence {
            None if line.trim().is_empty() || (n == 0 && line.starts_with("#!")) => {}
            None if dashes(line) >= 3 => fence = Some(dashes(line)),
            None => break,
            Some(many) if dashes(line) >= many => return out,
            Some(_) => out.push_str(line),
        }
        out.push('\n');
    }
    String::new()
}

/// The table `metadata.giong` in cargo's words on a workspace or a package.
/// There, whatever it is: TOML's `nan` comes as null.
fn table(of: &Value) -> Option<&Value> {
    of["metadata"].as_object()?.get("giong")
}

/// What `table`, the `[<scope>.metadata.giong]` of `manifest`, says.
fn value(manifest: &Path, scope: &str, table: &Value) -> Result<Option<(bool, String)>, Failure> {
    let wrong = |key: Option<&str>, what: String| {
        let place = place(manifest, scope, key);
        Err(Failure::new(
            Code::BUILD_SANDBOX,
            format!("{place}: {what}"),
            format!("write {KEY} = true or {KEY} = false under [{scope}.metadata.giong]"),
        ))
    };
    let Some(entries) = table.as_object() else {
        return wrong(None, format!("{scope}.metadata.giong is not a table"));
    };
    let mut said = None;
    for (key, value) in entries.iter() {
        if key != KEY {
            return wrong(
                Some(key),
                format!("[{scope}.metadata.giong] has no key {key:?}"),
            );
        }
        let Some(on) = value.as_bool() else {
            return wrong(Some(key), format!("{KEY} is neither true nor false"));
        };
        said = Some((on, place(manifest, scope, Some(key))));
    }
    Ok(said)
}

/// `<path>:<line>` of `key` in `[<scope>.metadata.giong]`, or of the table.
fn place(manifest: &Path, scope: &str, key: Option<&str>) -> String {
    let mut path = vec![scope, "metadata", "giong"];
    path.extend(key);
    match read(manifest).entry(&path) {
        Some(e) => format!("{}:{}", manifest.display(), e.line),
        None => manifest.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn said(on: bool) -> Result<Line, Failure> {
        Ok((Some((on, "/p/Cargo.toml:7".into())), Vec::new()))
    }

    fn nothing() -> Result<Line, Failure> {
        Ok((None, Vec::new()))
    }

    fn unread() -> Result<Line, Failure> {
        panic!("the project is not asked")
    }

    fn variable(v: &str) -> Option<OsString> {
        Some(v.into())
    }

    #[test]
    fn a_flag_goes_before_the_variable_and_that_before_the_project() {
        for (flag, var, line, want, by) in [
            (Some(true), "0", false, true, By::Flag),
            (Some(false), "1", true, false, By::Flag),
            (None, "1", false, true, By::Variable),
            (None, "0", true, false, By::Variable),
        ] {
            let s = decide(flag, variable(var), || said(line), true).unwrap();
            assert_eq!((s.on, &s.by), (want, &by), "{flag:?} {var} {line}");
            // Whoever comes first decides alone: a line that is wrong does
            // not stop a build that somebody switched off by hand.
            decide(flag, variable(var), unread, true).unwrap();
        }
        // A flag is taken whatever the variable says.
        assert!(decide(Some(true), variable("2"), unread, true).unwrap().on);
        for on in [true, false] {
            let s = decide(None, None, || said(on), true).unwrap();
            assert_eq!((s.on, s.by), (on, By::Project("/p/Cargo.toml:7".into())));
        }
        let s = decide(None, None, nothing, true).unwrap();
        assert_eq!((s.on, s.by), (false, By::Nobody));
        let wrong = || Err(Failure::new(Code::BUILD_SANDBOX, "wrong", "fix"));
        assert!(decide(None, None, wrong, true).is_err());
    }

    #[test]
    fn the_variable_says_on_or_off_or_is_a_mistake() {
        for v in ["1", "on", "true", "yes", " 1\n"] {
            assert!(decide(None, variable(v), unread, true).unwrap().on, "{v:?}");
        }
        for v in ["0", "off", "false", "no"] {
            let s = decide(None, variable(v), || said(true), true).unwrap();
            assert!(!s.on, "{v:?}");
        }
        for v in ["", "2", "ja", "offf", "sandbox"] {
            let f = decide(None, variable(v), unread, true).unwrap_err();
            assert_eq!(f.code, Code::USAGE, "{v:?}");
            assert!(f.what.contains("GIONG_BUILD_SANDBOX"), "{}", f.what);
        }
    }

    /// macOS and Windows: a person who asks gets an error (from
    /// `Build::prepare`), a project's line gets a build and a sentence.
    #[test]
    fn without_a_sandbox_the_projects_line_is_said_and_the_build_goes_on() {
        let s = decide(None, None, || said(true), false).unwrap();
        assert!(!s.on);
        let [note] = &s.notes[..] else {
            panic!("{:?}", s.notes)
        };
        assert!(
            note.starts_with("/p/Cargo.toml:7 ") && note.ends_with("runs without it"),
            "{note}"
        );
        let doc = s.to_json();
        assert_eq!((&doc["on"], &doc["by"]), (&json!(false), &json!("project")));
        assert_eq!(doc["notes"], json!([note]));
        assert_eq!(s.words(), "");
        s.not_in_it("x", "y").unwrap();
        // Switched off, there is nothing to say.
        let s = decide(None, None, || said(false), false).unwrap();
        assert_eq!((s.on, s.notes.len()), (false, 0));
        assert!(decide(Some(true), None, unread, false).unwrap().on);
        assert!(decide(None, variable("1"), unread, false).unwrap().on);
    }

    #[test]
    fn a_message_names_what_switched_it_on_and_how_to_switch_that_off() {
        let of = |flag, var: Option<OsString>| {
            decide(flag, var, || said(true), true)
                .unwrap()
                .not_in_it("a thing", "do another")
                .unwrap_err()
        };
        let f = of(Some(true), None);
        assert!(f.what.contains("(--sandbox)"), "{}", f.what);
        assert!(
            f.fix.ends_with("--no-sandbox in place of --sandbox"),
            "{}",
            f.fix
        );
        let f = of(None, variable("1"));
        assert!(f.what.contains("(GIONG_BUILD_SANDBOX)"), "{}", f.what);
        let f = of(None, None);
        assert!(
            f.what.contains("(build-sandbox in /p/Cargo.toml:7)"),
            "{}",
            f.what
        );
        assert_eq!(
            f.fix,
            "do another, or build without the sandbox: --no-sandbox for this build, \
             GIONG_BUILD_SANDBOX=0 for this machine"
        );
        let mut s = decide(None, None, || said(true), true).unwrap();
        s.flags = false;
        assert_eq!(s.off(), "build without the sandbox: GIONG_BUILD_SANDBOX=0");
        // Off, too: `giong dev` says who asked for another build than runs.
        for (flag, var, line, who) in [
            (Some(false), None, true, "--no-sandbox"),
            (None, variable("0"), true, "GIONG_BUILD_SANDBOX"),
            (None, None, false, "build-sandbox in /p/Cargo.toml:7"),
        ] {
            let s = decide(flag, var, || said(line), true).unwrap();
            assert_eq!((s.on, &*s.who()), (false, who));
        }
    }

    #[test]
    fn both_flags_are_a_mistake_and_another_manifest_is_found() {
        let words = |l: &str| l.split(' ').map(String::from).collect::<Vec<_>>();
        let args = crate::args::parse(
            &words("check --sandbox --no-sandbox"),
            &[SANDBOX, NO_SANDBOX],
            0,
        )
        .unwrap();
        let project = Project {
            root: "/p".into(),
            target_dir: "/p/target".into(),
            build_dir: "/p/target".into(),
            metadata: Value::Null,
        };
        let f = Switch::of(&args, &project, &[]).unwrap_err();
        assert_eq!(f.code, Code::USAGE);
        // Neither of these asks cargo, which would find no project here:
        // a flag has decided, and the root's own Cargo.toml is no other's.
        let with = |flag: &str, manifest: &str| {
            let args = crate::args::parse(&words(flag), &[SANDBOX, NO_SANDBOX], 0).unwrap();
            Switch::of(&args, &project, &words(manifest))
        };
        let off = with(
            "check --no-sandbox",
            "--manifest-path /elsewhere/Cargo.toml",
        );
        assert!(!off.unwrap().on);
        let on = with("check --sandbox", "--manifest-path Cargo.toml");
        assert!(on.unwrap().on);
        with("check --sandbox", "--manifest-path /elsewhere/Cargo.toml").unwrap_err();
    }

    /// The build's own cargo says what is wrong with it, as it did before
    /// there was a sandbox.
    #[test]
    fn a_manifest_that_cargo_cannot_read_decides_nothing() {
        if no_cargo() {
            return;
        }
        let files = Files::new("unread");
        files.put(
            "own",
            "[package]\nname = \"own\"\nversion = \"0.1.0\"\n[workspace]\n",
        );
        files.put("broken", "[package\n");
        files.put("named", "[package\nbuild-sandbox = true\n");
        let project = Project::at(&files.0.join("own")).unwrap();
        let args = crate::args::parse(&["check".into()], &[SANDBOX, NO_SANDBOX], 0).unwrap();
        let with = |manifest: &str| {
            let words = [
                "--manifest-path".into(),
                format!("../{manifest}/Cargo.toml"),
            ];
            Switch::of(&args, &project, &words)
        };
        if std::env::var_os(VARIABLE).is_some() {
            return;
        }
        for undecided in ["broken", "gone"] {
            assert!(!with(undecided).unwrap().on, "{undecided}");
        }
        assert_eq!(with("named").unwrap_err().code, Code::CARGO_FAILED);
        // The line of a member is in the root of its workspace, which may be
        // above it, or where it says.
        let line = "[workspace]\nmembers = [\"a\"]\n[workspace.metadata.giong]\n\
                    build-sandbox = true\n[oops\n";
        files.put("above", line);
        let member = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n";
        files.put("above/a", member);
        files.put("beside", &format!("{member}workspace = \"../above\"\n"));
        for of_a_workspace in ["above/a", "beside", "own/../above/a"] {
            let f = with(of_a_workspace).unwrap_err();
            assert_eq!(f.code, Code::CARGO_FAILED, "{of_a_workspace}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_later_build_asks_again_for_the_line() {
        if no_cargo() || std::env::var_os(VARIABLE).is_some() {
            return;
        }
        let files = Files::new("again");
        let put = |more: &str| files.put("", &format!("{PACKAGE}{more}"));
        let on = "[package.metadata.giong]\nbuild-sandbox = true\n";
        put("");
        let project = Project::at(&files.0).unwrap();
        let none = Switch::without_flags(&project).unwrap();
        let again = |s: &Switch| s.look_again(&project, &[], Switch::without_flags);
        assert_eq!(again(&none).unwrap(), none);
        // Nobody spoke of the sandbox: what is wrong is for the build to say.
        put("[");
        assert_eq!(again(&none).unwrap(), none);
        put(&format!("{on}["));
        assert_eq!(again(&none).unwrap_err().code, Code::CARGO_FAILED);
        put(on);
        let now = again(&none).unwrap();
        assert!(now.on, "{now:?}");
        // A flag was heard first, and what is on stays on.
        let no = Switch {
            by: By::Flag,
            ..none.clone()
        };
        assert_eq!(again(&no).unwrap(), no);
        put(&on.replace("true", "false"));
        assert_eq!(again(&now).unwrap(), now);
        let no = again(&none).unwrap();
        assert!(!no.on && matches!(no.by, By::Project(_)), "{no:?}");
        put(on);
        assert!(again(&no).unwrap().on);
    }

    /// Projects on disk, which cargo reads.
    struct Files(PathBuf);

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Files {
        fn new(name: &str) -> Files {
            let dir =
                std::env::temp_dir().join(format!("giong-switch-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Files(fs::canonicalize(dir).unwrap())
        }

        /// The manifest `text` in `dir`, of a package unless it has none.
        fn put(&self, dir: &str, text: &str) {
            let dir = self.0.join(dir);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(dir.join("Cargo.toml"), text).unwrap();
        }

        /// What the project around `dir` says, with paths from here.
        fn line(&self, dir: &str) -> Result<Line, String> {
            let short = |s: String| s.replace(&format!("{}/", self.0.display()), "");
            let project = Project::at(&self.0.join(dir)).unwrap_or_else(|f| panic!("{}", f.what));
            match line(&project) {
                Ok((said, notes)) => Ok((
                    said.map(|(on, at)| (on, short(at))),
                    notes.into_iter().map(short).collect(),
                )),
                Err(f) => {
                    assert_eq!(f.code, Code::BUILD_SANDBOX);
                    Err(short(f.what))
                }
            }
        }
    }

    const PACKAGE: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

    fn no_cargo() -> bool {
        !crate::cmd::test::cargo_here()
    }

    #[test]
    #[cfg_attr(windows, ignore = "compares paths written with /")]
    fn the_line_is_read_in_every_form() {
        if no_cargo() {
            return;
        }
        let at = Files::new("forms");
        for (rest, line) in [
            ("[package.metadata.giong]\nbuild-sandbox = true\n", 6),
            ("\n[package.metadata]\ngiong = { build-sandbox = true } # why\n", 7),
            ("metadata.giong.build-sandbox = true\n", 5),
            ("metadata = { giong = { \"build-sandbox\" = true } }\n", 5),
            ("[package.metadata]\ngiong.'build-sandbox' = true\n", 6),
            ("[ package . \"metadata\" . giong ]\n\n# build-sandbox = false\nbuild-sandbox=true#x\n", 8),
            ("[package.metadata.other]\nbuild-sandbox = false\n[package.metadata.giong]\r\nbuild-sandbox = true\r\n", 8),
            ("[workspace]\n[workspace.metadata.giong]\nbuild-sandbox = true\n", 7),
            ("[workspace.metadata]\ngiong = { build-sandbox = true }\n", 6),
            ("[workspace]\nmetadata.giong.build-sandbox = true\n", 6),
        ] {
            at.put("", &format!("{PACKAGE}{rest}"));
            let want = (Some((true, format!("Cargo.toml:{line}"))), Vec::new());
            assert_eq!(at.line(""), Ok(want), "{rest}");
            let off = rest.replace("sandbox = true", "sandbox = false");
            if off != rest {
                at.put("", &format!("{PACKAGE}{off}"));
                let want = (Some((false, format!("Cargo.toml:{line}"))), Vec::new());
                assert_eq!(at.line("src"), Ok(want), "{off}");
            }
        }
        // It is not there: in a comment, in a string, in a table of others.
        for rest in [
            "",
            "[package.metadata.giong]\n# build-sandbox = true\n",
            "description = \"\"\"\n[package.metadata.giong]\nbuild-sandbox = true\n\"\"\"\n",
            "[package.metadata.docs]\nbuild-sandbox = true\n",
            "[dependencies]\n",
        ] {
            at.put("", &format!("{PACKAGE}{rest}"));
            assert_eq!(at.line(""), Ok((None, Vec::new())), "{rest}");
        }
    }

    /// cargo takes the directory that a `--manifest-path` names, links and
    /// all, and finds the workspace from there: what lies behind the link
    /// may be of this project, and what is built of another.
    #[test]
    #[cfg(unix)]
    fn a_manifest_behind_a_link_is_of_the_project_that_cargo_builds() {
        use std::os::unix::fs::symlink;
        if no_cargo() {
            return;
        }
        let at = Files::new("links");
        let own = "[workspace]\nmembers = [\"in\"]\n";
        let on = format!("{own}[workspace.metadata.giong]\nbuild-sandbox = true\n");
        at.put("own", own);
        at.put("own/in", PACKAGE);
        symlink("own", at.0.join("way")).unwrap();
        // Others, whose member is this one's: by its directory, by its file.
        at.put("dir", &on);
        symlink("../own/in", at.0.join("dir/in")).unwrap();
        at.put("file", &on);
        at.put("file/in", PACKAGE);
        fs::remove_file(at.0.join("file/in/Cargo.toml")).unwrap();
        symlink("../../own/in/Cargo.toml", at.0.join("file/in/Cargo.toml")).unwrap();

        let project = Project::at(&at.0.join("own")).unwrap_or_else(|f| panic!("{}", f.what));
        let words = ["check", "--sandbox"].map(String::from);
        let args = crate::args::parse(&words, &[SANDBOX, NO_SANDBOX], 0).unwrap();
        let of =
            |manifest: &str| Switch::of(&args, &project, &[format!("--manifest-path={manifest}")]);
        for same in [
            "Cargo.toml",
            "in/Cargo.toml",
            "in/../Cargo.toml",
            "../own/in/Cargo.toml",
            "../way/Cargo.toml",
            "../way/in/Cargo.toml",
        ] {
            let s = of(same).unwrap_or_else(|f| panic!("{same}: {}", f.what));
            assert!(s.on, "{same}");
        }
        for other in ["dir", "file"] {
            let manifest = format!("../{other}/in/Cargo.toml");
            let f = of(&manifest).expect_err(other);
            assert_eq!(f.code, Code::BUILD_SANDBOX, "{other}: {}", f.what);
            let there = format!("run giong in {}, or", at.0.join(other).display());
            assert!(f.fix.starts_with(&there), "{}", f.fix);
        }
        // A path to nothing is cargo's to explain.
        let f = of("none/Cargo.toml").unwrap_err();
        assert!(f.what.contains("none/Cargo.toml"), "{}", f.what);
    }

    /// The line is meant to protect, so one in a wrong place is said.
    #[test]
    #[cfg_attr(windows, ignore = "compares paths written with /")]
    fn a_line_in_a_table_of_nobody_is_said() {
        if no_cargo() {
            return;
        }
        let at = Files::new("misplaced");
        for (rest, n) in [
            ("[metadata.giong]\nbuild-sandbox = true\n", 6),
            ("[giong]\n\nbuild-sandbox = true\n", 7),
            ("[metadata]\ngiong = { build-sandbox = true }\n", 6),
            ("giong.build-sandbox = true\n", 5),
            (
                "[workspace.package]\nmetadata.giong.build-sandbox = true\n",
                6,
            ),
            ("[package.metadata]\nbuild-sandbox = true\n", 6),
            ("[workspace.metadata]\nbuild-sandbox = true\n", 6),
            ("build-sandbox = true\n", 5),
            ("[package.metadata.Giong]\nbuild-sandbox = true\n", 6),
            ("[package.metadata.giong-cli]\n'build-sandbox' = true\n", 6),
            (
                "[package.metadata]\ngiong_dev = { port = 1, build-sandbox = true }\n",
                6,
            ),
            // At the end of the file, whatever table is the last there.
            ("[profile.release]\nlto = true\nbuild-sandbox = true\n", 7),
            (
                "[[bin]]\nname = \"a\"\npath = \"src/lib.rs\"\nbuild-sandbox = true\n",
                8,
            ),
            (
                "[target.'cfg(any())'.dependencies.a2]\npath = \"in\"\nbuild-sandbox = true\n",
                7,
            ),
            ("[package.metadata.docs.rs]\nbuild-sandbox = true\n", 6),
            // As somebody may write it.
            ("[package.metadata]\nbuild-sandbox = \"true\"\n", 6),
            ("[giong]\nbuild_sandbox = true\n", 6),
        ] {
            at.put("", &format!("{PACKAGE}{rest}"));
            let (said, notes) = at.line("").unwrap();
            assert_eq!(said, None, "{rest}");
            let [note] = &notes[..] else {
                panic!("{rest}: {notes:?}")
            };
            assert!(
                note.starts_with(&format!("Cargo.toml:{n} has build-sandbox in a table"))
                    && note.contains("runs without the sandbox")
                    && note.ends_with("under [package.metadata.giong])"),
                "{note}"
            );
        }
        // With a line that is read, or one of somebody else, there is
        // nothing to say.
        for rest in [
            "[package.metadata.giong]\nbuild-sandbox = false\n[metadata.giong]\nbuild-sandbox = true\n",
            "[metadata.other]\nbuild-sandbox = true\n",
            "[package.metadata.other]\nbuild-sandbox = true\n",
            "[features]\nbuild-sandbox = []\n",
            "[metadata.giong]\n# build-sandbox = true\n",
            "description = \"\"\"\nbuild-sandbox = true\n\"\"\"\n",
            "[package.metadata]\nother = [[],\n[],\n{ build-sandbox = true }]\n",
        ] {
            at.put("", &format!("{PACKAGE}{rest}"));
            assert_eq!(at.line("").unwrap().1, [""; 0], "{rest}");
        }
        // One of a member's tables is read no more than one of the root's.
        let root = "[workspace]\nmembers = [\"in\"]\n";
        at.put("", root);
        at.put("in", &format!("{PACKAGE}[giong]\nbuild-sandbox = true\n"));
        let [note] = &at.line("").unwrap().1[..] else {
            panic!("a member's line")
        };
        assert!(note.starts_with("in/Cargo.toml:6 has build-sandbox in a table"));
        assert!(
            note.ends_with("(build-sandbox goes under [workspace.metadata.giong] in Cargo.toml)")
        );
        let on = format!("{root}[workspace.metadata.giong]\nbuild-sandbox = true\n");
        at.put("", &on);
        assert_eq!(at.line("").unwrap().1, [""; 0]);
    }

    /// cargo's answer for a script (`-Zscript`, a nightly's): it is the only
    /// package, in a workspace that is the directory around it.
    #[test]
    #[cfg_attr(windows, ignore = "compares paths written with /")]
    fn a_scripts_line_is_its_own() {
        let at = Files::new("script");
        at.put(
            "",
            "[workspace]\n[workspace.metadata.giong]\nbuild-sandbox = false\n",
        );
        let script = at.0.join("s.rs");
        let text = "#!/usr/bin/env cargo\n---\n[package.metadata.giong]\nbuild-sandbox = true\n\
                    ---\n// build-sandbox = false\nfn main() {}\n";
        fs::write(&script, text).unwrap();
        let mut project = Project {
            root: at.0.clone(),
            target_dir: at.0.join("target"),
            build_dir: at.0.join("target"),
            metadata: json!({"packages": [{
                "manifest_path": script.to_str().unwrap(),
                "metadata": {"giong": {"build-sandbox": true}},
            }]}),
        };
        let place = format!("{}:4", script.display());
        assert_eq!(line(&project).unwrap(), (Some((true, place)), Vec::new()));
        // And one in a table that is not read is said of the script.
        fs::write(&script, text.replace("package.metadata.", "")).unwrap();
        project.metadata = json!({"packages": [{"manifest_path": script.to_str().unwrap()}]});
        let (said, notes) = line(&project).unwrap();
        assert_eq!(said, None);
        assert!(notes[0].contains("s.rs:4 has build-sandbox"), "{notes:?}");
        for (text, read) in [
            ("---- cargo\na\n---\nb\n----\nc", "\na\n---\nb\n"),
            ("\n---\na\n---", "\n\na\n"),
            ("#!/x\n---\na", ""),
            ("// a\n---\nb\n---\n", ""),
            ("fn main() {}", ""),
        ] {
            assert_eq!(frontmatter(text), read, "{text}");
        }
    }

    /// `.env` is the service's, and `[env]` for what cargo starts.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_variable_in_a_file_that_is_not_read_is_said() {
        if no_cargo() || std::env::var_os(VARIABLE).is_some() {
            return;
        }
        let at = Files::new("variable");
        at.put("", PACKAGE);
        let notes = || {
            let project = Project::at(&at.0).unwrap_or_else(|f| panic!("{}", f.what));
            let switch = Switch::without_flags(&project).unwrap_or_else(|f| panic!("{}", f.what));
            assert!(!switch.is_on());
            switch.notes
        };
        assert_eq!(notes(), [""; 0]);
        let settings = at.0.join(".cargo/config.toml");
        fs::create_dir(at.0.join(".cargo")).unwrap();
        fs::write(&settings, "[env]\nGIONG_BUILD_SANDBOX = \"1\"\n").unwrap();
        let [note] = &notes()[..] else {
            panic!("one note")
        };
        let start = format!("{} sets GIONG_BUILD_SANDBOX, and", settings.display());
        assert!(note.starts_with(&start), "{note}");
        // With a line there is nothing to say.
        let line = format!("{PACKAGE}[package.metadata.giong]\nbuild-sandbox = false\n");
        at.put("", &line);
        assert_eq!(notes(), [""; 0]);
    }

    /// Newer cargos read inline tables over several lines (TOML 1.1).
    #[test]
    fn the_place_is_found_or_left_out() {
        let dir = Files::new("place");
        let of = |text: &str, key| {
            dir.put("", text);
            let at = place(&dir.0.join("Cargo.toml"), "workspace", key);
            let line = at.rsplit_once("Cargo.toml").unwrap().1.strip_prefix(':');
            line.map(|n| n.parse::<usize>().unwrap())
        };
        let text = "[workspace.metadata]\ngiong = {\n  # build-sandbox\n  build-sandbox = 1,\n}\n";
        assert_eq!(of(text, Some("build-sandbox")), Some(4));
        assert_eq!(of(text, None), Some(2));
        let text = "[workspace.metadata.giong]\n[package]\nbuild-sandbox = 1\n";
        assert_eq!(of(text, Some("build-sandbox")), None);
        assert_eq!(of("", None), None);
    }

    #[test]
    #[cfg_attr(windows, ignore = "compares paths written with /")]
    fn a_line_that_says_neither_on_nor_off_is_an_error() {
        if no_cargo() {
            return;
        }
        let at = Files::new("wrong");
        for (rest, want) in [
            (
                "[package.metadata.giong]\nbuild-sandbox = \"true\"\n",
                "Cargo.toml:6: build-sandbox is neither true nor false",
            ),
            (
                "[package.metadata]\ngiong = { build-sandbox = 1 }\n",
                "Cargo.toml:6: build-sandbox is neither",
            ),
            (
                "[package.metadata.giong]\nbuild-sandbox = nan\n",
                "Cargo.toml:6: build-sandbox is neither",
            ),
            (
                "[package.metadata.giong.build-sandbox]\nallow = []\n",
                "Cargo.toml:5: build-sandbox is neither",
            ),
            (
                "[package.metadata.giong]\nbuild-sandbox = true\nbuild_sandbox = true\n",
                "Cargo.toml:7: [package.metadata.giong] has no key \"build_sandbox\"",
            ),
            (
                "[workspace.metadata.giong]\nsandbox = true\n",
                "Cargo.toml:6: [workspace.metadata.giong] has no key \"sandbox\"",
            ),
            (
                "[package.metadata]\ngiong = true\n",
                "Cargo.toml:6: package.metadata.giong is not a table",
            ),
            (
                "[workspace.metadata]\ngiong = [ { build-sandbox = true } ]\n",
                "Cargo.toml:6: workspace.metadata.giong is not a table",
            ),
            (
                "metadata.giong = nan\n",
                "Cargo.toml:5: package.metadata.giong is not a table",
            ),
            (
                "metadata.giong.build-sandbox = false\n[workspace.metadata.giong]\nbuild-sandbox = true\n",
                "Cargo.toml:7 and Cargo.toml:5 say different things",
            ),
        ] {
            at.put("", &format!("{PACKAGE}{rest}"));
            let got = at.line("").expect_err(rest);
            assert!(got.starts_with(want), "{rest}: {got}");
        }
        // The same twice is no contradiction.
        at.put(
            "",
            &format!("{PACKAGE}metadata.giong.build-sandbox = true\n[workspace.metadata.giong]\nbuild-sandbox = true\n"),
        );
        assert!(at.line("").unwrap().0.unwrap().0);
    }

    #[test]
    #[cfg_attr(windows, ignore = "compares paths written with /")]
    fn the_root_that_cargo_finds_decides() {
        if no_cargo() {
            return;
        }
        let at = Files::new("roots");
        let named = |n: &str, rest: &str| PACKAGE.replace("\"a\"", &format!("\"{n}\"")) + rest;
        let on = "[package.metadata.giong]\nbuild-sandbox = true\n";
        at.put(
            "",
            "[workspace]\nmembers = [\"in\", \"own\"]\nexclude = [\"out\"]\n\
             [workspace.metadata.giong]\nbuild-sandbox = true\n",
        );
        at.put("in", &named("in", ""));
        at.put("own", &named("own", ""));
        at.put("out", &named("out", ""));
        at.put("apart", &named("apart", "[workspace]\n"));
        let root = Some((true, "Cargo.toml:5".to_string()));
        // The workspace above decides for its members...
        assert_eq!(at.line("in"), Ok((root.clone(), Vec::new())));
        // ... and for nobody else: excluded, or a workspace of its own.
        assert_eq!(at.line("out"), Ok((None, Vec::new())));
        assert_eq!(at.line("apart"), Ok((None, Vec::new())));
        at.put("out", &named("out", on));
        let own = Some((true, "out/Cargo.toml:6".to_string()));
        assert_eq!(at.line("out"), Ok((own, Vec::new())));

        // A member's own line is not read, wrong or right, and that is said.
        at.put("own", &named("own", &on.replace("true", "false")));
        let (said, notes) = at.line("own").unwrap();
        assert_eq!(said, root);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("own/Cargo.toml:5 is not read: giong reads [workspace.metadata")
                && notes[0].ends_with(" in the workspace's Cargo.toml"),
            "{notes:?}"
        );
        at.put("in", &named("in", &on.replace("true", "7")));
        at.put(
            "",
            "[workspace]\nmembers = [\"in\", \"own\"]\nexclude = [\"out\"]\n",
        );
        let (said, notes) = at.line("").unwrap();
        assert_eq!(said, None);
        assert!(
            notes[0].starts_with("in/Cargo.toml:5, own/Cargo.toml:5 are not read")
                && notes[0].ends_with(
                    "Cargo.toml, which has no line: this build runs without the sandbox"
                ),
            "{notes:?}"
        );
        // A table with nothing in it, as `giong new` leaves it, is no line.
        at.put("in", &named("in", ""));
        at.put(
            "own",
            &named("own", "[package.metadata.giong]\n# build-sandbox = true\n"),
        );
        assert_eq!(at.line("own"), Ok((None, Vec::new())));

        // `package.workspace` names a root that is not above.
        at.put(
            "elsewhere/far",
            &named("far", "workspace = \"../../root\"\n"),
        );
        at.put(
            "root",
            "[workspace]\nmembers = [\"../elsewhere/far\"]\nmetadata.giong.build-sandbox = true\n",
        );
        assert_eq!(
            at.line("elsewhere/far"),
            Ok((Some((true, "root/Cargo.toml:3".into())), Vec::new()))
        );
    }
}
