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

use std::collections::{BTreeMap, BTreeSet};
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
    entries(&read(root))
}

fn entries(doc: &Value) -> Vec<Entry> {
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

/// What a runner last read of the list, and of the `.giong/db.json` of each
/// package with a database: it has the password the data was made with, and
/// without it `giong db up` cannot start a container of the list again. The
/// runner writes both where `.giong` was deleted: what they name still runs.
#[derive(Default)]
pub struct Kept {
    /// The text of the list, empty as long as there was none.
    list: String,
    /// The text of each `db.json`, by the directory of its package.
    databases: BTreeMap<PathBuf, String>,
}

impl Kept {
    /// Reads them again. Without a list, what was read last stays. With one,
    /// a `db.json` that is gone was removed on purpose. `packages` as for
    /// [`Entry::folder`].
    pub fn read(&mut self, root: &Path, packages: &[PathBuf]) {
        let Ok(list) = state::read_to_string(&path(root)) else {
            return;
        };
        self.list = list;
        // Not only those of the list: `giong db down` takes the container out
        // of it, and leaves the data and its password.
        let mut dirs: BTreeSet<PathBuf> = std::mem::take(&mut self.databases)
            .into_keys()
            .chain(std::fs::canonicalize(root))
            .collect();
        let entries = self.entries();
        dirs.extend(entries.iter().filter_map(|e| e.folder(root, packages)));
        for dir in dirs {
            if let Ok(text) = state::read_to_string(&db_json(&dir)) {
                self.databases.insert(dir, text);
            }
        }
    }

    /// The entries of the list.
    pub fn entries(&self) -> Vec<Entry> {
        entries(&giong_json::parse(&self.list).unwrap_or(Value::Null))
    }

    /// Writes them where the list was deleted with the `.giong` it was in and
    /// there is a `.giong` again. Never over a file that is there.
    pub fn put_back(&self, root: &Path) {
        if self.list.is_empty()
            || state::exists(&path(root))
            || state::replace(&path(root), self.list.as_bytes()).is_err()
        {
            return;
        }
        for (dir, text) in &self.databases {
            // A member of the workspace has a `.giong` of its own.
            let _ = std::fs::create_dir(state::dir(dir));
            if !state::exists(&db_json(dir)) {
                let _ = state::replace_private(&db_json(dir), text.as_bytes());
            }
        }
    }
}

fn db_json(dir: &Path) -> PathBuf {
    state::dir(dir).join("db.json")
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

    #[test]
    fn what_a_runner_read_is_put_back_where_giong_was_deleted() {
        let root = std::env::temp_dir().join(format!("giong-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let member = root.join("svc/api");
        fs::create_dir_all(member.join(".giong")).unwrap();
        let entry = |name: &str, dir: &str| Entry {
            kind: "db".into(),
            name: name.into(),
            engine: "docker".into(),
            started_by: "giong db up".into(),
            started_at: 1,
            dir: dir.into(),
        };
        let both = [entry("a", ""), entry("b", "svc/api")];
        both.iter().for_each(|e| add(&root, e.clone()).unwrap());
        fs::write(db_json(&root), "of the root").unwrap();
        fs::write(db_json(&member), "of the member").unwrap();
        let clean = || {
            for dir in [&root, &member] {
                let _ = fs::remove_dir_all(dir.join(".giong"));
            }
        };
        let mut kept = Kept::default();
        kept.read(&root, &[]);

        // Into a new .giong, never making the one of the project.
        clean();
        kept.read(&root, &[]);
        kept.put_back(&root);
        assert!(!root.join(".giong").exists() && !member.join(".giong").exists());
        fs::create_dir(root.join(".giong")).unwrap();
        kept.put_back(&root);
        assert_eq!(list(&root), both);
        let text = |dir: &Path| fs::read_to_string(db_json(dir)).unwrap();
        assert_eq!(text(&root), "of the root");
        assert_eq!(text(&member), "of the member");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(db_json(&member)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Never over a file that is there. One that is gone beside a list was
        // removed on purpose.
        remove(&root, "db", "a").unwrap();
        fs::remove_file(db_json(&root)).unwrap();
        kept.put_back(&root);
        assert_eq!(list(&root), [entry("b", "svc/api")]);
        assert!(!db_json(&root).exists());

        // giong db down leaves the data, and what opens it.
        kept.read(&root, &[]);
        remove(&root, "db", "b").unwrap();
        kept.read(&root, &[]);
        clean();
        fs::create_dir(root.join(".giong")).unwrap();
        fs::create_dir(member.join(".giong")).unwrap();
        fs::write(db_json(&member), "a new one").unwrap();
        kept.put_back(&root);
        assert!(list(&root).is_empty() && !db_json(&root).exists());
        assert_eq!(text(&member), "a new one");
        fs::remove_file(db_json(&member)).unwrap();
        fs::remove_file(path(&root)).unwrap();
        kept.put_back(&root);
        assert_eq!(text(&member), "of the member");
        let _ = fs::remove_dir_all(&root);
    }
}
