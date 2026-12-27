//! `giong fix`: applies the fixes that need no judgement: the compiler's and
//! clippy's machine-applicable suggestions, and the edits `giong check` attaches
//! to its own findings. Nothing else: a fix that needs a decision stays a
//! finding of `giong check`.
//!
//! The suggestions are read from `cargo clippy --message-format=json` and
//! applied by this command, all of a suggestion's edits or none, so that
//! `--dry-run` shows exactly what a run would change, overlapping fixes are
//! never both applied, and a file that changed meanwhile is left alone.
//! Last, `cargo fmt` formats what differs from it ([`crate::format`]): the
//! fixes above may have left a line too long.
//!
//! In the build sandbox ([`crate::buildbox`]) a suggestion of a compiler
//! that ran a procedural macro of someone else is shown and not applied: the
//! macro could have written it, and what it writes into a source stays.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command as Process;

use giong_json::json;

use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::build;
use crate::buildbox::{Build, Switch, NO_SANDBOX, SANDBOX};
use crate::code::Code;
use crate::format;
use crate::project::{cargo_missing, first_error, Project};
use crate::report::{Edit, Failure, Finding, Report, Severity};

pub const COMMAND: Command = Command {
    name: "fix",
    summary: "apply the fixes that need no judgement (compiler, clippy, giong check, cargo fmt)",
    usage: "giong fix [--dry-run] [--allow-dirty] [--sandbox | --no-sandbox] \
            [-- <cargo flags>]\n\n\
            Applies the compiler's and clippy's machine-applicable suggestions and the edits \
            giong check attaches to its findings, then looks again (fixes can reveal more), up \
            to three rounds, and then formats the code with cargo fmt (unless most files of the \
            project differ from it). Each fix is applied whole or not at all; two fixes \
            that touch the same code are never both applied, and nothing is written while the \
            code does not compile. --dry-run shows the changes without writing. It refuses to edit a git \
            repository with changes that are not committed (untracked files, or no commit \
            yet), unless --allow-dirty. In the sandbox, a suggestion that a macro of another \
            crate could have written is shown and not applied. Flags after -- go to cargo (--features x, -p name).",
    flags: &[
        Flag {
            name: "dry-run",
            kind: Kind::Switch,
            help: "show what would change, write nothing",
        },
        Flag {
            name: "allow-dirty",
            kind: Kind::Switch,
            help: "edit even with changes that are not committed",
        },
        SANDBOX,
        NO_SANDBOX,
    ],
    max_words: 0,
    run,
};

/// One fix: edits applied together, or not at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    /// What it fixes: `clippy::len_zero`, `unused_imports`, `GIONG-E5007`.
    pub what: String,
    /// The message, for people.
    pub title: String,
    pub edits: Vec<Edit>,
}

/// What became of a set of fixes.
#[derive(Debug, Default)]
pub struct Applied {
    pub done: Vec<Fix>,
    /// Fixes left out, with the reason.
    pub skipped: Vec<(Fix, String)>,
    /// The new text of each changed file (relative path, with `/`).
    pub files: BTreeMap<String, String>,
    /// The text each changed file had when the fixes were checked: a file
    /// that no longer has it changed meanwhile and must not be written.
    pub before: BTreeMap<String, String>,
}

/// A fix's file as a path inside the project, with `/`: `None` for an
/// absolute path, a `..`, or a path that leaves the project through a link.
fn inside(root: &Path, file: &str) -> Option<String> {
    use std::path::Component;
    let mut parts = Vec::new();
    for c in Path::new(file).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let rel = parts.join("/");
    // A link inside the project may point out of it.
    if let (Ok(full), Ok(base)) = (fs::canonicalize(root.join(&rel)), fs::canonicalize(root)) {
        if !full.starts_with(&base) {
            return None;
        }
    }
    Some(rel)
}

/// Whether two edits of one file collide: their ranges overlap, or both
/// insert at the same place (they would land in an order nobody chose).
fn collide(a: (usize, usize), b: (usize, usize)) -> bool {
    (a.0 < b.1 && b.0 < a.1) || (a.0 == a.1 && b.0 == b.1 && a.0 == b.0)
}

