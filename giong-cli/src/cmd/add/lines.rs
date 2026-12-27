//! The lines `giong add` prints for the person to put into their own code:
//! what they are, and where each goes, found in the files as they are now.
//!
//! In a web service as `giong new` writes it, every line has an exact place.
//! Where the code is laid out in another way, a line says its place in words.

use crate::scaffold::Db;

/// Where a snippet goes in its file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum At {
    /// After the line with this number (from 1).
    After(u32),
    Before(u32),
    /// In place of the line.
    Replace(u32),
    /// In words, when the file has no such line.
    Words(&'static str),
}

/// Lines of code and the place in the project's own code they go to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snippet {
    /// Relative to the package, with `/`.
    pub file: String,
    pub at: At,
    /// The line `at` names, without its indentation.
    pub line: String,
    /// The code with its indentation, without a last newline.
    pub text: String,
}

/// What the lines are made for.
pub struct Wanted<'a> {
    pub db: Db,
    /// The project's Rust files under `src/` and `tests/`: the path relative
    /// to the package, with `/`, and the text.
    pub files: &'a [(String, String)],
    /// The library's name in code (`user_api`), when the package has one.
    pub library: Option<&'a str>,
    /// `src/migrations.rs` is there, with a build.rs that embeds the files.
    pub migrations: bool,
    /// The example, `src/users.rs` or `src/counters.rs`, is there.
    pub example: bool,
    /// The project is a web service as `giong new` lays it out.
    pub web: bool,
}

/// The names a store has in the code.
struct Names {
    /// The field of `State` and `Settings`, and the variable.
    field: &'static str,
    krate: &'static str,
    /// The example's module and where its routes are mounted.
    module: &'static str,
    /// Connections per worker, as the template has them.
    pool: u32,
}

fn names(db: Db) -> Names {
    match db {
        Db::Redis => Names {
            field: "redis",
            krate: "giong_redis",
            module: "counters",
            pool: 1,
        },
        Db::Mysql => Names {
            field: "db",
            krate: "giong_mysql",
            module: "users",
            pool: 2,
        },
        Db::Postgres | Db::Sqlite => Names {
            field: "db",
            krate: "giong_postgres",
            module: "users",
            pool: 2,
        },
    }
}

/// The lines for the project's code, in the order a person puts them in.
pub fn lines(w: &Wanted) -> Vec<Snippet> {
    let mut out = Vec::new();
    let main = main_file(w);
    let home = if w.library.is_some() {
        "src/lib.rs"
    } else {
        main
    };
    modules(w, home, &mut out);
    let n = names(w.db);
    if w.web {
        let lib = text_of(w, "src/lib.rs");
        let field = format!("    pub {}: {}::Pool,", n.field, n.krate);
        out.push(at_line(
            "src/lib.rs",
            find(lib, |l| l == "pub struct State {"),
            "in the state the handlers of a worker share",
            field,
        ));
        if w.example {
            let health = find(lib, |l| l.trim() == ".get(\"/health\", health)");
            let indent = health.map_or("", |(_, l)| indent(l));
            let route = format!("{indent}.nest(\"/{0}\", {0}::routes())", n.module);
            out.push(at_line(
                "src/lib.rs",
                health,
                "with the other routes of the router",
                route,
            ));
        }
        web_main(w, main, &n, &mut out);
        for (file, text) in w.files {
            if file != main {
                let pool = format!("{0}::Pool::new({0}::Config::new(), 1)", n.krate);
                states(file, text, n.field, &pool, &mut out);
            }
        }
    } else {
        connect(w, main, &n, &mut out);
        out.push(Snippet {
            file: main.to_string(),
            at: At::Words(
                "in the closure of .run(..), outside its async block (each worker has a pool of \
                 its own)",
            ),
            line: String::new(),
            text: format!(
                "let pool = {}::Pool::new({}.clone(), {});",
                n.krate, n.field, n.pool
            ),
        });
    }
    out
}

