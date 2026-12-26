//! `giong add <postgres|mysql|redis>`: puts a store into the project of the
//! current directory: the crate, the variable, the files `giong new` would
//! have written for it, and the lines to put into the service's own code.
//!
//! Three promises: everything is worked out before the first write, and the
//! writes are all or none (`together`); a file that exists is changed only
//! when it is `Cargo.toml`, `.env.example` or `.env`, and there only by adding
//! lines; the person's Rust code is never edited, the lines for it are printed
//! with their places (`lines`). The files are the templates of `giong new`,
//! rendered as it renders them.

use std::fs;
use std::path::{Path, PathBuf};

use giong_json::{json, Map, Value};

use super::{ai, db, Command};
use crate::args::{guess, Args, Flag, Kind};
use crate::code::Code;
use crate::dotenv;
use crate::project::{find_manifest_dir, Project};
use crate::report::{portable, Failure, Finding, Report, Severity};
use crate::scaffold::{self, Db, Options, Template, GIONG_VERSION};
use crate::versions::is_giong_crate;

mod deps;
mod lines;
mod together;

use deps::Dependency;
use lines::{At, Snippet};
use together::{find, Change, Found};

pub const COMMAND: Command = Command {
    name: "add",
    summary: "put PostgreSQL, MySQL or Redis into this project",
    usage: "giong add <postgres|mysql|redis> [--dry-run]\n\n\
            Puts a store into the project of the current directory, as giong new --db would \
            have: the crate in Cargo.toml (in the form giong itself has there), DATABASE_URL or \
            REDIS_URL in .env.example and .env, the migrations and an example (a users API, or \
            counters in redis). Then it prints the few lines that connect them in your own \
            code, each with the file and the line it goes to: giong add never edits Rust code, \
            and never replaces a file. Safe to run twice: what is there already is left alone.\n\n\
            postgres (postgresql, pg), mysql (mariadb), redis (valkey). A project has one SQL \
            database, so postgres and mysql are refused beside another one, SQLite included; \
            redis goes with any. For another crate: cargo add <crate>.",
    flags: &[Flag {
        name: "dry-run",
        kind: Kind::Switch,
        help: "print what would change, and the lines, without writing anything",
    }],
    // One store at a time; more words get that answer.
    max_words: 3,
    run,
};

/// A store `giong add` knows.
#[derive(Clone, Copy, Debug)]
struct Store {
    db: Db,
    title: &'static str,
    krate: &'static str,
    var: &'static str,
    /// The schemes of its addresses.
    schemes: &'static [&'static str],
    what: &'static str,
}

const STORES: [Store; 3] = [
    Store {
        db: Db::Postgres,
        title: "PostgreSQL",
        krate: "giong-postgres",
        var: "DATABASE_URL",
        schemes: &["postgres", "postgresql"],
        what: "PostgreSQL, with migrations and a users API as an example",
    },
    Store {
        db: Db::Mysql,
        title: "MySQL",
        krate: "giong-mysql",
        var: "DATABASE_URL",
        schemes: &["mysql"],
        what: "MySQL or MariaDB, with migrations and a users API as an example",
    },
    Store {
        db: Db::Redis,
        title: "Redis",
        krate: "giong-redis",
        var: "REDIS_URL",
        schemes: &["redis", "rediss"],
        what: "Redis or Valkey, with counters as an example",
    },
];

/// The crates that say which SQL database a project is on.
const SQL_CRATES: [(&str, &str); 3] = [
    ("rusqlite", "SQLite"),
    ("giong-postgres", "PostgreSQL"),
    ("giong-mysql", "MySQL"),
];

impl Store {
    fn sql(&self) -> bool {
        self.db != Db::Redis
    }

    fn name(&self) -> &'static str {
        self.db.name()
    }

    /// The scheme of an address that is not one of this store.
    fn not_its_own<'a>(&self, value: &'a str) -> Option<&'a str> {
        scheme(value).filter(|s| !self.schemes.contains(s))
    }
}

/// The store the words name: one.
fn store(words: &[String]) -> Result<Store, Failure> {
    let named = |w: &str| Db::parse(&w.trim().to_ascii_lowercase());
    let usage = |what: String, fix: String| Err(Failure::new(Code::USAGE, what, fix));
    let (word, several) = match words {
        [one] if !one.contains(',') => (one.as_str(), false),
        _ => ("", true),
    };
    if several {
        let each: Vec<String> = words
            .iter()
            .flat_map(|w| w.split(','))
            .filter_map(named)
            .map(|d| format!("giong add {}", d.name()))
            .collect();
        return usage(
            "giong add takes one store at a time".into(),
            if each.is_empty() {
                "giong add postgres, giong add mysql or giong add redis".into()
            } else {
                each.join(", then ")
            },
        );
    }
    match named(word) {
        Some(Db::Sqlite) => usage(
            "giong add has no sqlite: a SQLite database is a file the service opens itself, with \
             no server and no address to add"
                .into(),
            "giong new <name> starts a project on SQLite. To put it into this one, copy \
             src/db.rs, src/migrations.rs, build.rs, migrations/ and the rusqlite line of \
             Cargo.toml from such a project"
                .into(),
        ),
        Some(db) => Ok(STORES
            .into_iter()
            .find(|s| s.db == db)
            .expect("each of the others is listed")),
        None => {
            let bare = word.strip_prefix("giong-").unwrap_or(word);
            if let Some(db) = named(bare).filter(|_| bare != word) {
                return usage(
                    format!("giong add takes the name of the store, not of its crate {word:?}"),
                    format!("giong add {}", db.name()),
                );
            }
            let is_crate = !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            let other = if is_crate { word } else { "<crate>" };
            let fix =
                format!("giong add takes postgres, mysql or redis; cargo add {other} adds a crate");
            usage(
                format!("giong add has no store {word:?}"),
                guess("add", word, &STORES.map(|s| s.name()), &fix),
            )
        }
    }
}

/// The package a store goes into.
struct Package {
    /// The workspace's directory; every path is printed relative to it.
    root: PathBuf,
    dir: PathBuf,
    name: String,
    /// The library's name in code.
    library: Option<String>,
    /// Its entry of `cargo metadata`.
    metadata: Value,
}