/// Applies fixes to the files under `root` (in memory). A fix is skipped
/// whole when one of its edits names a file outside the project or one that
/// cannot be read, falls outside the file or between the bytes of a
/// character, collides with another edit of the same fix, or collides with an
/// earlier fix. The same fix twice is applied once.
pub fn apply(root: &Path, fixes: Vec<Fix>) -> Applied {
    let mut out = Applied::default();
    let mut originals: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Edits taken so far, per file (in original offsets).
    let mut taken: BTreeMap<String, Vec<Edit>> = BTreeMap::new();
    let mut accepted: Vec<Fix> = Vec::new();
    'fixes: for mut fix in fixes {
        if fix.edits.is_empty() {
            continue;
        }
        let skip = |out: &mut Applied, fix: &Fix, why: String| {
            out.skipped.push((fix.clone(), why));
        };
        // Paths first: `./a.rs` and `a.rs` are one file.
        for e in &mut fix.edits {
            match inside(root, &e.file) {
                Some(rel) => e.file = rel,
                None => {
                    let why = format!("{} is not a file of the project", e.file);
                    skip(&mut out, &fix, why);
                    continue 'fixes;
                }
            }
        }
        let mut edits: Vec<Edit> = Vec::new();
        for e in &fix.edits {
            if !edits.contains(e) {
                edits.push(e.clone());
            }
        }
        fix.edits = edits;
        // The same fix twice (lib and test builds both report it): once.
        if accepted.iter().any(|a| a.edits == fix.edits) {
            continue;
        }
        for (i, e) in fix.edits.iter().enumerate() {
            let text = originals
                .entry(e.file.clone())
                .or_insert_with(|| fs::read_to_string(root.join(&e.file)).ok());
            let Some(text) = text else {
                let why = format!("{} cannot be read", e.file);
                skip(&mut out, &fix, why);
                continue 'fixes;
            };
            if e.start > e.end
                || e.end > text.len()
                || !text.is_char_boundary(e.start)
                || !text.is_char_boundary(e.end)
            {
                let why = format!("{} no longer has the code this fix was made for", e.file);
                skip(&mut out, &fix, why);
                continue 'fixes;
            }
            let own = fix.edits[..i]
                .iter()
                .any(|o| o.file == e.file && collide((o.start, o.end), (e.start, e.end)));
            if own {
                let why = format!("its own edits overlap in {}", e.file);
                skip(&mut out, &fix, why);
                continue 'fixes;
            }
            let other = taken
                .get(&e.file)
                .into_iter()
                .flatten()
                .any(|t| t != e && collide((t.start, t.end), (e.start, e.end)));
            if other {
                let why = format!("another fix changes the same code in {}", e.file);
                skip(&mut out, &fix, why);
                continue 'fixes;
            }
        }
        for e in &fix.edits {
            taken.entry(e.file.clone()).or_default().push(e.clone());
        }
        accepted.push(fix);
    }
    // Apply per file from the end, so earlier offsets stay right. Every edit
    // was checked against the file and against every other above.
    for (file, mut edits) in taken {
        let before = originals[&file].clone().expect("checked above");
        let mut text = before.clone();
        crate::order::sort_by_key(&mut edits, |e| std::cmp::Reverse((e.start, e.end)));
        edits.dedup();
        for e in edits {
            text.replace_range(e.start..e.end, &e.replacement);
        }
        out.before.insert(file.clone(), before);
        out.files.insert(file, text);
    }
    out.done = accepted;
    out
}

/// The machine-applicable suggestions in cargo's JSON messages, for files of
/// the project (never the registry's or the standard library's). Also returns
/// the first compiler error, if any: suggestions are only taken from code that
/// compiles.
pub fn suggestions(cargo_json: &str, root: &Path, sandbox: &Build) -> (Vec<Fix>, Option<String>) {
    let mut fixes = Vec::new();
    let mut first_err = None;
    for line in cargo_json.lines() {
        let Ok(msg) = giong_json::parse(line) else {
            continue;
        };
        if msg["reason"] != "compiler-message" {
            continue;
        }
        let m = &msg["message"];
        if m["level"] == "error" {
            if first_err.is_none() {
                first_err = m["rendered"]
                    .as_str()
                    .or(m["message"].as_str())
                    .map(|s| build::plain(s.lines().next().unwrap_or("")));
            }
            continue;
        }
        let what = build::plain(m["code"]["code"].as_str().unwrap_or(""));
        let title = build::plain(m["message"].as_str().unwrap_or(""));
        // The message's own spans, then each child's, are one suggestion each.
        let groups = std::iter::once(m).chain(m["children"].as_array().into_iter().flatten());
        for g in groups {
            let mut edits = Vec::new();
            let mut whole = true;
            for span in g["spans"].as_array().into_iter().flatten() {
                let Some(replacement) = span["suggested_replacement"].as_str() else {
                    continue;
                };
                if span["suggestion_applicability"] != "MachineApplicable" {
                    whole = false;
                    continue;
                }
                let file = span["file_name"].as_str().unwrap_or("");
                let Some(rel) = project_file(root, file) else {
                    whole = false;
                    continue;
                };
                let (Some(start), Some(end)) =
                    (span["byte_start"].as_u64(), span["byte_end"].as_u64())
                else {
                    whole = false;
                    continue;
                };
                edits.push(Edit {
                    file: rel,
                    start: start as usize,
                    end: end as usize,
                    replacement: replacement.to_string(),
                });
            }
            whole = whole && edits.iter().all(|e| sandbox.may_edit(&msg, root, e));
            if whole && !edits.is_empty() {
                fixes.push(Fix {
                    what: what.clone(),
                    title: title.clone(),
                    edits,
                });
            }
        }
    }
    (fixes, first_err)
}

