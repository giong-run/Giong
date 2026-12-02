//! The `.proto` compiler: source files to the `FileDescriptorSet` that
//! `protoc --include_imports` makes, with no `protoc` to install.
//!
//! [`parse`] turns one file into a descriptor with names as written and
//! options uninterpreted; [`link`] resolves the names, checks the files
//! against each other and interprets the options. The well-known types
//! (`google/protobuf/*.proto`) are built in, found after the include
//! directories.

mod lex;
mod link;
mod parse;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use prost_types::FileDescriptorSet;

/// A position in a source file, 1-based.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pos {
    pub(crate) line: u32,
    pub(crate) col: u32,
}

/// Why a set of `.proto` files does not compile: the file, where in it
/// (when there is a place) and what is wrong.
#[derive(Debug)]
pub(crate) struct Error {
    file: String,
    pos: Option<Pos>,
    msg: String,
}

impl Error {
    pub(crate) fn at(file: &str, pos: Pos, msg: impl Into<String>) -> Self {
        Self {
            file: file.to_owned(),
            pos: Some(pos),
            msg: msg.into(),
        }
    }

    pub(crate) fn in_file(file: &str, msg: impl Into<String>) -> Self {
        Self {
            file: file.to_owned(),
            pos: None,
            msg: msg.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pos {
            Some(p) => write!(f, "{}:{}:{}: {}", self.file, p.line, p.col, self.msg),
            None => write!(f, "{}: {}", self.file, self.msg),
        }
    }
}

impl std::error::Error for Error {}

/// The field numbers of `descriptor.proto`, for the paths that name the
/// parts of a file (as `SourceCodeInfo` does).
pub(crate) mod tag {
    pub(crate) const UNINTERPRETED_OPTION: i32 = 999;

    pub(crate) mod file {
        pub(crate) const PACKAGE: i32 = 2;
        pub(crate) const DEPENDENCY: i32 = 3;
        pub(crate) const MESSAGE_TYPE: i32 = 4;
        pub(crate) const ENUM_TYPE: i32 = 5;
        pub(crate) const SERVICE: i32 = 6;
        pub(crate) const EXTENSION: i32 = 7;
        pub(crate) const OPTIONS: i32 = 8;
    }

    pub(crate) mod message {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const FIELD: i32 = 2;
        pub(crate) const NESTED_TYPE: i32 = 3;
        pub(crate) const ENUM_TYPE: i32 = 4;
        pub(crate) const EXTENSION_RANGE: i32 = 5;
        pub(crate) const EXTENSION: i32 = 6;
        pub(crate) const OPTIONS: i32 = 7;
        pub(crate) const ONEOF_DECL: i32 = 8;

        pub(crate) mod extension_range {
            pub(crate) const OPTIONS: i32 = 3;
        }
    }

    pub(crate) mod field {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const EXTENDEE: i32 = 2;
        pub(crate) const NUMBER: i32 = 3;
        pub(crate) const TYPE_NAME: i32 = 6;
        pub(crate) const DEFAULT_VALUE: i32 = 7;
        pub(crate) const OPTIONS: i32 = 8;
        pub(crate) const JSON_NAME: i32 = 10;
    }

    pub(crate) mod oneof {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const OPTIONS: i32 = 2;
    }

    pub(crate) mod enumeration {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const VALUE: i32 = 2;
        pub(crate) const OPTIONS: i32 = 3;
    }

    pub(crate) mod enum_value {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const NUMBER: i32 = 2;
        pub(crate) const OPTIONS: i32 = 3;
    }

    pub(crate) mod service {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const METHOD: i32 = 2;
        pub(crate) const OPTIONS: i32 = 3;
    }