impl Package {
    /// The package of the current directory. At the root of a workspace that
    /// is no package on giong itself, the only member that is one.
    fn here() -> Result<Package, Failure> {
        let project = Project::here()?;
        let cwd = std::env::current_dir().unwrap_or_default();
        let near = find_manifest_dir(&cwd).unwrap_or(cwd);
        Package::of(&project, &near)
    }

    fn of(project: &Project, near: &Path) -> Result<Package, Failure> {
        let root = project.root.clone();
        let dir_of = |p: &Value| {
            let manifest = Path::new(p["manifest_path"].as_str().unwrap_or(""));
            manifest.parent().unwrap_or(Path::new("")).to_path_buf()
        };
        let at_root = same_place(near, &root);
        let on_giong: Vec<&Value> = project
            .packages()
            .filter(|p| normal_deps(p).any(|d| d["name"].as_str().is_some_and(is_giong_crate)))
            .collect();
        let own = on_giong.iter().find(|p| same_place(&dir_of(p), near));
        let chosen = match (own, on_giong.as_slice()) {
            (Some(p), _) => p,
            (None, [one]) if at_root => one,
            (None, [_, ..]) if at_root => {
                let dirs: Vec<String> = on_giong
                    .iter()
                    .map(|p| format!("cd {}", relative(&root, &dir_of(p))))
                    .collect();
                return Err(Failure::new(
                    Code::USAGE,
                    format!(
                        "this is the root of a workspace with {} packages on giong, and a store \
                         goes into one of them",
                        dirs.len()
                    ),
                    format!(
                        "go to one, then run giong add again: {}",
                        dirs.join(", or ")
                    ),
                ));
            }
            _ => {
                return Err(Failure::new(
                    Code::NOT_GIONG_PROJECT,
                    format!("{} does not depend on giong", near.display()),
                    "run giong add in a project on giong (giong new <name> starts one)",
                ))
            }
        };
        let is_lib = |t: &&Value| {
            let kinds = t["kind"].as_array().into_iter().flatten();
            kinds.filter_map(Value::as_str).any(|k| k.contains("lib"))
        };
        let targets = chosen["targets"].as_array().into_iter().flatten();
        Ok(Package {
            root,
            dir: dir_of(chosen),
            name: chosen["name"].as_str().unwrap_or("").to_string(),
            library: targets
                .clone()
                .find(is_lib)
                .and_then(|t| t["name"].as_str())
                .map(|n| n.replace('-', "_")),
            metadata: (*chosen).clone(),
        })
    }

    /// Its `[dependencies]` on `krate`, as cargo reads it: of two, the one
    /// under the crate's own name.
    fn dependency(&self, krate: &str) -> Option<&Value> {
        normal_deps(&self.metadata)
            .filter(|d| d["name"] == krate)
            .min_by_key(|d| d["rename"].is_string())
    }

    fn has_feature(&self, krate: &str, feature: &str) -> bool {
        self.dependency(krate).is_some_and(|d| {
            let list = d["features"].as_array().into_iter().flatten();
            list.filter_map(Value::as_str).any(|f| f == feature)
        })
    }

    /// The name of `krate` in the package's code: its own, or the one that
    /// Cargo.toml gives it (`pg = { package = "giong-postgres" }`).
    fn in_code(&self, krate: &str) -> String {
        let renamed = self.dependency(krate).and_then(|d| d["rename"].as_str());
        renamed.unwrap_or(krate).replace('-', "_")
    }

    /// `code`, which calls the template's crates by their own names, with the
    /// names the package has for them. Only those: `users` is a crate too, and
    /// a module here.
    fn named_here(&self, code: &str) -> String {
        let mut code = code.to_string();
        let with_any = ["giong", "giong-web", "serde_json"];
        for krate in with_any.into_iter().chain(STORES.map(|s| s.krate)) {
            code = call_it(&code, &krate.replace('-', "_"), &self.in_code(krate));
        }
        code
    }

    /// What is at `path`, a file of the package or of its workspace: cargo
    /// allows a member outside the workspace's folder.
    fn find(&self, path: &Path) -> Found {
        match find(&self.dir, path) {
            Found::Not(_) if !same_place(&self.dir, &self.root) => find(&self.root, path),
            found => found,
        }
    }

    /// A path as it is printed: relative to the workspace, with `/`.
    fn shown(&self, path: &Path) -> String {
        relative(&self.root, path)
    }
}