/// `file` (as rustc names it, relative to the workspace or absolute) relative
/// to `root`, if it is inside it and not in its target directory.
fn project_file(root: &Path, file: &str) -> Option<String> {
    let path = Path::new(file);
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let full = fs::canonicalize(&full).ok()?;
    let root = fs::canonicalize(root).ok()?;
    let rel = full.strip_prefix(&root).ok()?;
    if rel.starts_with("target") {
        return None;
    }
    Some(
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// The fixes `giong check` offers: its findings that carry edits.
fn check_fixes(findings: &[Finding]) -> Vec<Fix> {
    findings
        .iter()
        .filter(|f| f.fixable && !f.edits.is_empty())
        .map(|f| Fix {
            what: f.code.to_string(),
            title: f.title.clone(),
            edits: f.edits.clone(),
        })
        .collect()
}

/// What [`dirty`] lists first for a repository with no commit.
const NO_COMMIT: &str = "the repository has no commit yet";

/// Whether a git repository around `root` has changes that are not committed:
/// changed files, and files git does not track (nothing could restore what
/// giong fix wrote over them). In a repository with no commit yet every file
/// is such a change. `None` when it is not a repository or git is missing;
/// an empty list when it is clean.
fn dirty(root: &Path) -> Option<Vec<String>> {
    let out = Process::new("git")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let committed = Process::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success());
    if !committed {
        lines.insert(0, NO_COMMIT.to_string());
    }
    Some(lines)
}

/// What one run of the compiler said.
struct Messages {
    json: String,
    clippy: bool,
    built: bool,
    sandbox: Build,
}

/// Runs clippy (or, without it, `cargo check`) with JSON messages.
fn compiler_messages(
    root: &Path,
    cargo_args: &[String],
    switch: &Switch,
) -> Result<Messages, Failure> {
    let sandbox = Build::prepare(root, "clippy", cargo_args, switch)?;
    let run = |sub: &str| {
        let mut cmd = sandbox.cargo();
        cmd.arg(sub)
            .args(["--all-targets", "--message-format=json", "--quiet"])
            .args(cargo_args)
            .current_dir(root);
        #[cfg(test)]
        crate::cmd::test::without_outer_build(&mut cmd);
        cmd.output()
    };
    let out = run("clippy").map_err(cargo_missing)?;
    sandbox.refusal()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    // No clippy: cargo says "no such command", or rustup says the component
    // "is not installed" for this toolchain. The compiler's own fixes remain.
    if !out.status.success()
        && (stderr.contains("no such command") || stderr.contains("is not installed"))
    {
        let out = run("check").map_err(cargo_missing)?;
        sandbox.refusal()?;
        return Ok(Messages {
            json: String::from_utf8_lossy(&out.stdout).into_owned(),
            clippy: false,
            built: out.status.success(),
            sandbox,
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() && !stdout.contains("\"reason\":\"compiler-message\"") {
        return Err(Failure::new(
            Code::FIX_FAILED,
            format!("cargo clippy failed: {}", first_error(&stderr)),
            // By hand it would be outside the sandbox.
            if sandbox.is_boxed() {
                "run giong check to see why, fix that, then giong fix again"
            } else {
                "run cargo clippy to see why, fix that, then giong fix again"
            },
        ));
    }
    Ok(Messages {
        json: stdout,
        clippy: true,
        built: out.status.success(),
        sandbox,
    })
}

/// A finding for a suggestion that is not applied since a macro of one of
/// `strangers` may have written it: the change, for a person to read.
fn held_back(root: &Path, fix: &Fix, strangers: &[String], switch: &Switch) -> Finding {
    // The words may be the macro's: they must not steer a terminal.
    let clean = |s: &str| s.replace(|c| build::steers(c) && c != '\n' && c != '\t', "?");
    let mut detail = format!(
        "The compiler that suggests it ran procedural macros of others ({}), and any of them \
         could have written the suggestion. The change:",
        strangers.join(", ")
    );
    let mut place = None;
    for e in &fix.edits {
        let text = fs::read_to_string(root.join(&e.file)).unwrap_or_default();
        let line = line_of(&text, e.start);
        place.get_or_insert((e.file.clone(), line));
        detail.push_str(&format!("\n{}:{line}", e.file));
        for l in text.get(e.start..e.end).unwrap_or("").lines() {
            detail.push_str(&format!("\n  - {l}"));
        }
        for l in clean(&e.replacement).lines() {
            detail.push_str(&format!("\n  + {l}"));
        }
    }
    let finding = Finding::new(
        Code::FIX_CONFLICT,
        Severity::Warning,
        format!("not applied: {}", fix.title.replace('\n', " ")),
    )
    .detail(detail)
    .fix(format!(
        "read the change, and make it by hand if it is right; to have giong fix apply all of \
         them, with those macros outside the sandbox, {}",
        switch.off()
    ));
    match place {
        Some((file, line)) => finding.at(&file, line as u32, 1),
        None => finding,
    }
}

/// Puts back the files a round wrote, each only while it still holds what
/// giong fix wrote. Returns the files left alone because they changed since.
fn restore(root: &Path, written: &BTreeMap<String, (String, String)>) -> Vec<String> {
    let mut kept = Vec::new();
    for (file, (before, text)) in written {
        let now = fs::read_to_string(root.join(file)).ok();
        if now.as_ref() != Some(text) || fs::write(root.join(file), before).is_err() {
            kept.push(file.clone());
        }
    }
    kept
}

/// The line (1-based) of a byte offset, which may be any number.
fn line_of(text: &str, byte: usize) -> usize {
    let before = &text.as_bytes()[..byte.min(text.len())];
    before.iter().filter(|b| **b == b'\n').count() + 1
}

fn run(args: &Args) -> Result<Report, Failure> {
    fix_project(&Project::here()?, args)
}

fn fix_project(project: &Project, args: &Args) -> Result<Report, Failure> {
    let root = project.root.clone();
    let switch = |p: &Project| Switch::of(args, p, &args.rest);
    let mut sandbox = switch(project)?;
    sandbox.say();
    let dry_run = args.has("dry-run");
    if !dry_run && !args.has("allow-dirty") {
        if let Some(mut changed) = dirty(&root).filter(|c| !c.is_empty()) {
            let what = if changed[0] == NO_COMMIT {
                changed.remove(0);
                format!(
                    "{NO_COMMIT}, so nothing could restore the files giong fix would change \
                     ({} not committed)",
                    changed.len()
                )
            } else {
                format!(
                    "{} file(s) have changes that are not committed ({})",
                    changed.len(),
                    changed
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(Failure::new(
                Code::FIX_DIRTY,
                what,
                "commit or stash them first, or pass --allow-dirty (giong fix --dry-run shows \
                 the edits)",
            ));
        }
    }
    let mut r = Report::new("fix");
    let mut done: Vec<(Fix, usize)> = Vec::new();
    let mut skipped: Vec<(Fix, String)> = Vec::new();
    // What the last round's compiler suggested and a macro may have written.
    let mut held: Vec<Finding> = Vec::new();
    let mut clippy = true;
    let mut broken = false;
    // The files the last round wrote: (what each held before, what it got).
    // When the next build fails, the fixes broke it, and they are put back.
    let mut written: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut round_start = 0;
    // Fixes can reveal more (an import unused once a call is gone): look again,
    // a few times, then build once more to check the last round. A dry run
    // cannot see past its first round.
    let rounds = if dry_run { 1 } else { 3 };
    for round in 0..=rounds {
        if round > 0 {
            sandbox = sandbox.look_again(project, &args.rest, switch)?;
        }
        let said = compiler_messages(&root, &args.rest, &sandbox)?;
        clippy = said.clippy;
        let (mut fixes, error) = suggestions(&said.json, &root, &said.sandbox);
        let error = error.or_else(|| (!said.built).then(|| "cargo could not build it".to_string()));
        // Nothing is written unless the code compiles: the suggestions of a
        // build that fails are guesses (an error's are, and a lint's can be
        // wrong on code that does not parse), and neither the compiler nor
        // git could tell what giong fix broke.
        if let Some(error) = error {
            broken = true;
            if written.is_empty() {
                r.push(
                    Finding::new(
                        Code::FIX_FAILED,
                        Severity::Error,
                        "the code does not compile",
                    )
                    .detail(format!(
                        "{error}. The compiler's and clippy's suggestions are only applied to \
                         code that compiles, so nothing was changed."
                    ))
                    .fix("giong check shows every error; fix them, then run giong fix again"),
                );
            } else {
                let kept = restore(&root, &written);
                let mut detail = format!(
                    "{error}. The fixes of the last round were taken back ({}).",
                    written.keys().cloned().collect::<Vec<_>>().join(", ")
                );
                if !kept.is_empty() {
                    detail.push_str(&format!(
                        " These changed meanwhile and were left as they are: {}.",
                        kept.join(", ")
                    ));
                }
                r.push(
                    Finding::new(
                        Code::FIX_FAILED,
                        Severity::Error,
                        "the fixes made the code fail to compile",
                    )
                    .detail(detail)
                    .fix("giong check shows the error; apply the remaining fixes by hand"),
                );
                done.truncate(round_start.min(done.len()));
            }
            break;
        }
        written.clear();
        let mut strangers = Vec::new();
        if said.sandbox.is_boxed() {
            let messages: Vec<_> = said.json.lines().flat_map(giong_json::parse).collect();
            strangers = said.sandbox.strangers(messages.iter());
        }
        if !strangers.is_empty() {
            held.clear();
            for fix in fixes.drain(..) {
                let finding = held_back(&root, &fix, &strangers, &sandbox);
                // The library and its tests say the same thing twice.
                if !held.contains(&finding) {
                    held.push(finding);
                }
            }
        }
        if round == rounds {
            break;
        }
        fixes.extend(check_fixes(&super::check::source_findings(project)));
        let applied = apply(&root, fixes);
        if applied.done.is_empty() {
            skipped.extend(applied.skipped);
            break;
        }
        round_start = done.len();
        for fix in &applied.done {
            let e = &fix.edits[0];
            let text = applied.before.get(&e.file).map_or("", String::as_str);
            done.push((fix.clone(), line_of(text, e.start)));
        }
        skipped = applied.skipped;
        if dry_run {
            for fix in &applied.done {
                for e in &fix.edits {
                    // `apply` checked every range against this text.
                    let text = applied.before.get(&e.file).map_or("", String::as_str);
                    let old = text.get(e.start..e.end).unwrap_or("");
                    r.line(format!(
                        "{}:{}: {}",
                        e.file,
                        line_of(text, e.start),
                        fix.title
                    ));
                    for l in old.lines() {
                        r.line(format!("  - {l}"));
                    }
                    for l in e.replacement.lines() {
                        r.line(format!("  + {l}"));
                    }
                }
            }
            break;
        }
        for (file, text) in &applied.files {
            // Changed since the fixes were checked (an editor saved it): leave it.
            let now = fs::read_to_string(root.join(file)).ok();
            if now.as_ref() != applied.before.get(file) {
                for fix in applied
                    .done
                    .iter()
                    .filter(|f| f.edits.iter().any(|e| &e.file == file))
                {
                    skipped.push((fix.clone(), format!("{file} changed while giong fix ran")));
                }
                done.retain(|(f, _)| {
                    !(applied.done.contains(f) && f.edits.iter().any(|e| &e.file == file))
                });
                continue;
            }
            fs::write(root.join(file), text).map_err(|e| {
                Failure::new(
                    Code::WRITE_FAILED,
                    format!("{file} could not be written: {e}"),
                    "check that you may write to the project",
                )
            })?;
            let before = applied.before.get(file).cloned().unwrap_or_default();
            written.insert(file.clone(), (before, text.clone()));
        }
    }
    for (fix, why) in &skipped {
        let e = &fix.edits[0];
        let (line, col) = match fs::read_to_string(root.join(&e.file)) {
            Ok(text) if e.start <= text.len() && text.is_char_boundary(e.start) => {
                let line_start = text[..e.start].rfind('\n').map_or(0, |i| i + 1);
                (
                    line_of(&text, e.start),
                    text[line_start..e.start].chars().count() + 1,
                )
            }
            _ => (1, 1),
        };
        r.push(
            Finding::new(
                Code::FIX_CONFLICT,
                Severity::Warning,
                format!("not applied: {}", fix.title),
            )
            .detail(why.clone())
            .fix("run giong fix again; if it stays, apply it by hand")
            .at(&e.file, line as u32, col as u32),
        );
    }
    let held_back = held.len();
    for finding in held {
        r.push(finding);
    }
    // Not with code that does not compile, which nothing is written to.
    let formatted = if broken {
        Vec::new()
    } else {
        format_files(project, &args.rest, dry_run, &mut r)
    };
    if !clippy {
        r.push(
            Finding::new(Code::FIX_FAILED, Severity::Info, "clippy is not installed")
                .detail("Only the compiler's suggestions were applied.")
                .fix("rustup component add clippy"),
        );
    }
    let mut files: std::collections::BTreeSet<&str> = done
        .iter()
        .flat_map(|(f, _)| f.edits.iter().map(|e| e.file.as_str()))
        .collect();
    let fixed_files = files.len();
    files.extend(formatted.iter().map(String::as_str));
    r.data("dry_run", json!(dry_run));
    r.data("build_sandbox", sandbox.to_json());
    r.data(
        "fixes",
        json!(done
            .iter()
            .map(
                |(f, line)| json!({"what": f.what, "title": f.title, "file": f.edits[0].file,
                                    "line": line, "edits": f.edits.len()})
            )
            .collect::<Vec<_>>()),
    );
    r.data("files", json!(files.iter().collect::<Vec<_>>()));
    r.data("formatted", json!(formatted));
    let verb = if dry_run { "Would fix" } else { "Fixed" };
    if done.is_empty() && broken {
        r.line("Nothing was changed.");
    } else if done.is_empty() && formatted.is_empty() && held_back > 0 {
        r.line(format!(
            "Nothing was changed: {held_back} suggestion(s) of the compiler were not applied, \
             since macros of others ran in it."
        ));
    } else if done.is_empty() && formatted.is_empty() {
        r.line("Nothing to fix by itself. giong check lists what needs a decision.");
    } else if !done.is_empty() {
        if !dry_run {
            for (fix, line) in &done {
                r.line(format!("{}:{line}: {}", fix.edits[0].file, fix.title));
            }
        }
        r.line(format!(
            "{verb} {} problem(s) in {} file(s).",
            done.len(),
            fixed_files
        ));
    }
    if !formatted.is_empty() {
        r.line(format!(
            "{} {} file(s) with cargo fmt: {}.",
            if dry_run { "Would format" } else { "Formatted" },
            formatted.len(),
            format::named(&formatted)
        ));
    }
    if sandbox.is_on() {
        r.line("(the code was built in the sandbox)");
    }
    Ok(r)
}

/// Formats the files that differ from what `cargo fmt` writes (with
/// `dry_run`, shows what it would change), and gives their names. A project
/// that is written in a style of its own is left as it is, whatever its CI
/// checks: rewriting all of it is a decision, and that check may use another
/// rustfmt than this one.
fn format_files(
    project: &Project,
    cargo_args: &[String],
    dry_run: bool,
    r: &mut Report,
) -> Vec<String> {
    let Some(found) = format::check(project, cargo_args) else {
        return Vec::new();
    };
    if let Some((n, total)) = found.own_style {
        r.push(
            Finding::new(
                Code::NOT_FORMATTED,
                Severity::Info,
                format!("the project was not formatted: {n} of its {total} files differ"),
            )
            .detail("giong fix leaves a project alone in which most files differ from cargo fmt.")
            .fix(
                "cargo fmt formats all of it, best in a commit of its own, with the toolchain and \
                 the options that the project's CI uses",
            ),
        );
        return Vec::new();
    }
    // `cargo fmt` cannot leave one file out, and git was asked about the
    // project only.
    if !found.outside.is_empty() {
        r.push(
            Finding::new(
                Code::FIX_FAILED,
                Severity::Warning,
                "the code was not formatted: cargo fmt would also write files outside the project",
            )
            .detail(format::named(&found.outside))
            .fix("run cargo fmt yourself if those files may change with it"),
        );
        return Vec::new();
    }
    if found.files.is_empty() {
        return Vec::new();
    }
    if dry_run {
        let diff = format::diff(project, cargo_args).unwrap_or_default();
        for l in diff.lines() {
            r.line(l.trim_end().to_string());
        }
        return found.files;
    }
    let wrote = format::write(project, cargo_args);
    let left = format::check(project, cargo_args).map_or(Vec::new(), |u| u.files);
    if !wrote || !left.is_empty() {
        r.push(
            Finding::new(
                Code::FIX_FAILED,
                Severity::Warning,
                "cargo fmt could not format every file",
            )
            .detail(format::named(if left.is_empty() {
                &found.files
            } else {
                &left
            }))
            .fix("run cargo fmt to see why"),
        );
    }
    found
        .files
        .into_iter()
        .filter(|f| !left.contains(f))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("giong-fix-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn edit(file: &str, start: usize, end: usize, r: &str) -> Edit {
        Edit {
            file: file.into(),
            start,
            end,
            replacement: r.into(),
        }
    }

    fn fix(what: &str, edits: Vec<Edit>) -> Fix {
        Fix {
            what: what.into(),
            title: what.into(),
            edits,
        }
    }

    #[test]
    fn applies_from_the_end_and_skips_overlaps() {
        let dir = scratch("apply");
        fs::write(dir.join("a.rs"), "let a = 1; let b = 2; let c = 3;").unwrap();
        let out = apply(
            &dir,
            vec![
                fix("one", vec![edit("a.rs", 4, 5, "alpha")]),
                fix(
                    "two",
                    vec![edit("a.rs", 26, 27, "gamma"), edit("a.rs", 15, 16, "beta")],
                ),
                // Overlaps "one": skipped whole.
                fix(
                    "three",
                    vec![edit("a.rs", 0, 6, "x"), edit("a.rs", 30, 31, "4")],
                ),
                // The same as "one", reported twice: once.
                fix("one again", vec![edit("a.rs", 4, 5, "alpha")]),
            ],
        );
        assert_eq!(
            out.files["a.rs"],
            "let alpha = 1; let beta = 2; let gamma = 3;"
        );
        assert_eq!(out.done.len(), 2);
        assert_eq!(out.skipped.len(), 1);
        assert_eq!(out.skipped[0].0.what, "three");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn insertions_and_deletions() {
        let dir = scratch("insert");
        fs::write(dir.join("a.rs"), "use x;\nfn f() {}\n").unwrap();
        let out = apply(
            &dir,
            vec![
                fix("del", vec![edit("a.rs", 0, 7, "")]),
                fix("ins", vec![edit("a.rs", 7, 7, "#[inline]\n")]),
                // A second insertion at the same place: order unknown, skipped.
                fix("ins2", vec![edit("a.rs", 7, 7, "#[cold]\n")]),
            ],
        );
        assert_eq!(out.files["a.rs"], "#[inline]\nfn f() {}\n");
        assert_eq!(out.skipped.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_or_broken_edits_are_skipped() {
        let dir = scratch("stale");
        fs::write(dir.join("a.rs"), "é = 1;").unwrap();
        let out = apply(
            &dir,
            vec![
                fix("past the end", vec![edit("a.rs", 3, 99, "")]),
                fix("inside a char", vec![edit("a.rs", 1, 2, "e")]),
                fix("backwards", vec![edit("a.rs", 3, 2, "")]),
                fix("no file", vec![edit("nope.rs", 0, 0, "x")]),
                fix("good", vec![edit("a.rs", 0, 2, "e")]),
            ],
        );
        assert_eq!(out.files["a.rs"], "e = 1;");
        assert_eq!(out.skipped.len(), 4);
        assert!(!out.files.contains_key("nope.rs"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_suggestions_from_cargo_json() {
        let dir = scratch("json");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.join("src/part.inc"), "fn f() {}\n").unwrap();
        let span = |file: &str, app: &str, repl: &str| {
            json!({"file_name": file, "byte_start": 0, "byte_end": 2, "suggested_replacement": repl,
                   "suggestion_applicability": app})
        };
        let msg = |level: &str, children: giong_json::Value| {
            json!({"reason": "compiler-message", "message": {"level": level, "message": "m",
                   "code": {"code": "clippy::x"}, "spans": [], "children": children,
                   "rendered": "error[E0425]: cannot find value\n  --> here"}})
            .to_string()
        };
        let lines = [
            msg(
                "warning",
                json!([{"spans": [span("src/main.rs", "MachineApplicable", "fx")]}]),
            ),
            msg(
                "warning",
                json!([{"spans": [span("src/main.rs", "MaybeIncorrect", "no")]}]),
            ),
            // Half machine-applicable: not taken at all.
            msg(
                "warning",
                json!([{"spans": [span("src/main.rs", "MachineApplicable", "a"),
                                             span("src/main.rs", "HasPlaceholders", "b")]}]),
            ),
            msg(
                "warning",
                json!([{"spans": [span("/rustc/library/core/src/x.rs", "MachineApplicable", "no")]}]),
            ),
            // A file that is included is source, whatever it is called.
            msg(
                "warning",
                json!([{"spans": [span("src/part.inc", "MachineApplicable", "pub fn")]}]),
            ),
            "not json".to_string(),
            json!({"reason": "build-finished", "success": true}).to_string(),
        ];
        let (fixes, err) = suggestions(&lines.join("\n"), &dir, &Build::default());
        assert_eq!(fixes.len(), 2, "{fixes:?}");
        assert_eq!(fixes[1].edits[0].file, "src/part.inc");
        assert_eq!(fixes[0].edits[0].file, "src/main.rs");
        assert_eq!(fixes[0].edits[0].replacement, "fx");
        assert_eq!(fixes[0].what, "clippy::x");
        assert!(err.is_none());

        let with_error = format!("{}\n{}", lines[0], msg("error", json!([])));
        let (_, err) = suggestions(&with_error, &dir, &Build::default());
        assert_eq!(err.as_deref(), Some("error[E0425]: cannot find value"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn findings_with_edits_become_fixes() {
        let f = Finding::new(Code::HOST_NAME_BIND, Severity::Error, "binding localhost")
            .edits(vec![edit("src/main.rs", 1, 2, "0.0.0.0")]);
        let plain = Finding::new(
            Code::BLOCKING_CALL,
            Severity::Warning,
            "std::fs in a worker",
        );
        let fixes = check_fixes(&[f, plain]);
        assert_eq!(fixes.len(), 1);
        assert_eq!(fixes[0].what, "GIONG-E5007");
    }

    /// A real project with an unused import and a `len() == 0`: giong fix's
    /// own loop (clippy's JSON, then the edits) leaves it clean and compiling.
    #[test]
    fn fixes_a_real_project() {
        if !crate::cmd::test::cargo_here() {
            return;
        }
        let dir = scratch("real");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fixme\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        let before = "use std::collections::HashMap;\n\nfn main() {\n    let v = vec![1];\n    if v.len() == 0 {\n        println!(\"empty\");\n    }\n}\n";
        fs::write(dir.join("src/main.rs"), before).unwrap();
        let said = compiler_messages(&dir, &[], &Switch::off_for_test()).unwrap();
        let (fixes, err) = suggestions(&said.json, &dir, &said.sandbox);
        assert!(err.is_none(), "{err:?}");
        let applied = apply(&dir, fixes);
        let after = &applied.files["src/main.rs"];
        assert!(!after.contains("HashMap"), "{after}");
        if said.clippy {
            assert!(after.contains("v.is_empty()"), "{after}");
        }
        fs::write(dir.join("src/main.rs"), after).unwrap();
        let said = compiler_messages(&dir, &[], &Switch::off_for_test()).unwrap();
        assert!(said.built);
        let (fixes, err) = suggestions(&said.json, &dir, &said.sandbox);
        assert!(err.is_none() && fixes.is_empty(), "{err:?} {fixes:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) -> bool {
        Process::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn parse(line: &str) -> Args {
        let argv: Vec<String> = line.split_whitespace().map(String::from).collect();
        crate::args::parse(&argv, COMMAND.flags, COMMAND.max_words).unwrap()
    }

    /// The case the 2026-12-10 audit hit: a `use` above the `//!` header
    /// (rustc's E0753, with suggestions to turn every `//!` into `//`) and an
    /// empty `if` clippy wants to rewrite, in a fresh `git init` repository
    /// with no commit.
    const BROKEN: &str = "use std::fmt::Debug;\n//! A small library.\n//!\n//! It has docs.\n\n\
                          /// Whether the list is empty.\n\
                          pub fn empty<T: Debug>(v: Vec<T>) -> bool {\n    if v.len() == 0 {}\n    \
                          v.is_empty()\n}\n";

    fn broken_project(name: &str) -> std::path::PathBuf {
        let dir = scratch(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fixme\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.rs"), BROKEN).unwrap();
        dir
    }

    /// A repository with no commit has nothing to restore from: every file
    /// in it is a change that is not committed.
    #[test]
    fn a_repository_without_commits_is_dirty() {
        let dir = broken_project("nocommit");
        if !git(&dir, &["init", "-q"]) {
            eprintln!("skipped: no git here");
            return;
        }
        let changed = dirty(&dir).expect("a repository");
        assert!(!changed.is_empty(), "{changed:?}");
        if crate::cmd::test::cargo_here() {
            let project = Project::at(&dir).unwrap();
            let err = fix_project(&project, &parse("fix")).unwrap_err();
            assert_eq!(err.code, Code::FIX_DIRTY, "{err}");
        }
        assert_eq!(fs::read_to_string(dir.join("src/lib.rs")).unwrap(), BROKEN);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A file git does not track cannot be restored either.
    #[test]
    fn untracked_files_are_dirty() {
        let dir = scratch("untracked");
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        if !git(&dir, &["init", "-q"])
            || !git(&dir, &["add", "a.rs"])
            || !git(&dir, &["commit", "-q", "-m", "a"])
        {
            eprintln!("skipped: no git here");
            return;
        }
        assert_eq!(dirty(&dir), Some(Vec::<String>::new()));
        fs::write(dir.join("b.rs"), "fn b() {}\n").unwrap();
        let changed = dirty(&dir).expect("a repository");
        assert!(changed.iter().any(|l| l.contains("b.rs")), "{changed:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Code that does not compile is never written, not even with
    /// --allow-dirty: rustc's suggestions for errors are guesses (E0753's turn
    /// every `//!` into `//`), and clippy's on code that does not build can
    /// be wrong (`if v.len() == 0 {}` became `v.len(); 0;`).
    #[test]
    fn writes_nothing_while_the_code_does_not_compile() {
        if !crate::cmd::test::cargo_here() {
            return;
        }
        let dir = broken_project("broken");
        let project = Project::at(&dir).unwrap();
        let r = fix_project(&project, &parse("fix --allow-dirty")).unwrap();
        assert_eq!(fs::read_to_string(dir.join("src/lib.rs")).unwrap(), BROKEN);
        assert!(
            r.findings()
                .iter()
                .any(|f| f.code == Code::FIX_FAILED && f.severity == Severity::Error),
            "{:?}",
            r.findings()
        );
        assert_eq!(r.data_value("fixes"), Some(&json!([])), "{:?}", r.to_json());
        // A dry run shows no edits for it either.
        let r = fix_project(&project, &parse("fix --dry-run")).unwrap();
        assert_eq!(r.data_value("fixes"), Some(&json!([])), "{:?}", r.to_json());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A round whose fixes break the build is put back, file by file, unless
    /// the file changed again since giong fix wrote it.
    #[test]
    fn restore_puts_back_only_what_it_wrote() {
        let dir = scratch("restore");
        fs::write(dir.join("a.rs"), "fixed a\n").unwrap();
        fs::write(dir.join("b.rs"), "edited by hand\n").unwrap();
        let mut written = BTreeMap::new();
        written.insert("a.rs".to_string(), ("old a\n".into(), "fixed a\n".into()));
        written.insert("b.rs".to_string(), ("old b\n".into(), "fixed b\n".into()));
        assert_eq!(restore(&dir, &written), vec!["b.rs".to_string()]);
        assert_eq!(fs::read_to_string(dir.join("a.rs")).unwrap(), "old a\n");
        assert_eq!(
            fs::read_to_string(dir.join("b.rs")).unwrap(),
            "edited by hand\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines() {
        assert_eq!(line_of("a\nb\nc", 0), 1);
        assert_eq!(line_of("a\nb\nc", 2), 2);
        assert_eq!(line_of("a\nb\nc", 99), 3);
        assert_eq!(line_of("é\n", 1), 1);
    }

    /// Paths and ranges are checked before anything is applied.
    #[test]
    fn apply_trusts_no_path_and_no_range() {
        let dir = scratch("trust");
        let outside = dir.with_extension("outside.txt");
        fs::write(&outside, "keep\n").unwrap();
        fs::write(dir.join("a.rs"), "abcdef\n").unwrap();
        let one = |e: Edit| Fix {
            what: "t".into(),
            title: "t".into(),
            edits: vec![e],
        };
        let name = outside.file_name().unwrap().to_str().unwrap().to_string();
        // Outside the project: by `..`, by an absolute path.
        for file in [format!("../{name}"), outside.display().to_string()] {
            let a = apply(&dir, vec![one(edit(&file, 0, 4, "gone"))]);
            assert!(a.done.is_empty() && a.files.is_empty(), "{file}");
            assert_eq!(a.skipped.len(), 1, "{file}");
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep\n");
        // `./a.rs` and `a.rs` are one file: two overlapping fixes, one applies.
        let a = apply(
            &dir,
            vec![one(edit("./a.rs", 0, 2, "X")), one(edit("a.rs", 1, 3, "Y"))],
        );
        assert_eq!((a.done.len(), a.skipped.len()), (1, 1));
        assert_eq!(a.files["a.rs"], "Xcdef\n");
        // The edits of one fix that overlap each other: the fix is skipped.
        let both = Fix {
            what: "t".into(),
            title: "t".into(),
            edits: vec![edit("a.rs", 0, 4, "X"), edit("a.rs", 2, 6, "Y")],
        };
        let a = apply(&dir, vec![both]);
        assert!(a.done.is_empty() && a.files.is_empty());
        // Past the end, and between the bytes of a character: skipped, no panic.
        fs::write(dir.join("u.rs"), "é\n").unwrap();
        let a = apply(
            &dir,
            vec![one(edit("a.rs", 5, 99, "Z")), one(edit("u.rs", 1, 2, "Z"))],
        );
        assert!(a.done.is_empty());
        assert_eq!(a.skipped.len(), 2);
        fs::remove_file(&outside).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
