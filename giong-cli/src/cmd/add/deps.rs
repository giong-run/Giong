//! The dependency `giong add` writes into a Cargo.toml: in the form the
//! project's own giong dependency has there (the same version, a path next to
//! it, or `workspace = true`), as one line in the table, with every other byte
//! of the file as it was.
//!
//! `cargo add` is not used: it has to find the crate in its copy of the
//! registry's index, which a machine that is offline may not have, it writes
//! a path dependency in another form than the project's (relative, and with a
//! version), and it does not write `[workspace.dependencies]`.

use std::ops::Range;

use crate::manifest::{content_end, inline_pairs, key_value, split_dotted, unquote};

/// The fields that say where a dependency comes from, and nothing of what the
/// project does with it (`features`, `optional`).
const SOURCE: [&str; 9] = [
    "workspace",
    "version",
    "path",
    "git",
    "branch",
    "tag",
    "rev",
    "registry",
    "registry-index",
];

/// How a dependency is written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Form {
    /// `giong = "1.6"`
    Bare,
    /// `giong = { version = "1.6" }`
    Inline,
    /// `giong.workspace = true`
    Dotted,
}

/// A dependency to write, or one that is there: its key and its fields, each
/// value as TOML.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Dependency {
    pub key: String,
    fields: Vec<(String, String)>,
    form: Form,
}

/// One `key = value` of a table, over as many lines as it takes.
struct Entry {
    /// The key at its dots, without quotes.
    key: Vec<String>,
    value: Range<usize>,
    /// The byte after its last line.
    end: usize,
}

/// One `[header]` with what is under it.
struct Table {
    /// The header at its dots, without quotes.
    name: Vec<String>,
    /// The byte after the header's line.
    body: usize,
    entries: Vec<Entry>,
}

/// How many more brackets a line opens than it closes.
fn depth(line: &str) -> i32 {
    let mut quote = None;
    let mut depth = 0;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            // An escape: the next character ends no string.
            (Some('"'), '\\') => drop(chars.next()),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '[' | '{') => depth += 1,
            (None, ']' | '}') => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// The tables of a Cargo.toml in the order written. The lines of an array or
/// a string that goes on over several lines are part of its entry, so none of
/// them is taken for a header.
fn tables(text: &str) -> Vec<Table> {
    let names = |s: &str| -> Vec<String> {
        split_dotted(s)
            .iter()
            .map(|p| unquote(p).to_string())
            .collect()
    };
    let line_end = |at: usize| text[at..].find('\n').map_or(text.len(), |n| at + n + 1);
    let mut out: Vec<Table> = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let mut end = line_end(at);
        let raw = &text[at..end];
        let line = &raw[..content_end(raw)];
        let lead = line.len() - line.trim_start().len();
        let body = line.trim();
        if body.starts_with('[') {
            // `[[bin]]` is a table of its own as well; no dependency is in one.
            let inner = body.trim_start_matches('[').trim_end_matches(']');
            out.push(Table {
                name: names(inner),
                body: end,
                entries: Vec::new(),
            });
        } else if let Some((key, value)) = key_value(body) {
            let start = at + lead + value.start;
            let mut stop = at + lead + value.end;
            let long = ["\"\"\"", "'''"]
                .into_iter()
                .find(|q| text[start..stop].starts_with(q));
            if let Some(quote) = long {
                let close = text[start + 3..].find(quote);
                stop = close.map_or(text.len(), |n| start + 3 + n + 3);
                end = line_end(stop);
            } else {
                let mut open = depth(&text[start..stop]);
                while open > 0 && end < text.len() {
                    let next = &text[end..line_end(end)];
                    let content = next[..content_end(next)].trim_end();
                    open += depth(content);
                    stop = end + content.len();
                    end += next.len();
                }
            }
            if let Some(table) = out.last_mut() {
                table.entries.push(Entry {
                    key: names(&key),
                    value: start..stop.max(start),
                    end,
                });
            }
        }
        at = end;
    }
    out
}

