//! `.giong/processes.json`: what giong started for a project besides
//! `giong dev` itself (a database container from `giong db up`, ...), so that
//! `giong dev status` lists it and `giong dev stop` stops it. Nothing here
//! starts or stops anything; the commands that do call [`add`] and
//! [`remove`]. `giong dev stop` keeps what it stopped in the list, named in
//! `stopped_by_dev` ([`mark_stopped`]), so that the next `giong dev` starts
//! it again; [`add`] (`giong db up` starting it) takes it out of there. A
//! workspace has one list, at its root as its one `giong dev` has, and an
//! entry names its member (`dir`).
//!
//! ```json
//! {"processes": [{"kind": "db", "name": "giong-shop-postgres-3fa2c1",
//!   "engine": "docker", "started_by": "giong db up", "started_at": 1764000000000}],
//!  "stopped_by_dev": ["giong-shop-postgres-3fa2c1"]}
//! ```

use std::path::{Path, PathBuf};

use giong_json::{json, Value};

use crate::state;

/// One thing giong started for the project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// What it is: `db` (a container).
    pub kind: String,
    /// How to find it: the container's name.
    pub name: String,
    /// What runs it: `docker` or `podman` for a container.
    pub engine: String,
    /// The command that started it, for people: `giong db up`.
    pub started_by: String,
    /// Milliseconds since 1970.
    pub started_at: u64,
    /// The member of the workspace it was started for, as a path from the
    /// root, where this list is: `giong db up` is said there again. The whole
    /// path for a member that is not below the root, empty for the root itself.
    pub dir: String,
}

impl Entry {
    /// Whether giong may act on it. The file is in the project folder, which
    /// a cloned repository can fill: only `docker` or `podman` (by name,
    /// looked up on PATH, never a path) and a container with a name as
    /// `giong db up` gives them, not one the user runs for something else.
    pub fn is_safe(&self) -> bool {
        matches!(self.engine.as_str(), "docker" | "podman")
            && self.name.starts_with("giong-")
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }

    /// The directory of the member it was started for. `None` when that is
    /// not there, or neither in the project `root` nor one of `packages`,
    /// those of the workspace as cargo names them: the list can come from a
    /// cloned repository, and giong runs a command in this directory.
    pub fn folder(&self, root: &Path, packages: &[PathBuf]) -> Option<PathBuf> {
        let real = |p: &Path| std::fs::canonicalize(p).ok();
        let dir = real(&root.join(&self.dir))?;
        let member = || packages.iter().any(|p| real(p).as_ref() == Some(&dir));
        (dir.starts_with(real(root)?) || member()).then_some(dir)
    }
}

fn path(root: &Path) -> PathBuf {
    root.join(".giong").join("processes.json")
}

fn read(root: &Path) -> Value {
    state::read_to_string(&path(root))
        .ok()
        .and_then(|t| giong_json::parse(&t).ok())
        .unwrap_or(Value::Null)
}