/// The file with the service's `main`.
fn main_file<'a>(w: &Wanted<'a>) -> &'a str {
    let named = |name: &str| w.files.iter().find(|(f, _)| f == name);
    named("src/main.rs")
        .or_else(|| w.files.iter().find(|(f, _)| f.starts_with("src/bin/")))
        .map_or("src/main.rs", |(f, _)| f.as_str())
}

fn text_of<'a>(w: &Wanted<'a>, file: &str) -> &'a str {
    w.files
        .iter()
        .find(|(f, _)| f == file)
        .map_or("", |(_, t)| t.as_str())
}

/// The first line that `is` says yes to, with its number.
fn find(text: &str, is: impl Fn(&str) -> bool) -> Option<(u32, &str)> {
    (1..).zip(text.lines()).find(|(_, l)| is(l.trim_end()))
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// `text` after the line, or where the words say.
fn at_line(file: &str, line: Option<(u32, &str)>, words: &'static str, text: String) -> Snippet {
    let (at, line) = match line {
        Some((n, l)) => (At::After(n), l.trim().to_string()),
        None => (At::Words(words), String::new()),
    };
    Snippet {
        file: file.to_string(),
        at,
        line,
        text,
    }
}

/// The `mod` lines, each at its place in the first run of them, which rustfmt
/// keeps sorted; else after the file's `use` lines or its head.
fn modules(w: &Wanted, file: &str, out: &mut Vec<Snippet>) {
    let n = names(w.db);
    let mut wanted: Vec<(&str, String)> = Vec::new();
    if w.migrations {
        let public = if w.library.is_some() { "pub " } else { "" };
        wanted.push(("migrations", format!("{public}mod migrations;")));
    }
    if w.example {
        wanted.push((n.module, format!("mod {};", n.module)));
    }
    let text = text_of(w, file);
    let there: Vec<(u32, &str, &str)> = (1..)
        .zip(text.lines())
        .skip_while(|(_, l)| module(l).is_none())
        .map_while(|(i, l)| module(l).map(|m| (i, m, l)))
        .collect();
    if there.is_empty() {
        if wanted.is_empty() {
            return;
        }
        let all: Vec<String> = wanted.into_iter().map(|(_, l)| l).collect();
        let (at, line) = match head_end(text) {
            Some((n, l)) => (At::After(n), l.trim().to_string()),
            None => (At::Words("at the top"), String::new()),
        };
        let gap = if at == At::Words("at the top") {
            ""
        } else {
            "\n"
        };
        out.push(Snippet {
            file: file.to_string(),
            at,
            line,
            text: format!("{gap}{}", all.join("\n")),
        });
        return;
    }
    for (name, code) in wanted {
        let before = there.iter().rfind(|(_, m, _)| *m < name);
        let (at, line) = match before {
            Some((i, _, l)) => (At::After(*i), *l),
            None => {
                // Above what belongs to the first one: `#[cfg(test)]` over a
                // new line would take it out of the service.
                let above =
                    |l: &str| l.starts_with("#[") || (l.starts_with("//") && !l.starts_with("//!"));
                let mut first = (there[0].0, there[0].2);
                let lines: Vec<(u32, &str)> = (1..first.0).zip(text.lines()).collect();
                for (n, l) in lines.into_iter().rev().take_while(|(_, l)| above(l)) {
                    first = (n, l);
                }
                (At::Before(first.0), first.1)
            }
        };
        // Two new ones at one place are one snippet.
        match out.last_mut() {
            Some(s) if s.file == file && s.at == at => {
                s.text.push('\n');
                s.text.push_str(&code);
            }
            _ => out.push(Snippet {
                file: file.to_string(),
                at,
                line: line.trim().to_string(),
                text: code,
            }),
        }
    }
}

/// The name in `mod x;` or `pub mod x;`.
fn module(line: &str) -> Option<&str> {
    let line = line.trim_end();
    let line = line.strip_prefix("pub ").unwrap_or(line);
    let name = line.strip_prefix("mod ")?.strip_suffix(';')?;
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        .then_some(name)
}

/// The end of what stands before a file's items: its last `use`, else its
/// first lines of `//!` and `#![..]`.
fn head_end(text: &str) -> Option<(u32, &str)> {
    let mut end = None;
    let mut open = false;
    let mut uses = false;
    for (n, l) in (1..).zip(text.lines()) {
        let starts = l.starts_with("use ") || l.starts_with("pub use ");
        if open || starts {
            uses = true;
            open = !l.trim_end().ends_with(';');
            if !open {
                end = Some((n, l));
            }
        } else if !uses && (l.starts_with("//!") || l.starts_with("#![")) {
            end = Some((n, l));
        } else if !(l.trim().is_empty() || l.starts_with("//") || l.starts_with("#[")) {
            break;
        }
    }
    end
}

/// `main.rs` of a web service: the setting, the connection and the pool.
fn web_main(w: &Wanted, main: &str, n: &Names, out: &mut Vec<Snippet>) {
    let text = text_of(w, main);
    let settings = find(text, |l| l == "struct Settings {");
    let read = find(text, |l| l == "fn settings() -> Result<Settings, String> {");
    let made = find(text, |l| l == "    Ok(Settings {");
    let var = find(text, |l| l == "fn var(name: &str) -> Option<String> {");
    let (Some(_), Some(_), Some(_), Some(_)) = (settings, read, made, var) else {
        connect(w, main, n, out);
        let pool = format!("{}::Pool::new({}.clone(), {})", n.krate, n.field, n.pool);
        out.push(Snippet {
            file: main.to_string(),
            at: At::Words("where each worker makes its State (a pool belongs to one worker)"),
            line: String::new(),
            text: format!("{}: {pool},", n.field),
        });
        return;
    };
    let field = format!("    {}: {}::Config,", n.field, n.krate);
    out.push(at_line(main, settings, "", field));
    out.push(at_line(main, read, "", from_variables(w, n)));
    out.push(at_line(main, made, "", format!("        {},", n.field)));
    let pool = format!(
        "{}::Pool::new(settings.{}.clone(), {})",
        n.krate, n.field, n.pool
    );
    let before = out.len();
    states(main, text, n.field, &pool, out);
    if out.len() == before {
        out.push(Snippet {
            file: main.to_string(),
            at: At::Words("where each worker makes its State (a pool belongs to one worker)"),
            line: String::new(),
            text: format!("{}: {pool},", n.field),
        });
    }
}

/// The lines that read the address with the template's `var` and bring the
/// tables up to date, in a function that gives `Result<_, String>`.
fn from_variables(w: &Wanted, n: &Names) -> String {
    if w.db == Db::Redis {
        return [
            r#"    let redis_url = var("REDIS_URL").unwrap_or_else(|| "redis://127.0.0.1:6379".into());"#,
            r#"    let redis = giong_redis::Config::from_url(&redis_url).map_err(|e| format!("REDIS_URL: {e}"))?;"#,
        ]
        .join("\n");
    }
    let mut code = format!(
        "    let url = var(\"DATABASE_URL\").ok_or(\"DATABASE_URL is not set\")?;\n    let db = \
         {}::Config::from_url(&url).map_err(|e| format!(\"DATABASE_URL: {{e}}\"))?;",
        n.krate
    );
    if w.migrations {
        code.push_str(&format!("\n    giong::block_on({})?;", apply(w)));
    }
    code
}

/// The call that applies the embedded migrations.
fn apply(w: &Wanted) -> String {
    let path = w.library.map(|l| format!("{l}::")).unwrap_or_default();
    format!("{path}migrations::apply(&db)")
}

/// The connection of a service that has no `settings()`: at the start of the
/// `run` of the worker and grpc templates, else in words, with nothing but the
/// standard library around it.
fn connect(w: &Wanted, main: &str, n: &Names, out: &mut Vec<Snippet>) {
    let text = text_of(w, main);
    let run = find(text, |l| l == "fn run() -> Result<(), String> {");
    let var = find(text, |l| l == "fn var(name: &str) -> Option<String> {");
    if run.is_some() && var.is_some() {
        out.push(at_line(main, run, "", from_variables(w, n)));
        return;
    }
    let var = if w.db == Db::Redis {
        "REDIS_URL"
    } else {
        "DATABASE_URL"
    };
    let mut code = format!(
        "let url = std::env::var(\"{var}\").expect(\"{var}\");\nlet {} = \
         {}::Config::from_url(&url).expect(\"{var}\");",
        n.field, n.krate
    );
    if w.migrations {
        code.push_str(&format!(
            "\ngiong::block_on({}).expect(\"migrations\");",
            apply(w)
        ));
    }
    out.push(Snippet {
        file: main.to_string(),
        at: At::Words("in main, before the runtime starts"),
        line: String::new(),
        text: code,
    });
}

/// The field in every `State { .. }` a file makes.
fn states(file: &str, text: &str, field: &str, value: &str, out: &mut Vec<Snippet>) {
    for (n, line) in (1..).zip(text.lines()) {
        let Some((before, after)) = literal(line) else {
            continue;
        };
        let lead = indent(line);
        let new = format!("{lead}    {field}: {value},");
        if after.trim().is_empty() {
            out.push(at_line(file, Some((n, line)), "", new));
            continue;
        }
        let Some((fields, rest)) = one_line(after) else {
            continue;
        };
        let mut code = format!("{before}State {{\n{new}\n");
        for f in fields {
            // Rust takes no comma after `..rest`.
            let comma = if f.starts_with("..") { "" } else { "," };
            code.push_str(&format!("{lead}    {f}{comma}\n"));
        }
        code.push_str(&format!("{lead}}}{rest}"));
        out.push(Snippet {
            file: file.to_string(),
            at: At::Replace(n),
            line: line.trim().to_string(),
            text: code,
        });
    }
}

/// A line that begins a `State { .. }` value: what stands before the name and
/// after the brace. Not the struct itself, an `impl`, a function's result or a
/// pattern.
fn literal(line: &str) -> Option<(&str, &str)> {
    let start = line.trim_start();
    if start.starts_with("//") {
        return None;
    }
    let at = line.find("State {")?;
    let (before, after) = (&line[..at], &line[at + "State {".len()..]);
    let last = before.trim_end();
    let value = last.is_empty()
        || last.ends_with(['=', '(', ',', '{', '|', ':', '&'])
        || last.ends_with("return");
    let part_of_a_name = before.ends_with(|c: char| c.is_alphanumeric() || c == '_');
    (value && !part_of_a_name).then_some((before, after))
}

/// The fields of a value that ends on its line, and what follows its brace.
fn one_line(after: &str) -> Option<(Vec<&str>, &str)> {
    let mut quote = false;
    let mut depth = 0;
    let mut start = 0;
    let mut fields = Vec::new();
    for (i, c) in after.char_indices() {
        match c {
            '"' => quote = !quote,
            _ if quote => {}
            '(' | '[' | '{' | '<' => depth += 1,
            '}' if depth == 0 => {
                fields.push(after[start..i].trim());
                fields.retain(|f| !f.is_empty());
                return Some((fields, &after[i + 1..]));
            }
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 0 => {
                fields.push(after[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// `text` with the snippets of `file` that have a line put in.
#[cfg(test)]
pub fn put(text: &str, snippets: &[Snippet], file: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let line = |s: &Snippet| match s.at {
        At::After(n) | At::Before(n) | At::Replace(n) => n as usize,
        At::Words(_) => 0,
    };
    let mut mine: Vec<&Snippet> = snippets
        .iter()
        .filter(|s| s.file == file && line(s) > 0)
        .collect();
    crate::order::sort_by_key(&mut mine, |s| line(s));
    for s in mine.into_iter().rev() {
        let n = line(s);
        assert_eq!(lines[n - 1].trim(), s.line);
        match s.at {
            At::After(_) => lines.insert(n, s.text.clone()),
            At::Before(_) => lines.insert(n - 1, s.text.clone()),
            _ => lines[n - 1] = s.text.clone(),
        }
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaffold::{render, Options, Template};

    fn files(template: Template, dbs: &[Db]) -> Vec<(String, String)> {
        let mut o = Options::new("svc", template);
        o.dbs = dbs.to_vec();
        render(&o)
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.text))
            .collect()
    }

    fn rust(files: &[(String, String)]) -> Vec<(String, String)> {
        files
            .iter()
            .filter(|(f, _)| f.ends_with(".rs") && f != "build.rs")
            .cloned()
            .collect()
    }

    fn wanted<'a>(db: Db, files: &'a [(String, String)], web: bool) -> Wanted<'a> {
        Wanted {
            db,
            files,
            library: Some("svc"),
            migrations: db != Db::Redis,
            example: web,
            web,
        }
    }

    /// In a project as `giong new` wrote it, no place is given in words, and
    /// lib.rs becomes the template's own for the store: the modules, the
    /// field and the route, at the places rustfmt keeps.
    #[test]
    fn a_new_web_service_gets_a_line_for_every_place() {
        for (have, add, module, route) in [
            (vec![], Db::Postgres, "mod users;", "/users"),
            (vec![], Db::Mysql, "mod users;", "/users"),
            (vec![], Db::Redis, "mod counters;", "/counters"),
            (vec![Db::Sqlite], Db::Redis, "mod counters;", "/counters"),
            (vec![Db::Redis], Db::Postgres, "mod users;", "/users"),
        ] {
            for tls in [false, true] {
                let mut o = Options::new("svc", Template::Web);
                o.dbs = have.clone();
                o.tls = tls;
                let all: Vec<(String, String)> = render(&o)
                    .unwrap()
                    .into_iter()
                    .map(|f| (f.path, f.text))
                    .collect();
                let own = rust(&all);
                let out = lines(&wanted(add, &own, true));
                assert!(
                    !out.iter().any(|s| matches!(s.at, At::Words(_))),
                    "{have:?} + {add:?}: {out:#?}"
                );
                let lib = put(text(&own, "src/lib.rs"), &out, "src/lib.rs");
                assert!(lib.contains(&format!("\n{module}\n")), "{lib}");
                assert!(lib.contains(&format!(".nest(\"{route}\", ")), "{lib}");
                let mods: Vec<&str> = lib.lines().filter_map(super::module).collect();
                let mut sorted = mods.clone();
                sorted.sort_unstable();
                assert_eq!(mods, sorted, "rustfmt sorts them");
                let files: Vec<&str> = out.iter().map(|s| s.file.as_str()).collect();
                for file in ["src/lib.rs", "src/main.rs", "tests/service.rs"] {
                    assert!(files.contains(&file), "{file}: {files:?}");
                }
            }
        }
    }

    fn text<'a>(files: &'a [(String, String)], name: &str) -> &'a str {
        &files.iter().find(|(f, _)| f == name).unwrap().1
    }

    /// The lines are the template's own where it has them, so a project made
    /// with `--db none` and `giong add` reads as one made with `--db`.
    #[test]
    fn the_lines_of_lib_rs_are_the_templates() {
        for db in [Db::Postgres, Db::Mysql, Db::Redis] {
            let plain = rust(&files(Template::Web, &[]));
            let whole = files(Template::Web, &[db]);
            let whole = text(&whole, "src/lib.rs");
            for s in lines(&wanted(db, &plain, true)) {
                if s.file == "src/lib.rs" {
                    for l in s.text.lines() {
                        assert!(whole.lines().any(|w| w == l), "{db:?}: {l}");
                    }
                }
            }
        }
    }

    /// The other templates get the connection at the start of `run`, and the
    /// pool in words; code laid out in another way gets words for both.
    #[test]
    fn other_projects_get_the_generic_lines() {
        for template in [Template::Grpc, Template::Worker] {
            let own = rust(&files(template, &[]));
            let out = lines(&wanted(Db::Postgres, &own, false));
            assert_eq!(out.len(), 3, "{out:#?}");
            assert_eq!(out[0].text.trim(), "pub mod migrations;");
            assert_eq!(out[1].line, "fn run() -> Result<(), String> {");
            assert!(out[1].text.contains("svc::migrations::apply(&db)"));
            assert!(matches!(out[2].at, At::Words(_)));
        }
        let own = [(
            "src/main.rs".to_string(),
            "//! A service.\n\nuse giong::net::{\n    TcpListener,\n};\n\nfn main() {}\n"
                .to_string(),
        )];
        let mut w = wanted(Db::Mysql, &own, false);
        w.library = None;
        let out = lines(&w);
        assert_eq!(out[0].at, At::After(5), "{out:#?}");
        assert_eq!(out[0].text, "\nmod migrations;");
        assert!(out[1].text.contains("std::env::var(\"DATABASE_URL\")"));
        assert!(out[1].text.contains("(migrations::apply(&db))"));
        // An attribute or a comment above the first module stays its own.
        let own = [(
            "src/main.rs".to_string(),
            "use giong::fs;\n\nfn main() {}\n\n// Slow.\n#[cfg(test)]\nmod tests;\n".to_string(),
        )];
        let mut w = wanted(Db::Mysql, &own, false);
        w.library = None;
        let out = lines(&w);
        assert_eq!(out[0].at, At::Before(5), "{out:#?}");
        assert_eq!(out[0].line, "// Slow.");
        // Redis has no migrations, and an empty file has no line to name.
        let own = [("src/main.rs".to_string(), String::new())];
        let mut w = wanted(Db::Redis, &own, false);
        w.library = None;
        let out = lines(&w);
        assert_eq!(out.len(), 2, "{out:#?}");
        assert!(out.iter().all(|s| matches!(s.at, At::Words(_))));
    }

    /// Only a value is a value: the struct, an impl, a result type and a
    /// longer name are not.
    #[test]
    fn a_state_that_is_made_is_told_from_one_that_is_named() {
        for line in [
            "pub struct State {",
            "impl State {",
            "impl Drop for State {",
            "fn state() -> State {",
            "    let AppState { db } = x;",
            "    AppState { db: 1 }",
            "    // State { greeting: 1 }",
        ] {
            let mut out = Vec::new();
            states("f", line, "db", "x()", &mut out);
            assert!(out.is_empty(), "{line}: {out:?}");
        }
        let made = |line: &str| {
            let mut out = Vec::new();
            states("f", line, "db", "x()", &mut out);
            assert_eq!(out.len(), 1, "{line}");
            out.remove(0)
        };
        let s = made("    let state = State { greeting: \"a, b}\", n: f(1, 2) };");
        assert_eq!(s.at, At::Replace(1));
        assert_eq!(
            s.text,
            "    let state = State {\n        db: x(),\n        greeting: \"a, b}\",\n        n: \
             f(1, 2),\n    };"
        );
        assert_eq!(made("    Some(State {").text, "        db: x(),");
        // No comma may follow the value the other fields come from.
        assert_eq!(
            made("    State { n: 1, ..base() }").text,
            "    State {\n        db: x(),\n        n: 1,\n        ..base()\n    }"
        );
        assert_eq!(
            made("    serve(svc::State {}).await").text,
            "    serve(svc::State {\n        db: x(),\n    }).await"
        );
    }
}