/// The fields of the dependency `key` in `table`, however it is written.
fn fields(text: &str, table: &[&str], key: &str) -> Option<Dependency> {
    let mut found: Option<Dependency> = None;
    let mut add = |form: Form, field: &str, value: &str| {
        let dep = found.get_or_insert_with(|| Dependency {
            key: key.to_string(),
            fields: Vec::new(),
            form,
        });
        dep.fields.push((field.to_string(), value.to_string()));
    };
    for t in tables(text) {
        let own = t.name.len() == table.len() + 1 && t.name.last().is_some_and(|n| n == key);
        if own && t.name[..table.len()] == *table {
            for e in &t.entries {
                add(Form::Inline, &e.key.join("."), &text[e.value.clone()]);
            }
        }
        if t.name != table {
            continue;
        }
        for e in t.entries.iter().filter(|e| e.key[0] == key) {
            let value = &text[e.value.clone()];
            if e.key.len() > 1 {
                add(Form::Dotted, &e.key[1..].join("."), value);
            } else if value.starts_with('{') {
                for (field, r) in inline_pairs(value).unwrap_or_default() {
                    add(Form::Inline, &field, &value[r]);
                }
            } else {
                add(Form::Bare, "version", value);
            }
        }
    }
    found
}

impl Dependency {
    /// The dependency `key` of `table` (`["dependencies"]`), as it is written.
    pub fn read(text: &str, table: &[&str], key: &str) -> Option<Dependency> {
        fields(text, table, key)
    }

    /// `krate = { workspace = true }`, in the form `like` has.
    pub fn of_workspace(krate: &str, like: &Dependency) -> Dependency {
        Dependency {
            key: krate.to_string(),
            fields: vec![("workspace".to_string(), "true".to_string())],
            form: match like.form {
                Form::Dotted => Form::Dotted,
                _ => Form::Inline,
            },
        }
    }

    /// With the features `needs` asks for, when the workspace's own line,
    /// `there`, does not have them all.
    pub fn with_features(
        mut self,
        needs: Option<Dependency>,
        there: Option<Dependency>,
    ) -> Dependency {
        let list = |d: &Option<Dependency>| -> Vec<String> {
            let raw = d.as_ref().and_then(|d| d.field("features"));
            let quoted = raw.unwrap_or("").split(['"', '\'']).skip(1).step_by(2);
            quoted.map(String::from).collect()
        };
        let there = list(&there);
        if list(&needs).iter().any(|f| !there.contains(f)) {
            let raw = needs.as_ref().and_then(|d| d.field("features"));
            let raw = raw.unwrap_or("[]").to_string();
            self.fields.push(("features".to_string(), raw));
        }
        self
    }

    /// Whether it stands as `workspace = true`.
    pub fn is_workspace(&self) -> bool {
        self.field("workspace") == Some("true")
    }

    /// A field's value, as TOML.
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(f, _)| f == name)
            .map(|(_, v)| v.as_str())
    }

    /// The path of a path dependency.
    pub fn path(&self) -> Option<String> {
        let raw = self.field("path")?;
        Some(if raw.starts_with('"') {
            unquote(raw).replace("\\\\", "\\")
        } else {
            unquote(raw).to_string()
        })
    }

    /// Another crate of giong from where this one, `own`, comes from: the same
    /// version or git commit, or the path next to it (giong's own crate is the
    /// root of a checkout, the others are folders in it). `None` when the path
    /// does not end in the crate's name, so where the checkout begins is not
    /// known.
    pub fn sibling(&self, own: &str, krate: &str) -> Option<Dependency> {
        let mut out = Vec::new();
        for (field, value) in &self.fields {
            if !SOURCE.contains(&field.as_str()) {
                continue;
            }
            let value = if field == "path" {
                let quote = value.chars().next()?;
                let dir = unquote(value).trim_end_matches(['/', '\\']);
                let checkout = if own == "giong" {
                    dir
                } else {
                    let dir = dir.strip_suffix(own)?;
                    let cut = dir.trim_end_matches(['/', '\\']);
                    match dir {
                        // Next to this package: `path = "giong-web"`.
                        "" => ".",
                        _ if cut.len() == dir.len() => return None,
                        _ => cut,
                    }
                };
                if krate == "giong" {
                    format!("{quote}{checkout}{quote}")
                } else {
                    format!("{quote}{checkout}/{krate}{quote}")
                }
            } else {
                value.clone()
            };
            out.push((field.clone(), value));
        }
        (!out.is_empty()).then(|| Dependency {
            key: krate.to_string(),
            fields: out,
            form: self.form,
        })
    }

    /// The dependency as a line of its table.
    fn line(&self) -> String {
        let key = &self.key;
        match (self.form, self.fields.as_slice()) {
            (Form::Bare, [(_, v)]) => format!("{key} = {v}"),
            (Form::Dotted, [(f, v)]) => format!("{key}.{f} = {v}"),
            (_, all) => {
                let all: Vec<String> = all.iter().map(|(f, v)| format!("{f} = {v}")).collect();
                format!("{key} = {{ {} }}", all.join(", "))
            }
        }
    }

    /// `text` with the dependency in `table`, beside the ones that are there:
    /// at its place in a table sorted by name, else after giong's own crates.
    /// It goes after a dependency, never before one, whose comment stands
    /// above it.
    pub fn write_into(&self, text: &str, table: &[&str]) -> String {
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let all = tables(text);
        let Some(t) = all.iter().find(|t| t.name == table) else {
            return self.as_table(text, table, &all, nl);
        };
        let key = |e: &Entry| e.key[0].clone();
        let keys: Vec<String> = t.entries.iter().map(key).collect();
        let sorted = keys.windows(2).all(|w| w[0] <= w[1]);
        let after = if sorted {
            keys.iter().rposition(|k| *k <= self.key)
        } else if self.key.starts_with("giong") {
            keys.iter()
                .rposition(|k| k.starts_with("giong"))
                .or(keys.len().checked_sub(1))
        } else {
            keys.len().checked_sub(1)
        };
        let at = after.map_or(t.body, |i| t.entries[i].end);
        insert(text, at, &format!("{}{nl}", self.line()), nl)
    }

    /// `text` with a table of its own for the dependency, when the project
    /// writes `[dependencies.giong]` and has no `[dependencies]`: after the
    /// last table of that kind.
    fn as_table(&self, text: &str, table: &[&str], all: &[Table], nl: &str) -> String {
        let last = all
            .iter()
            .rfind(|t| t.name.len() > table.len() && t.name[..table.len()] == *table);
        let at = last.map_or(text.len(), |t| t.entries.last().map_or(t.body, |e| e.end));
        let mut lines = format!("{nl}[{}.{}]{nl}", table.join("."), self.key);
        for (f, v) in &self.fields {
            lines.push_str(&format!("{f} = {v}{nl}"));
        }
        insert(text, at, &lines, nl)
    }
}