/// The same folder, however the two paths come to it. Paths are used as cargo
/// gives them: the canonical form on Windows (`\\?\C:\..`) is one that
/// `cmd` cannot start in.
fn same_place(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The dependencies that are neither for tests nor for the build script.
fn normal_deps(package: &Value) -> impl Iterator<Item = &Value> {
    let all = package["dependencies"].as_array().into_iter().flatten();
    all.filter(|d| d["kind"].is_null())
}

fn relative(root: &Path, path: &Path) -> String {
    let path = path.strip_prefix(root).unwrap_or(path);
    if path.as_os_str().is_empty() {
        return ".".into();
    }
    portable(path.display().to_string())
}

/// Everything `giong add` will do and say.
#[derive(Default)]
struct Plan {
    changes: Vec<Change>,
    /// What each changed file gets, by its shown path.
    changed: Vec<(String, String)>,
    created: Vec<String>,
    /// A file it would have written or changed, and why it does not.
    left_alone: Vec<(String, String)>,
    snippets: Vec<Snippet>,
    /// The migrations have to be applied with `giong db migrate`.
    by_hand: bool,
    /// The project's code uses the crate already.
    in_use: bool,
    /// What a person should know about how it fits.
    notes: Vec<String>,
}

fn plan(p: &Package, store: Store) -> Result<Plan, Failure> {
    let mut plan = Plan::default();
    let template = |dbs: &[Db]| {
        let mut o = Options::new(&p.name, Template::Web);
        o.dbs = dbs.to_vec();
        scaffold::files_of(&o)
    };
    let (mut with, without) = (template(&[store.db])?, template(&[])?);
    for file in &mut with {
        file.text = p.named_here(&file.text);
    }
    let env = Env::read(p, store);
    refuse_other_sql(p, store, &env)?;

    let own = rust_files(&p.dir);
    let in_code = p.in_code(store.krate);
    // The files of an earlier `giong add` name the crate too, before anything
    // uses them.
    let from_add = |path: &str, text: &str| {
        let ours = ["src/migrations.rs", "src/users.rs", "src/counters.rs"];
        ours.contains(&path) && same(text, text_of(&with, path))
    };
    plan.in_use = own.iter().any(|(path, text)| {
        let uses_it = |l: &str| !l.trim_start().starts_with("//") && uses(l, &in_code);
        path.starts_with("src/") && !from_add(path, text) && text.lines().any(uses_it)
    });
    let lib = own.iter().find(|(f, _)| f == "src/lib.rs");
    let laid_out = p.library.is_some()
        && lib.is_some_and(|(_, t)| t.lines().any(|l| l == "pub struct State {"))
        && p.has_feature("giong-web", "serde")
        && (p.dependency("serde").is_none() || p.has_feature("serde", "derive"));
    // What the example derives looks for the crate under its own name.
    let serde = p.in_code("serde");
    let web = laid_out && serde == "serde";

    let files = if plan.in_use {
        Files::default()
    } else {
        files(p, store, web, &with, &mut plan)
    };
    manifests(p, store, &files, text_of(&with, "Cargo.toml"), &mut plan)?;
    env.add(p, store, &example_lines(&with, &without), &mut plan);
    if !plan.in_use {
        plan.snippets = lines::lines(&lines::Wanted {
            db: store.db,
            files: &own,
            library: p.library.as_deref(),
            migrations: files.migrations,
            example: files.example,
            web,
        });
        for s in &mut plan.snippets {
            s.text = p.named_here(&s.text);
        }
        if laid_out && !web {
            plan.notes.push(format!(
                "There is no example: what it derives needs serde under its own name, and \
                 Cargo.toml calls it {serde}."
            ));
        } else if !web {
            plan.notes.push(format!(
                "This project is not laid out as the web service giong new writes, so there is \
                 no example for it. giong new --db {0} writes a web service on {1}, and giong \
                 new --template worker --db {0} a queue of jobs in it.",
                store.name(),
                store.title
            ));
        }
    }
    Ok(plan)
}

/// Whether a name begins a path after `before`: `time` does not in
/// `std::time`, nor `giong` in `my_giong::x`.
fn begins_path(before: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    !before.strip_suffix("::").unwrap_or(before).ends_with(part)
}

/// Whether a line of code uses the crate that is called `name` in it: a path
/// begins with it, or it is imported whole. The word alone does not say so: a
/// project can call the crate `redis`, and a field or an address too.
fn uses(line: &str, name: &str) -> bool {
    line.match_indices(name).any(|(i, _)| {
        let (before, after) = (&line[..i], &line[i + name.len()..]);
        let import = ["use ", "use ::", "crate "];
        begins_path(before) && after.starts_with("::")
            || import.iter().any(|w| before.ends_with(w))
                && (after.starts_with(';') || after.starts_with(" as "))
    })
}

/// `code` with the paths that begin with the crate `own` beginning with `name`
/// instead. A name that is no path stays: `giong db new` in a comment.
fn call_it(code: &str, own: &str, name: &str) -> String {
    let path = format!("{own}::");
    let mut out = String::with_capacity(code.len());
    for (i, piece) in code.split(path.as_str()).enumerate() {
        if i > 0 {
            out.push_str(if begins_path(&out) { name } else { own });
            out.push_str("::");
        }
        out.push_str(piece);
    }
    out
}

/// A file of the rendered template; empty when it has none of that name.
fn text_of<'a>(files: &'a [scaffold::File], path: &str) -> &'a str {
    let file = files.iter().find(|f| f.path == path);
    file.map_or("", |f| f.text.as_str())
}

/// One SQL database per project, as `giong new` has it: another one that is
/// there already, or the address of one, is refused before anything changes.
fn refuse_other_sql(p: &Package, store: Store, env: &Env) -> Result<(), Failure> {
    let refuse =
        |what: String, fix: String| Err(Failure::new(Code::BAD_TEMPLATE_CHOICE, what, fix));
    if store.sql() && p.dependency(store.krate).is_none() {
        let other = SQL_CRATES
            .into_iter()
            .find(|(krate, _)| p.dependency(krate).is_some());
        if let Some((krate, title)) = other {
            return refuse(
                format!(
                    "{} is on {title} ({krate} in Cargo.toml), and a project has one SQL database",
                    p.name
                ),
                format!(
                    "{} starts one on {} with the same layout: move your code there, its SQL and \
                     migrations/ are {title}'s. Redis goes beside {title}: giong add redis",
                    new_beside(p, store),
                    store.title
                ),
            );
        }
    }
    for files in [&env.set, &env.example] {
        let Some((file, var)) = value_in(files, store.var) else {
            continue;
        };
        if let Some(scheme) = store.not_its_own(&var.value) {
            let shown = p.shown(&file.path);
            return refuse(
                format!(
                    "{} in {shown} (line {}) is a {scheme} address, and giong add {} is for {}",
                    store.var,
                    var.line,
                    store.name(),
                    store.title
                ),
                if store.db == Db::Mysql && scheme == "mariadb" {
                    "giong-mysql reads the address of a MariaDB as mysql://..: change the scheme, \
                     then run giong add mysql again"
                        .into()
                } else if store.sql() {
                    let way = if file.path.starts_with(&p.dir) {
                        "If nothing uses the address any more, take the line out".into()
                    } else {
                        let own = p.shown(&p.dir.join(".env"));
                        format!(
                            "If it is another member's address, put {}'s own in {own}",
                            p.name
                        )
                    };
                    format!(
                        "a project has one SQL database: {} starts one on {}. {way} and run giong \
                         add {} again",
                        new_beside(p, store),
                        store.title,
                        store.name()
                    )
                } else {
                    format!(
                        "give the variable of that address another name, then run giong add {} \
                         again",
                        store.name()
                    )
                },
            );
        }
    }
    Ok(())
}

/// The scheme of an address (`sqlite:data/app.db`, `mysql://..`), when the
/// value is one.
fn scheme(value: &str) -> Option<&str> {
    let (scheme, rest) = value.split_once(':')?;
    let word = !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric());
    (word && (rest.starts_with("//") || scheme == "sqlite")).then_some(scheme)
}