    pub(crate) mod method {
        pub(crate) const NAME: i32 = 1;
        pub(crate) const INPUT_TYPE: i32 = 2;
        pub(crate) const OUTPUT_TYPE: i32 = 3;
        pub(crate) const OPTIONS: i32 = 4;
    }
}

macro_rules! builtin {
    ($($name:literal),* $(,)?) => {
        /// The files found when no include directory has them.
        const BUILTIN: &[(&str, &str)] = &[
            $(($name, include_str!(concat!("../../proto/", $name))),)*
        ];
    };
}

builtin!(
    "google/protobuf/any.proto",
    "google/protobuf/api.proto",
    "google/protobuf/descriptor.proto",
    "google/protobuf/duration.proto",
    "google/protobuf/empty.proto",
    "google/protobuf/field_mask.proto",
    "google/protobuf/source_context.proto",
    "google/protobuf/struct.proto",
    "google/protobuf/timestamp.proto",
    "google/protobuf/type.proto",
    "google/protobuf/wrappers.proto",
    "google/protobuf/compiler/plugin.proto",
);

/// The built-in copy of `name`, if there is one.
pub(crate) fn builtin(name: &str) -> Option<&'static str> {
    BUILTIN.iter().find(|(n, _)| *n == name).map(|(_, s)| *s)
}

/// Compiles `files`, searched for in `includes` and then among the
/// built-in files, with everything they import: each file after the files
/// it imports, in the order `protoc` gives them.
pub(crate) fn compile(
    files: &[impl AsRef<Path>],
    includes: &[impl AsRef<Path>],
) -> Result<FileDescriptorSet, Error> {
    let includes: Vec<&Path> = includes.iter().map(AsRef::as_ref).collect();
    let mut loader = Loader {
        includes: &includes,
        memory: None,
        done: HashSet::new(),
        order: Vec::new(),
    };
    for path in files {
        let path = path.as_ref();
        let resolved = includes
            .iter()
            .find_map(|inc| strip_prefix(path, inc).and_then(file_name));
        let name = match &resolved {
            Some(n) => n.clone(),
            None => file_name(path).ok_or_else(|| not_included(path))?,
        };
        if loader.done.contains(&name) {
            continue;
        }
        let (src, found) = match loader.read(&name)? {
            Some(f) => f,
            None => return Err(not_included(path)),
        };
        if resolved.is_some() {
            if let Some(found) = &found {
                if !same_path(found, path) {
                    return Err(Error::in_file(
                        &name,
                        format!(
                            "'{}' is shadowed by '{}', found first in the include directories",
                            path.display(),
                            found.display()
                        ),
                    ));
                }
            }
        }
        loader.add(&name, src, &mut vec![name.clone()])?;
    }
    link::link(loader.order)
}

/// Compiles the files of `sources` (name and text) that no other one
/// imports, with no include directory: the files import each other and the
/// built-in files only. For the fuzz targets and the tests.
#[cfg(any(test, fuzzing))]
pub(crate) fn compile_sources(sources: &[(&str, &str)]) -> Result<FileDescriptorSet, Error> {
    let memory: HashMap<String, String> = sources
        .iter()
        .map(|(n, s)| ((*n).to_owned(), (*s).to_owned()))
        .collect();
    let mut loader = Loader {
        includes: &[],
        memory: Some(&memory),
        done: HashSet::new(),
        order: Vec::new(),
    };
    for (name, src) in sources {
        if !loader.done.contains(*name) {
            loader.add(name, (*src).to_owned(), &mut vec![(*name).to_owned()])?;
        }
    }
    link::link(loader.order)
}

fn not_included(path: &Path) -> Error {
    Error::in_file(
        &path.display().to_string(),
        "the file is not in any include directory: pass the directory that holds it in `includes`",
    )
}

struct Loader<'a> {
    includes: &'a [&'a Path],
    /// Files given as text, found before the include directories.
    memory: Option<&'a HashMap<String, String>>,
    done: HashSet<String>,
    order: Vec<parse::Parsed>,
}