/// `text` with `lines` at the byte `at`, the start of a line or the end.
fn insert(text: &str, at: usize, lines: &str, nl: &str) -> String {
    let (before, after) = text.split_at(at);
    let gap = if before.is_empty() || before.ends_with('\n') {
        ""
    } else {
        nl
    };
    format!("{before}{gap}{lines}{after}")
}

/// A value of `[package]` (`build`, `name`), without its quotes.
pub fn package_value(text: &str, key: &str) -> Option<String> {
    tables(text)
        .iter()
        .filter(|t| t.name == ["package"])
        .flat_map(|t| &t.entries)
        .find(|e| e.key == [key])
        .map(|e| unquote(&text[e.value.clone()]).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with giong-postgres added the way giong stands there.
    fn add(text: &str, own: &str) -> String {
        let table = ["dependencies"];
        let like = Dependency::read(text, &table, own).unwrap();
        let new = like.sibling(own, "giong-postgres").unwrap();
        new.write_into(text, &table)
    }

    /// The same form, version and quotes, after giong's other crates; every
    /// other byte stays.
    #[test]
    fn the_new_line_has_the_form_of_giongs() {
        for (own, line) in [
            ("giong = \"1.6\"", "giong-postgres = \"1.6\""),
            ("giong = '=1.6.2' # why", "giong-postgres = '=1.6.2'"),
            (
                "giong = { version = \"1.6\" }",
                "giong-postgres = { version = \"1.6\" }",
            ),
            (
                "giong = { version = \"1.6\", features = [\"a\", \"b\"], optional = true }",
                "giong-postgres = { version = \"1.6\" }",
            ),
            (
                "giong = { path = '/src/giong/' }",
                "giong-postgres = { path = '/src/giong/giong-postgres' }",
            ),
            (
                "giong = { path = 'C:\\src\\giong' }",
                "giong-postgres = { path = 'C:\\src\\giong/giong-postgres' }",
            ),
            (
                "giong = { path = \"../giong\", version = \"1.6\" }",
                "giong-postgres = { path = \"../giong/giong-postgres\", version = \"1.6\" }",
            ),
            (
                "giong = { git = \"https://example.com/g\", rev = \"abc\" }",
                "giong-postgres = { git = \"https://example.com/g\", rev = \"abc\" }",
            ),
            (
                "giong = { workspace = true }",
                "giong-postgres = { workspace = true }",
            ),
            ("giong.workspace = true", "giong-postgres.workspace = true"),
            (
                "giong.version = \"1.6\"",
                "giong-postgres.version = \"1.6\"",
            ),
        ] {
            let before =
                format!("[package]\nname = \"x\"\n\n[dependencies]\n# The runtime.\n{own}\n");
            let after = "# JSON.\nserde = { version = \"1\", features = [\n    \"derive\", # [here]\n] }\n\n\
                         [dev-dependencies]\ngiong-http = \"1\"\n";
            let text = add(&format!("{before}{after}"), "giong");
            assert_eq!(text, format!("{before}{line}\n{after}"), "{own}");
            assert!(crate::manifest::scan(&text)
                .iter()
                .any(|d| d.crate_name == "giong-postgres" && d.table == "dependencies"));
        }
    }

    /// In a sorted table it goes to its place, in another after the last of
    /// giong's crates; never between a comment and what it is about.
    #[test]
    fn the_line_goes_where_a_person_would_put_it() {
        for (keys, want) in [
            (
                "giong|giong-web|serde",
                "giong|giong-postgres|giong-web|serde",
            ),
            ("anyhow|giong|zip", "anyhow|giong|giong-postgres|zip"),
            (
                "giong|giong-mcp|giong-web|abc",
                "giong|giong-mcp|giong-web|giong-postgres|abc",
            ),
        ] {
            let lines = |keys: &str| {
                let all: Vec<String> = keys
                    .split('|')
                    .map(|k| match k {
                        "giong-postgres" => format!("{k} = \"1\"\n"),
                        _ => format!("# About {k}.\n{k} = \"1\"\n"),
                    })
                    .collect();
                format!("[dependencies]\n{}", all.concat())
            };
            assert_eq!(add(&lines(keys), "giong"), lines(want), "{keys}");
        }
    }

    /// No line end at the end of the file, CRLF, and a project that writes
    /// each dependency as a table.
    #[test]
    fn other_shapes_of_the_file_are_kept() {
        assert_eq!(
            add("[dependencies]\ngiong = \"1\"", "giong"),
            "[dependencies]\ngiong = \"1\"\ngiong-postgres = \"1\"\n"
        );
        assert_eq!(
            add("[dependencies]\r\ngiong = \"1\"\r\n\r\n[lib]\r\n", "giong"),
            "[dependencies]\r\ngiong = \"1\"\r\ngiong-postgres = \"1\"\r\n\r\n[lib]\r\n"
        );
        let tables = "[dependencies.giong]\nversion = \"1\"\nfeatures = [\n  \"a\",\n]\n\n[profile.dev]\ndebug = 1\n";
        assert_eq!(
            add(tables, "giong"),
            "[dependencies.giong]\nversion = \"1\"\nfeatures = [\n  \"a\",\n]\n\n\
             [dependencies.giong-postgres]\nversion = \"1\"\n\n[profile.dev]\ndebug = 1\n"
        );
        // A header inside a string is no header.
        let text = "[package]\ndescription = \"\"\"\n[dependencies]\n\"\"\"\n[dependencies]\ngiong = \"1\"\n";
        assert_eq!(
            add(text, "giong"),
            format!("{text}giong-postgres = \"1\"\n")
        );
        assert_eq!(package_value(text, "build"), None);
        // Nor does a bracket after an escaped quote open an array.
        let text = "[package]\ndescription = \"a \\\"[b\"\n[dependencies]\ngiong = \"1\"\n";
        assert_eq!(
            add(text, "giong"),
            format!("{text}giong-postgres = \"1\"\n")
        );
        assert_eq!(
            package_value("[package]\nbuild = 'gen.rs'", "build").as_deref(),
            Some("gen.rs")
        );
    }

    /// From another crate of giong's than giong itself, the checkout is the
    /// folder above; a path that does not end in the crate's name says
    /// nothing.
    #[test]
    fn a_path_next_to_another_crate() {
        let next = |path: &str| {
            let text = format!("[dependencies]\ngiong-web = {{ path = \"{path}\" }}\n");
            Dependency::read(&text, &["dependencies"], "giong-web")
                .unwrap()
                .sibling("giong-web", "giong-redis")
                .map(|d| d.path().unwrap())
        };
        assert_eq!(next("../giong/giong-web").unwrap(), "../giong/giong-redis");
        assert_eq!(next("../giong/giong-web/").unwrap(), "../giong/giong-redis");
        assert_eq!(next("giong-web").unwrap(), "./giong-redis");
        assert_eq!(next("../libs/web"), None);
        // giong's own crate is the checkout itself.
        let web = "[dependencies]\ngiong-web = { path = \"../giong/giong-web\" }\n";
        let web = Dependency::read(web, &["dependencies"], "giong-web").unwrap();
        let giong = web.sibling("giong-web", "giong").unwrap();
        assert_eq!(giong.path().unwrap(), "../giong");
        assert_eq!(next("../my-giong-web"), None);
    }
}