/// The entries, oldest first; none when the file is missing or unreadable.
pub fn list(root: &Path) -> Vec<Entry> {
    let doc = read(root);
    doc["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(Entry {
                kind: p["kind"].as_str()?.to_string(),
                name: p["name"].as_str()?.to_string(),
                engine: p["engine"].as_str().unwrap_or("").to_string(),
                started_by: p["started_by"].as_str().unwrap_or("").to_string(),
                started_at: p["started_at"].as_u64().unwrap_or(0),
                dir: p["dir"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Records `entry`, replacing one of the same kind and name; it runs, so
/// it is no longer one `giong dev stop` stopped.
pub fn add(root: &Path, entry: Entry) -> std::io::Result<()> {
    let mut all = list(root);
    all.retain(|e| !(e.kind == entry.kind && e.name == entry.name));
    let stopped: Vec<String> = stopped_by_dev(root)
        .into_iter()
        .filter(|n| *n != entry.name)
        .collect();
    all.push(entry);
    write(root, &all, &stopped)
}

/// The names of the entries `giong dev stop` stopped, for the next
/// `giong dev` to start again.
pub fn stopped_by_dev(root: &Path) -> Vec<String> {
    let doc = read(root);
    let names: Vec<String> = list(root).into_iter().map(|e| e.name).collect();
    doc["stopped_by_dev"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .filter(|n| names.iter().any(|m| m == n))
        .map(String::from)
        .collect()
}

/// Notes that `giong dev stop` stopped the entry named `name` (`stopped`),
/// or that it runs again.
pub fn mark_stopped(root: &Path, name: &str, stopped: bool) -> std::io::Result<()> {
    let all = list(root);
    let mut names = stopped_by_dev(root);
    let had = names.iter().any(|n| n == name);
    if stopped == had || !all.iter().any(|e| e.name == name) {
        return Ok(());
    }
    names.retain(|n| n != name);
    if stopped {
        names.push(name.to_string());
    }
    write(root, &all, &names)
}

/// Forgets the entry of this kind and name, if there is one.
pub fn remove(root: &Path, kind: &str, name: &str) -> std::io::Result<()> {
    let mut all = list(root);
    let before = all.len();
    all.retain(|e| !(e.kind == kind && e.name == name));
    if all.len() == before {
        return Ok(());
    }
    save(root, &all)
}

/// As JSON, for `giong dev status`.
pub fn to_json(e: &Entry) -> Value {
    let mut doc = json!({"kind": e.kind, "name": e.name, "engine": e.engine,
                         "started_by": e.started_by, "started_at": e.started_at});
    if !e.dir.is_empty() {
        doc["dir"] = json!(e.dir);
    }
    doc
}

/// Keeps what `giong dev stop` stopped among `all`.
fn save(root: &Path, all: &[Entry]) -> std::io::Result<()> {
    let stopped: Vec<String> = stopped_by_dev(root)
        .into_iter()
        .filter(|n| all.iter().any(|e| e.name == *n))
        .collect();
    write(root, all, &stopped)
}

/// Written aside, then renamed: a reader never sees half a file.
fn write(root: &Path, all: &[Entry], stopped: &[String]) -> std::io::Result<()> {
    state::ensure(root)?;
    let mut doc = json!({"processes": all.iter().map(to_json).collect::<Vec<_>>()});
    if !stopped.is_empty() {
        doc["stopped_by_dev"] = json!(stopped);
    }
    state::replace(&path(root), format!("{doc:#}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn entries_are_added_replaced_and_removed() {
        let root = std::env::temp_dir().join(format!("giong-procs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        assert!(list(&root).is_empty());
        let db = |name: &str, at| Entry {
            kind: "db".into(),
            name: name.into(),
            engine: "docker".into(),
            started_by: "giong db up".into(),
            started_at: at,
            dir: String::new(),
        };
        add(&root, db("a", 1)).unwrap();
        add(&root, db("b", 2)).unwrap();
        add(&root, db("a", 3)).unwrap();
        assert_eq!(list(&root), [db("b", 2), db("a", 3)]);
        remove(&root, "db", "b").unwrap();
        remove(&root, "db", "nope").unwrap();
        assert_eq!(list(&root), [db("a", 3)]);
        assert!(db("giong-shop-postgres-3fa2c1", 0).is_safe());
        for (engine, name) in [
            ("./x.sh", "giong-a"),
            ("/usr/bin/docker", "giong-a"),
            ("sh", "giong-a"),
            ("docker", "giong-a;b"),
            ("docker", "-v"),
            ("docker", ""),
            // Somebody's own container, named by a cloned repository.
            ("docker", "production-db"),
        ] {
            let e = Entry {
                engine: engine.into(),
                ..db(name, 0)
            };
            assert!(!e.is_safe(), "{engine} {name}");
        }
        // The member it was started for, in this project and nowhere else.
        std::fs::create_dir_all(root.join("svc/api")).unwrap();
        let of = |dir: &str| Entry {
            dir: dir.into(),
            ..db("a", 0)
        };
        let real = |p: &str| std::fs::canonicalize(root.join(p)).ok();
        assert_eq!(of("").folder(&root, &[]), real(""));
        assert_eq!(of("svc/api").folder(&root, &[]), real("svc/api"));
        for dir in ["svc/web", "..", "svc/../..", "/"] {
            assert_eq!(of(dir).folder(&root, &[root.join("svc")]), None, "{dir}");
        }
        // What giong dev stop stopped stays listed, for the next giong dev,
        // until giong db up starts it (add) or it goes (remove).
        add(&root, db("b", 4)).unwrap();
        mark_stopped(&root, "a", true).unwrap();
        mark_stopped(&root, "b", true).unwrap();
        mark_stopped(&root, "nope", true).unwrap();
        assert_eq!(stopped_by_dev(&root), ["a", "b"]);
        assert_eq!(list(&root), [db("a", 3), db("b", 4)]);
        add(&root, db("a", 5)).unwrap();
        assert_eq!(stopped_by_dev(&root), ["b"]);
        mark_stopped(&root, "b", false).unwrap();
        assert!(stopped_by_dev(&root).is_empty());
        mark_stopped(&root, "a", true).unwrap();
        remove(&root, "db", "a").unwrap();
        assert!(stopped_by_dev(&root).is_empty());
        remove(&root, "db", "b").unwrap();
        fs::write(path(&root), "not json").unwrap();
        assert!(list(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