/// `giong new ../<name>-postgres --db postgres`, out of the workspace.
fn new_beside(p: &Package, store: Store) -> String {
    let name = format!("{}-{}", p.name, store.name());
    let name = match scaffold::check_name(&name) {
        Ok(()) => name,
        Err(_) => format!("my-{}", store.name()),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let depth = cwd
        .ancestors()
        .position(|d| same_place(d, &p.root))
        .unwrap_or(0);
    format!(
        "giong new {}{name} --db {}",
        "../".repeat(depth + 1),
        store.name()
    )
}

/// The Rust files of the package under `src/` and `tests/`, sorted: the path
/// with `/`, and the text.
fn rust_files(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.join("src"), dir.join("tests")];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            // A link is not followed: it may lead back up.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                todo.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                if let Ok(text) = fs::read_to_string(&path) {
                    out.push((relative(dir, &path), text));
                }
            }
        }
    }
    crate::order::sort(&mut out);
    out
}

/// Which parts of the template the project has now.
#[derive(Default)]
struct Files {
    /// `build.rs` and `src/migrations.rs`, which belong together.
    migrations: bool,
    /// `src/users.rs` with its table, or `src/counters.rs`.
    example: bool,
}

/// Plans the template's files. Some belong together: none of a set is written
/// when one of them is there already as something else.
fn files(
    p: &Package,
    store: Store,
    web: bool,
    template: &[scaffold::File],
    plan: &mut Plan,
) -> Files {
    let rendered = |file: &str| text_of(template, file);
    let mut have = Files::default();
    if store.sql() {
        let manifest = fs::read_to_string(p.dir.join("Cargo.toml")).unwrap_or_default();
        let script = deps::package_value(&manifest, "build");
        let folder = p.dir.join("migrations");
        // The template's build script stops the build at a file that is
        // refused here, and `giong db migrate` takes none of them then.
        let known = db::read_migrations(&folder);
        if script.as_deref().is_some_and(|s| s != "build.rs") {
            plan.left_alone.push((
                p.shown(&p.dir.join("Cargo.toml")),
                "its build script is not build.rs, so the migrations are not embedded".into(),
            ));
        } else if let Err(f) = &known {
            plan.left_alone.push((
                p.shown(&folder),
                format!("{}: the migrations are not embedded", f.what),
            ));
        } else {
            let set = ["build.rs", "src/migrations.rs"].map(|f| (f, rendered(f).to_string()));
            have.migrations = whole_set(p, &set, "the migrations are not embedded", plan);
        }
        plan.by_hand = !have.migrations && known.is_ok();
        let init = "migrations/0001_init.sql";
        let is_ours = |file: &str| {
            let there = fs::read_to_string(p.dir.join(file));
            there.is_ok_and(|text| same(&text, rendered(file)))
        };
        let others = fs::read_dir(&folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .any(|name| name.ends_with(".sql") && !(name == "0001_init.sql" && is_ours(init)));
        have.example = web && is_ours(init) && is_ours("src/users.rs");
        if have.example || others {
            // An earlier run wrote it, or the project has tables of its own
            // and nothing to be shown.
            return have;
        }
        if web {
            let set = [init, "src/users.rs"].map(|f| (f, rendered(f).to_string()));
            have.example = whole_set(p, &set, "the example is not written", plan);
        }
        if !have.example {
            let engine: Vec<_> = db::Engine::parse(store.name()).into_iter().collect();
            let set = [(init, db::migration_header("init", &engine))];
            whole_set(p, &set, "write migrations with giong db new", plan);
        }
    } else if web {
        let set = [("src/counters.rs", rendered("src/counters.rs").to_string())];
        have.example = whole_set(p, &set, "the example is not written", plan);
    }
    have
}

/// Plans files that belong together. `false`, with the reason, when one of
/// them is there as something else.
fn whole_set(p: &Package, set: &[(&str, String)], so: &str, plan: &mut Plan) -> bool {
    let found: Vec<(PathBuf, Found)> = set
        .iter()
        .map(|(file, _)| {
            let path = p.dir.join(file);
            // `mod users;` is users.rs or users/mod.rs, and rustc refuses to
            // choose when both are there.
            let folder = path.with_extension("").join("mod.rs");
            let path = if file.starts_with("src/") && folder.is_file() {
                folder
            } else {
                path
            };
            let found = p.find(&path);
            (path, found)
        })
        .collect();
    let mut whole = true;
    for ((path, found), (_, text)) in found.iter().zip(set) {
        let why = match found {
            Found::Missing => continue,
            Found::File { text: have, .. } if same(have, text) => continue,
            Found::File { .. } => "it is the project's own".to_string(),
            Found::Not(why) => why.clone(),
        };
        plan.left_alone
            .push((p.shown(path), format!("{why}: {so}")));
        whole = false;
    }
    if whole {
        for ((path, found), (_, text)) in found.into_iter().zip(set) {
            if found == Found::Missing {
                plan.created.push(p.shown(&path));
                plan.changes.push(Change {
                    path,
                    before: None,
                    after: text.clone(),
                });
            }
        }
    }
    whole
}

/// The same text, whatever a checkout on Windows made of the line ends.
fn same(a: &str, b: &str) -> bool {
    a.lines().eq(b.lines())
}

/// Plans the lines of Cargo.toml: the store's crate where giong comes from,
/// and what the example needs besides.
fn manifests(
    p: &Package,
    store: Store,
    files: &Files,
    template: &str,
    plan: &mut Plan,
) -> Result<(), Failure> {
    let mut wanted: Vec<&str> = Vec::new();
    // The migrations run on giong's own crate, which a project may only have
    // through giong-web.
    if files.migrations && p.dependency("giong").is_none() {
        wanted.push("giong");
    }
    if p.dependency(store.krate).is_none() {
        wanted.push(store.krate);
    }
    // The crates the example names; giong-web is there, or it would not be
    // written.
    if files.example {
        let uses: &[&str] = if store.sql() {
            &["serde", "serde_json"]
        } else {
            &["serde"]
        };
        wanted.extend(uses.iter().filter(|c| p.dependency(c).is_none()));
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let mut own = Toml::open(p, &p.dir)?;
    let mut root = Toml::open(p, &p.root)?;
    let one = p.dir == p.root;
    let table = ["dependencies"];
    let shared = ["workspace", "dependencies"];
    let file = own.shown.clone();
    let shape = |what: String| {
        Failure::new(
            Code::MANIFEST_SHAPE,
            what,
            format!(
                "write giong = \"{GIONG_VERSION}\" under [dependencies] of {file}, or add {} \
                 there by hand, then run giong add {} again",
                store.krate,
                store.name()
            ),
        )
    };
    let named: Vec<_> = crate::manifest::scan(&own.text)
        .into_iter()
        .filter(|d| d.table == "dependencies" && is_giong_crate(&d.crate_name))
        .collect();
    let like = named
        .iter()
        .find(|d| d.crate_name == "giong")
        .or(named.first())
        .and_then(|d| Some((&d.crate_name, Dependency::read(&own.text, &table, &d.key)?)));
    let Some((like_crate, like)) = like else {
        return Err(shape(format!(
            "giong is not under [dependencies] of {file}, so the form of {} is not known",
            store.krate
        )));
    };
    for krate in wanted {
        let in_root = |root: &Toml| Dependency::read(&root.text, &shared, krate).is_some();
        let of_workspace = like.is_workspace() && (is_giong_crate(krate) || in_root(&root));
        if of_workspace && !in_root(&root) {
            let source = Dependency::read(&root.text, &shared, &like.key);
            let new = source
                .as_ref()
                .and_then(|s| s.sibling(like_crate, krate))
                .ok_or_else(|| no_sibling(krate, like_crate, &root.shown))?;
            checkout_has(&p.root, &new, krate, &root.shown)?;
            root.add(&new, &shared);
            if one {
                own.text = root.text.clone();
            }
            plan_note(plan, &root.shown, krate);
        }
        let new = if of_workspace {
            let needs = Dependency::read(template, &table, krate);
            let there = Dependency::read(&root.text, &shared, krate);
            Dependency::of_workspace(krate, &like).with_features(needs, there)
        } else if is_giong_crate(krate) {
            let new = like
                .sibling(like_crate, krate)
                .ok_or_else(|| no_sibling(krate, like_crate, &own.shown))?;
            checkout_has(&p.dir, &new, krate, &own.shown)?;
            new
        } else {
            Dependency::read(template, &table, krate).expect("the template has what it uses")
        };
        own.add(&new, &table);
        if one {
            root.text = own.text.clone();
        }
        plan_note(plan, &own.shown, krate);
        let there = crate::manifest::scan(&own.text)
            .iter()
            .any(|d| d.table == "dependencies" && d.crate_name == krate);
        if !there {
            return Err(shape(format!(
                "{krate} could not be written under [dependencies] of {file}"
            )));
        }
    }
    let both = if one { vec![own] } else { vec![root, own] };
    for toml in both {
        if toml.text != toml.before {
            plan.changes.insert(
                0,
                Change {
                    path: toml.path,
                    before: Some(toml.before),
                    after: toml.text,
                },
            );
        }
    }
    Ok(())
}

/// Adds `what` to what is said of a changed file.
fn plan_note(plan: &mut Plan, file: &str, what: &str) {
    match plan.changed.iter_mut().find(|(f, _)| f == file) {
        Some((_, all)) if all.split(", ").any(|w| w == what) => {}
        Some((_, all)) => {
            all.push_str(", ");
            all.push_str(what);
        }
        None => plan.changed.push((file.to_string(), what.to_string())),
    }
}

fn no_sibling(krate: &str, like: &str, file: &str) -> Failure {
    Failure::new(
        Code::BAD_GIONG_PATH,
        format!("the path of {like} in {file} does not say where {krate} is"),
        format!("add {krate} to {file} by hand, beside {like}, then run giong add again"),
    )
}

/// A path of a Cargo.toml as the system takes it. On Windows `giong new
/// --giong-path` writes `\\?\C:\giong/giong-web`: cargo reads that, while the
/// system takes nothing but `\` after such a beginning.
fn on_disk(path: &str) -> String {
    match path.starts_with(r"\\?\") {
        true => path.replace('/', r"\"),
        false => path.to_string(),
    }
}

/// A crate by path has to be there, or the project would not build.
fn checkout_has(from: &Path, dep: &Dependency, krate: &str, file: &str) -> Result<(), Failure> {
    let Some(path) = dep.path() else {
        return Ok(());
    };
    if from.join(on_disk(&path)).join("Cargo.toml").is_file() {
        return Ok(());
    }
    Err(Failure::new(
        Code::BAD_GIONG_PATH,
        format!("{file} takes giong by path, and there is no {krate} at {path}"),
        "point the path at a checkout of giong that has it (git clone \
         https://github.com/giong-run/Giong)",
    ))
}

/// A Cargo.toml as it is and as it will be.
struct Toml {
    path: PathBuf,
    shown: String,
    before: String,
    text: String,
}

impl Toml {
    fn open(p: &Package, dir: &Path) -> Result<Toml, Failure> {
        let path = dir.join("Cargo.toml");
        let shown = p.shown(&path);
        match p.find(&path) {
            Found::File { real, text } => Ok(Toml {
                path: real,
                shown,
                before: text.clone(),
                text,
            }),
            Found::Missing => Err(Failure::new(
                Code::WRITE_FAILED,
                format!("{shown} is gone"),
                "run giong add again",
            )),
            Found::Not(why) => Err(Failure::new(
                Code::WRITE_FAILED,
                format!("{shown} is not changed: {why}"),
                "make it a file of the project, then run giong add again",
            )),
        }
    }

    fn add(&mut self, dep: &Dependency, table: &[&str]) {
        self.text = dep.write_into(&self.text, table);
    }
}

/// `.env` or `.env.example`, where the project has it.
struct EnvFile {
    path: PathBuf,
    vars: Vec<dotenv::Var>,
}

impl EnvFile {
    /// The value a service gets: of a key that is there twice, the last.
    fn var(&self, key: &str) -> Option<&dotenv::Var> {
        self.vars
            .iter()
            .rfind(|v| v.key == key && !v.value.is_empty())
    }

    fn has(&self, key: &str) -> bool {
        self.vars.iter().any(|v| v.key == key)
    }
}

/// The value a service gets of `key`, with the file it is in: of the first
/// one that has it, since the package's own comes before the workspace's.
fn value_in<'a>(files: &'a [EnvFile], key: &str) -> Option<(&'a EnvFile, &'a dotenv::Var)> {
    files.iter().find_map(|f| Some((f, f.var(key)?)))
}

/// The files a package's variables are in, `.env` and `.env.example`: of each
/// name its own first, then the workspace's, which a service gets too
/// ([`dotenv::folders`]). The workspace's example is for all its members: one
/// with the address of another database speaks of another member, and is left
/// out.
struct Env {
    set: Vec<EnvFile>,
    example: Vec<EnvFile>,
}

impl Env {
    fn read(p: &Package, store: Store) -> Env {
        let all = |name: &str| {
            let folders = dotenv::folders(&p.root, &p.dir).into_iter().rev();
            let files = folders.filter_map(|dir| {
                let path = dir.join(name);
                fs::symlink_metadata(&path).ok()?;
                // Only a file: a pipe would keep the command waiting.
                let text = path.is_file().then(|| fs::read_to_string(&path).ok());
                let text = text.flatten().unwrap_or_default();
                Some(EnvFile {
                    path,
                    vars: dotenv::parse(&text).0,
                })
            });
            files.collect::<Vec<_>>()
        };
        let mut example = all(".env.example");
        example.retain(|f| {
            let other = f.var(store.var).and_then(|v| store.not_its_own(&v.value));
            other.is_none() || f.path.starts_with(&p.dir)
        });
        Env {
            set: all(".env"),
            example,
        }
    }

    /// Plans the variable in the nearest file of each name, unless one of them
    /// has it. `.env` holds one machine's settings and is made by `giong db
    /// up` or by hand, so a missing one stays missing. The workspace's is left
    /// as it is too: every other member's service would get the variable.
    fn add(&self, p: &Package, store: Store, lines: &EnvLines, plan: &mut Plan) {
        for (files, name) in [(&self.example, ".env.example"), (&self.set, ".env")] {
            let Some(file) = files.first() else {
                if name == ".env.example" {
                    let path = p.dir.join(name);
                    plan.created.push(p.shown(&path));
                    plan.changes.push(Change {
                        path,
                        before: None,
                        after: format!("{}{}", lines.head, lines.new),
                    });
                }
                continue;
            };
            let of_all = name == ".env" && !file.path.starts_with(&p.dir);
            if of_all || files.iter().any(|f| f.has(store.var)) {
                continue;
            }
            let shown = p.shown(&file.path);
            match p.find(&file.path) {
                // `.env` can be a link to `.env.example`: one file, one change.
                Found::File { real, .. }
                    if plan.changes.iter().any(|c| same_place(&c.path, &real)) => {}
                Found::File { real, text } => {
                    plan_note(plan, &shown, store.var);
                    plan.changes.push(Change {
                        path: real,
                        after: lines.put(&text),
                        before: Some(text),
                    });
                }
                Found::Missing => {}
                Found::Not(why) => plan.left_alone.push((
                    shown,
                    format!("{why}: put {} in it yourself", lines.new.trim_end()),
                )),
            }
        }
    }
}

/// The template's lines for a store's variable, and what stands before them.
struct EnvLines {
    head: String,
    new: String,
}

/// They are what `.env.example` has more with the store than without.
fn example_lines(with: &[scaffold::File], without: &[scaffold::File]) -> EnvLines {
    let lines = |files| -> Vec<&str> {
        text_of(files, ".env.example")
            .split_inclusive('\n')
            .collect()
    };
    let (with, without) = (lines(with), lines(without));
    let head = with
        .iter()
        .zip(&without)
        .take_while(|(a, b)| a == b)
        .count();
    let new = with.len() - without.len();
    EnvLines {
        head: with[..head].concat(),
        new: with[head..head + new].concat(),
    }
}

impl EnvLines {
    /// `text` with the lines where the template has them (below the head of
    /// the file, the database's address before redis's), else at the end.
    fn put(&self, text: &str) -> String {
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let (head, new) = (self.head.replace('\n', nl), self.new.replace('\n', nl));
        let database = dotenv::parse(text)
            .0
            .into_iter()
            .find(|v| v.key == "DATABASE_URL" && !v.value.contains('\n'));
        let at = match database {
            Some(v) => text
                .split_inclusive('\n')
                .take(v.line as usize)
                .map(str::len)
                .sum(),
            None if text.starts_with(&head) => head.len(),
            None => text.len(),
        };
        let (before, after) = text.split_at(at);
        let gap = if before.is_empty() || before.ends_with('\n') {
            ""
        } else {
            nl
        };
        format!("{before}{gap}{new}{after}")
    }
}

fn run(args: &Args) -> Result<Report, Failure> {
    if args.words.is_empty() {
        return Ok(stores());
    }
    let store = store(&args.words)?;
    let package = Package::here()?;
    let plan = plan(&package, store)?;
    let dry_run = args.has("dry-run");
    if !dry_run && !plan.changes.is_empty() {
        let written = together::write(&plan.changes)?;
        if let Err(why) = cargo_sees(&package, store) {
            return Err(written.undo(Failure::new(
                Code::MANIFEST_SHAPE,
                format!(
                    "with {} added, cargo does not read the project as it should: {why}",
                    store.krate
                ),
                format!(
                    "add {} to Cargo.toml by hand, then run giong add {} again",
                    store.krate,
                    store.name()
                ),
            )));
        }
    }
    Ok(report(&package, store, &plan, dry_run))
}

/// Whether cargo, asked again, says that the package depends on the store's
/// crate.
fn cargo_sees(p: &Package, store: Store) -> Result<(), String> {
    let project = Project::at(&p.dir).map_err(|f| f.what)?;
    let after = Package::of(&project, &p.dir).map_err(|f| f.what)?;
    match after.dependency(store.krate) {
        Some(_) => Ok(()),
        None => Err(format!("it does not name {}", store.krate)),
    }
}

/// `giong add` without a word.
fn stores() -> Report {
    let mut r = Report::new("add");
    r.data("stores", json!(STORES.map(|s| s.name()).to_vec()));
    r.line("giong add puts a store into the project of this directory:");
    r.line("");
    for s in STORES {
        r.line(format!("  giong add {:<10}{}", s.name(), s.what));
    }
    r.line("");
    r.line("It prints the lines for your own code; --dry-run shows everything and writes nothing.");
    r.line("Any other crate: cargo add <crate>.");
    r
}

fn report(p: &Package, store: Store, plan: &Plan, dry_run: bool) -> Report {
    let mut r = Report::new("add");
    let nothing = plan.changes.is_empty();
    let there = nothing && plan.left_alone.is_empty();
    let files = |list: &[(String, String)], key: &str| -> Value {
        let one = |(file, what): &(String, String)| {
            let mut m = Map::new();
            m.insert("file", json!(file));
            m.insert(key, json!(what));
            Value::Object(m)
        };
        Value::Array(list.iter().map(one).collect())
    };
    let snippets: Vec<Value> = plan.snippets.iter().map(|s| snippet_json(p, s)).collect();
    let steps = if nothing && plan.snippets.is_empty() {
        Vec::new()
    } else {
        next(p, store, plan)
    };
    r.data("store", json!(store.name()));
    r.data("crate", json!(store.krate));
    r.data("package", json!(p.name));
    r.data("dry_run", json!(dry_run));
    r.data("already_there", json!(there));
    r.data("changed", files(&plan.changed, "added"));
    r.data("created", json!(plan.created));
    r.data("left_alone", files(&plan.left_alone, "why"));
    r.data("snippets", Value::Array(snippets));
    r.data("next", json!(steps));

    r.line(match (nothing, dry_run) {
        (true, _) if plan.in_use => format!(
            "{} is already there: {} has the crate and the variable, and its code uses it.",
            store.title, p.name
        ),
        (true, _) => format!(
            "{} is already there: nothing was changed in {}.",
            store.title, p.name
        ),
        (false, true) => format!("giong add would put {} into {}:", store.title, p.name),
        (false, false) => format!("Added {} to {}:", store.title, p.name),
    });
    if !(nothing && plan.left_alone.is_empty()) {
        r.line("");
    }
    let (change, create) = if dry_run {
        ("change", "create")
    } else {
        ("changed", "created")
    };
    for (file, what) in &plan.changed {
        r.line(format!("  {change:<10}  {file}  (+ {what})"));
    }
    for file in &plan.created {
        r.line(format!("  {create:<10}  {file}"));
    }
    for (file, why) in &plan.left_alone {
        r.line(format!("  left alone  {file}  ({why})"));
    }
    for note in &plan.notes {
        r.line("");
        r.line(note.as_str());
    }
    if !plan.snippets.is_empty() {
        r.line("");
        r.line(if nothing {
            "These lines connect it, if they are not in your code yet:"
        } else {
            "Your code is not edited. These lines connect it:"
        });
        if plan.snippets.iter().any(|s| !matches!(s.at, At::Words(_))) {
            r.line("(The numbers are those of the files as they are now: start with the last of a file.)");
        }
        let mut file = "";
        for s in &plan.snippets {
            if s.file != file {
                file = &s.file;
                r.line("");
                r.line(p.shown(&p.dir.join(file)));
            }
            r.line(format!("  {}", place(s)));
            for l in s.text.lines() {
                r.line(if l.is_empty() {
                    String::new()
                } else {
                    format!("    {l}")
                });
            }
        }
    }
    if !steps.is_empty() {
        r.line("");
        r.line("Then:");
        for step in &steps {
            r.line(format!("  {step}"));
        }
    }
    if !nothing {
        if let Some(f) = other_version(p) {
            r.push(f);
        }
    }
    r
}

/// Where a snippet goes, for people.
fn place(s: &Snippet) -> String {
    match s.at {
        At::After(n) => format!("after line {n}: {}", s.line),
        At::Before(n) => format!("before line {n}: {}", s.line),
        At::Replace(n) => format!("in place of line {n}: {}", s.line),
        At::Words(words) => format!("{words}:"),
    }
}

fn snippet_json(p: &Package, s: &Snippet) -> Value {
    let mut m = Map::new();
    m.insert("file", json!(p.shown(&p.dir.join(&s.file))));
    let (key, value) = match s.at {
        At::After(_) => ("after", s.line.as_str()),
        At::Before(_) => ("before", s.line.as_str()),
        At::Replace(_) => ("replace", s.line.as_str()),
        At::Words(words) => ("where", words),
    };
    if let At::After(n) | At::Before(n) | At::Replace(n) = s.at {
        m.insert("line", json!(n));
    }
    m.insert(key, json!(value));
    m.insert("text", json!(s.text));
    Value::Object(m)
}

/// The commands that come next.
fn next(p: &Package, store: Store, plan: &Plan) -> Vec<String> {
    let offer = ai::Offer::here();
    let mut steps = Vec::new();
    let cwd = std::env::current_dir().unwrap_or_default();
    if find_manifest_dir(&cwd).is_some_and(|d| !same_place(&d, &p.dir)) {
        steps.push(format!("cd {}", p.shown(&p.dir)));
    }
    if offer.db {
        steps.push("giong db up".into());
        if store.sql() && plan.by_hand {
            steps.push("giong db migrate".into());
        }
    }
    steps.push(
        if offer.dev_background {
            "giong dev --background"
        } else {
            "cargo run"
        }
        .into(),
    );
    steps
}

/// The files written are those of this command's version of giong.
fn other_version(p: &Package) -> Option<Finding> {
    let own = normal_deps(&p.metadata)
        .find(|d| d["name"] == "giong")
        .or_else(|| {
            normal_deps(&p.metadata).find(|d| d["name"].as_str().is_some_and(is_giong_crate))
        });
    let theirs = ai::major_minor(own?["req"].as_str()?)?;
    if Some(theirs) == ai::major_minor(GIONG_VERSION) {
        return None;
    }
    Some(
        Finding::new(
            Code::VERSION_MISMATCH,
            Severity::Warning,
            format!(
                "the project uses giong {}.{}, this command comes with {GIONG_VERSION}",
                theirs.0, theirs.1
            ),
        )
        .detail(format!(
            "The crate has the project's version, and the files and lines are those of giong \
             {GIONG_VERSION}: they may use what the project's version does not have."
        ))
        .fix(format!(
            "giong upgrade moves the project to giong {GIONG_VERSION}; or install the matching \
             command: cargo install giong-cli --version ~{}.{}",
            theirs.0, theirs.1
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(dbs: &[Db]) -> Vec<scaffold::File> {
        let mut o = Options::new("user-api", Template::Web);
        o.dbs = dbs.to_vec();
        scaffold::render(&o).unwrap()
    }

    /// What `giong new --giong-path` writes on Windows is found there.
    #[test]
    fn a_canonical_windows_path_has_one_kind_of_slash() {
        assert_eq!(
            on_disk(r"\\?\D:\src\Giong/giong-redis"),
            r"\\?\D:\src\Giong\giong-redis"
        );
        for path in ["../giong/giong-web", r"D:\src/giong-web", "/src/giong"] {
            assert_eq!(on_disk(path), path);
        }
    }

    /// `giong add` leaves `.env.example` as `giong new` writes it for the two
    /// stores together, whichever was there first.
    #[test]
    fn the_example_file_becomes_the_templates() {
        for (have, add) in [
            (vec![], Db::Postgres),
            (vec![], Db::Mysql),
            (vec![], Db::Redis),
            (vec![Db::Sqlite], Db::Redis),
            (vec![Db::Postgres], Db::Redis),
            (vec![Db::Redis], Db::Mysql),
        ] {
            let lines = example_lines(&template(&[add]), &template(&[]));
            let mut both = have.clone();
            both.push(add);
            crate::order::sort(&mut both);
            let before = template(&have);
            let after = lines.put(text_of(&before, ".env.example"));
            assert_eq!(
                after,
                text_of(&template(&both), ".env.example"),
                "{have:?} + {add:?}"
            );
        }
        // A file of the person's own gets the line at its end, in its own
        // line ends.
        let lines = example_lines(&template(&[Db::Redis]), &template(&[]));
        assert_eq!(
            lines.put("LISTEN=1\r\nA=2"),
            "LISTEN=1\r\nA=2\r\nREDIS_URL=redis://127.0.0.1:6379\r\n"
        );
        assert_eq!(lines.put(""), "REDIS_URL=redis://127.0.0.1:6379\n");
    }

    /// The crate is added with nothing but where it comes from: right only
    /// while the template asks for no features of it either.
    #[test]
    fn the_template_takes_the_crates_as_add_does() {
        let table = ["dependencies"];
        for s in STORES {
            let files = template(&[s.db]);
            let manifest = text_of(&files, "Cargo.toml");
            let giong = Dependency::read(manifest, &table, "giong").unwrap();
            assert_eq!(
                Dependency::read(manifest, &table, s.krate),
                giong.sibling("giong", s.krate)
            );
        }
    }

    #[test]
    fn words_name_a_store_or_say_what_to_run() {
        let ask = |line: &str| {
            let words: Vec<String> = line.split_whitespace().map(String::from).collect();
            store(&words)
        };
        for (word, db) in [
            ("postgres", Db::Postgres),
            ("postgresql", Db::Postgres),
            ("PG", Db::Postgres),
            ("mysql", Db::Mysql),
            ("mariadb", Db::Mysql),
            ("redis", Db::Redis),
            ("valkey", Db::Redis),
        ] {
            assert_eq!(ask(word).unwrap().db, db, "{word}");
        }
        for (words, fix) in [
            ("sqlite", "giong new <name> starts a project on SQLite"),
            ("serde", "cargo add serde adds a crate"),
            ("postgress", "did you mean giong add postgres?"),
            ("giong-mysql", "giong add mysql"),
            ("giong-web", "cargo add giong-web"),
            ("$(x)", "cargo add <crate>"),
            ("postgres,redis", "giong add postgres, then giong add redis"),
            ("pg redis", "giong add postgres, then giong add redis"),
        ] {
            let f = ask(words).unwrap_err();
            assert_eq!(f.code, Code::USAGE);
            assert!(f.fix.contains(fix), "{words}: {}", f.fix);
        }
    }

    /// Only what is a path of the crate itself: a command in a comment,
    /// another crate's name and a module's stay. Nor is a second version, kept
    /// beside the crate under another name, the one that is meant.
    #[test]
    fn code_calls_a_crate_as_cargo_toml_names_it() {
        let named = |dependencies: Value, code: &str| {
            let p = Package {
                root: PathBuf::new(),
                dir: PathBuf::new(),
                name: "svc".into(),
                library: None,
                metadata: json!({ "dependencies": dependencies }),
            };
            p.named_here(code)
        };
        let web = json!({"name": "giong-web", "rename": "my-web"});
        let (own, other) = (
            json!({"name": "giong"}),
            json!({"name": "giong", "rename": "rt"}),
        );
        let code = "use giong_web::Req;\n// giong db, my_giong::x\n(giong::a(), giong::b)";
        assert_eq!(
            named(json!([web, other]), code),
            "use my_web::Req;\n// giong db, my_giong::x\n(rt::a(), rt::b)"
        );
        assert_eq!(named(json!([other, own]), code), code);
        // Crates called as a module of the standard library, of giong and of
        // the project is.
        let (time, users) = (
            json!({"name": "time", "rename": "time_crate"}),
            json!({"name": "users", "rename": "accounts"}),
        );
        assert_eq!(
            named(
                json!([time, users, other]),
                "use std::time::Duration;\ngiong::time::sleep(x::giong::y);\nusers::routes()"
            ),
            "use std::time::Duration;\nrt::time::sleep(x::giong::y);\nusers::routes()"
        );
    }

    #[test]
    fn a_crate_is_used_by_a_path_or_an_import() {
        for line in [
            "    pub redis: redis::Pool,",
            "fn a(p: &::redis::Pool) {}",
            "pub use redis::Pool;",
            "use redis;",
            "use ::redis as kv;",
            "extern crate redis as kv;",
        ] {
            assert!(uses(line, "redis"), "{line}");
        }
        for line in [
            "    pub redis: String,",
            "    let url = \"redis://127.0.0.1\";",
            "    let n = redis as u64 + redis;",
            "    crate::redis::get();",
            "use my_redis::Pool;",
            "use redis_demo::run;",
        ] {
            assert!(!uses(line, "redis"), "{line}");
        }
    }

    #[test]
    fn an_address_says_its_kind() {
        for (value, want) in [
            ("sqlite:data/app.db", Some("sqlite")),
            ("sqlite://x.db", Some("sqlite")),
            ("mysql://root@h/db", Some("mysql")),
            ("mongodb://h", Some("mongodb")),
            ("", None),
            ("localhost:5432", None),
            ("C:\\data\\app.db", None),
            ("${ADDRESS}", None),
        ] {
            assert_eq!(scheme(value), want, "{value}");
        }
    }
}