impl Loader<'_> {
    /// The source of `name` and the path it was read from (`None` for a
    /// built-in file), or `None` if no include directory has it.
    fn read(&self, name: &str) -> Result<Option<(String, Option<PathBuf>)>, Error> {
        if let Some(src) = self.memory.and_then(|m| m.get(name)) {
            return Ok(Some((src.clone(), None)));
        }
        for inc in self.includes {
            let p = inc.join(name);
            match std::fs::read(&p) {
                Ok(bytes) => {
                    let src = String::from_utf8(bytes)
                        .map_err(|_| Error::in_file(name, "the file is not valid UTF-8"))?;
                    return Ok(Some((src, Some(p))));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // A directory of that name.
                Err(_) if p.is_dir() => {}
                Err(e) => {
                    return Err(Error::in_file(
                        name,
                        format!("cannot read '{}': {e}", p.display()),
                    ))
                }
            }
        }
        Ok(builtin(name).map(|s| (s.to_owned(), None)))
    }

    /// Parses `name` and, before it, everything it imports.
    fn add(&mut self, name: &str, src: String, stack: &mut Vec<String>) -> Result<(), Error> {
        let parsed = parse::parse(name, &src)?;
        let mut seen = HashSet::new();
        for (i, dep) in parsed.file.dependency.iter().enumerate() {
            let pos = parsed
                .spans
                .get(&vec![tag::file::DEPENDENCY, i as i32])
                .copied()
                .unwrap_or_default();
            if !seen.insert(dep) {
                return Err(Error::at(name, pos, format!("'{dep}' is imported twice")));
            }
            if stack.iter().any(|s| s == dep) {
                let mut cycle = stack.join(" -> ");
                cycle.push_str(" -> ");
                cycle.push_str(dep);
                return Err(Error::at(name, pos, format!("import cycle: {cycle}")));
            }
            if self.done.contains(dep) {
                continue;
            }
            let Some((dep_src, _)) = self.read(dep)? else {
                return Err(Error::at(
                    name,
                    pos,
                    format!("imported file '{dep}' is not in any include directory"),
                ));
            };
            stack.push(dep.clone());
            self.add(dep, dep_src, stack)?;
            stack.pop();
        }
        self.done.insert(name.to_owned());
        self.order.push(parsed);
        Ok(())
    }
}

/// `path` as a file name (`a/b.proto`): relative, with no `.` or `..`.
fn file_name(path: &Path) -> Option<String> {
    let mut name = String::new();
    for c in path.components() {
        match c {
            Component::Normal(c) => {
                if !name.is_empty() {
                    name.push('/');
                }
                name.push_str(c.to_str()?);
            }
            _ => return None,
        }
    }
    (!name.is_empty()).then_some(name)
}

/// `path` after `prefix`, ignoring `.` components.
fn strip_prefix<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    let mut rest = path.components();
    let mut pre = prefix.components().filter(|c| *c != Component::CurDir);
    loop {
        let mut next = rest.clone();
        match next.next() {
            Some(Component::CurDir) => {
                rest = next;
                continue;
            }
            n => match pre.next() {
                None => return Some(rest.as_path()),
                Some(p) if n.is_some_and(|n| same_component(n, p)) => rest = next,
                Some(_) => return None,
            },
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a: Vec<_> = a.components().filter(|c| *c != Component::CurDir).collect();
    let b: Vec<_> = b.components().filter(|c| *c != Component::CurDir).collect();
    a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| same_component(*x, *y))
}

fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    } else {
        a == b
    }
}

/// Positions by descriptor path, with the closest marked parent as the
/// fallback.
pub(crate) fn span(spans: &HashMap<Vec<i32>, Pos>, path: &[i32]) -> Pos {
    let mut p = path;
    loop {
        if let Some(pos) = spans.get(p) {
            return *pos;
        }
        if p.is_empty() {
            return Pos { line: 1, col: 1 };
        }
        p = &p[..p.len() - 1];
    }
}
