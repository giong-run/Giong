//! What cargo's settings say of a build, read as cargo reads them, as far as
//! the sandbox has to know it and `cargo metadata` does not tell.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{cargo_flags, policy, real};
use crate::toml::{self, Item};

/// The most files that are looked at.
const MOST: usize = 100;

/// The settings for a cargo that is started in a directory with some
/// arguments, those that hold first.
pub struct Settings {
    dir: PathBuf,
    /// Of `--config`.
    given: Vec<Source>,
    files: Vec<Source>,
}

/// A file with settings, or one setting among the arguments.
struct Source {
    file: Option<PathBuf>,
    says: Item,
    /// What a path in it is relative to.
    from: PathBuf,
}

/// What is read next: a file, or a setting that was given as one.
enum Next {
    File(PathBuf),
    Setting(String),
}

/// `first`, each with the files that it includes after it: what they say holds
/// where it says nothing. A setting is from `dir`. A file may not be there.
fn read(dir: &Path, first: Vec<Next>) -> Vec<Source> {
    let mut all: Vec<Source> = Vec::new();
    let mut next = first;
    next.reverse();
    while let Some(one) = next.pop() {
        let (file, text) = match one {
            _ if all.len() == MOST => break,
            Next::Setting(text) => (None, text),
            Next::File(f) if all.iter().any(|s| s.file.as_ref() == Some(&f)) => continue,
            Next::File(f) => match std::fs::read_to_string(&f) {
                Ok(text) => (Some(f), text),
                Err(_) => continue,
            },
        };
        let says = toml::parse(&text);
        let beside = file.as_deref().map_or(dir, |f| f.parent().unwrap_or(f));
        for other in says.at(&["include"]).map_or(&[][..], Item::each) {
            // `optional` or not: cargo ends when it wants one that is not there.
            let path = other.text().or_else(|| other.at(&["path"])?.text());
            next.extend(path.map(|p| Next::File(policy::plain(&beside.join(p)))));
        }
        let above = file.as_ref().and_then(|_| beside.parent());
        let from = above.unwrap_or(beside).to_path_buf();
        all.push(Source { file, says, from });
    }
    all
}

/// The file with settings in `dir`, a `.cargo` or cargo's home. With both names
/// there cargo reads the older one.
fn file_in(dir: &Path) -> PathBuf {
    let old = dir.join("config");
    if old.exists() {
        return old;
    }
    dir.join("config.toml")
}

/// The linkers that the compiler's `flags` name.
fn linkers_in<'a>(flags: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
    // `-Clinker=x`, `-C linker=x` and the long form of both.
    let of = |f: &'a str| {
        let f = f.trim_start_matches("--codegen=").trim_start_matches("-C");
        f.strip_prefix("linker=")
    };
    flags.iter().filter_map(move |f| of(f))
}

impl Settings {
    /// For a cargo in `dir` with `args`, and for no other: what stands above
    /// a path dependency may have come with it.
    pub fn of(dir: &Path, args: &[String], cargo_home: &Path) -> Settings {
        // The last one holds. It is a file, or a setting.
        let given = cargo_flags(args, "--config").map(|c| match dir.join(c) {
            file if file.is_file() => Next::File(file),
            _ => Next::Setting(c.to_string()),
        });
        let mut given: Vec<Next> = given.collect();
        given.reverse();
        let above = dir.ancestors().map(|d| d.join(".cargo"));
        let files = above.chain([cargo_home.to_path_buf()]);
        Settings {
            dir: dir.to_path_buf(),
            given: read(dir, given),
            files: read(dir, files.map(|d| Next::File(file_in(&d))).collect()),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Source> {
        self.given.iter().chain(&self.files)
    }

    /// The files that it was read from.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.all().filter_map(|s| s.file.as_deref())
    }

    /// The first of them that has something at `path`.
    pub fn file_with(&self, path: &[&str]) -> Option<&Path> {
        let has = |s: &&Source| s.says.at(path).is_some();
        self.all().filter(has).find_map(|s| s.file.as_deref())
    }

    /// Every directory or file that is a `path` in them (`[patch]`), or one of
    /// `paths`.
    pub fn paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for s in self.all() {
            let mut add = |i: &Item| out.extend(i.text().map(|p| s.from.join(p)));
            s.says.walk(&mut |around, e| match (around, &*e.key) {
                (_, "path") => add(&e.item),
                ([], "paths") => e.item.each().iter().for_each(&mut add),
                _ => {}
            });
        }
        out
    }

    /// Where downloaded crates are, by the `kind` of the source that is in use:
    /// `directory` (`cargo vendor`) or `local-registry`. One that no other is
    /// replaced with cargo does not read.
    pub fn sources(&self, kind: &str) -> Vec<PathBuf> {
        let sources = |s: &'_ Source| s.says.at(&["source"]).cloned();
        let used: BTreeSet<String> = self
            .all()
            .filter_map(sources)
            .flat_map(|t| t.table().to_vec())
            .filter_map(|e| Some(e.item.at(&["replace-with"])?.text()?.to_string()))
            .collect();
        let place = |name: &String| {
            self.all().find_map(|s| {
                let at = s.says.at(&["source", name, kind])?.text()?;
                Some(s.from.join(at))
            })
        };
        used.iter().filter_map(place).collect()
    }

    /// The setting at `path`, or `variable`, as cargo takes them: of texts the
    /// one that holds, of arrays all.
    fn setting(&self, path: &[&str], variable: Option<String>) -> Vec<(String, &Path)> {
        let of = |s: &'_ Source| s.says.at(path).cloned();
        let given = self.given.iter().filter_map(|s| Some((of(s)?, &*s.from)));
        let files = self.files.iter().filter_map(|s| Some((of(s)?, &*s.from)));
        // It goes with an array and in place of a text.
        let variable = variable.filter(|v| !v.is_empty());
        let variable = variable.map(|v| (Item::Array(vec![Item::Text(v)]), &*self.dir));
        let mut all = Vec::new();
        for (item, from) in given.chain(variable).chain(files) {
            let is_text = item.text().is_some();
            if !is_text || all.is_empty() {
                let texts = item.each().iter().filter_map(Item::text);
                all.extend(texts.map(|t| (t.to_string(), from)));
            }
            if is_text {
                break;
            }
        }
        all
    }

    /// The platforms that a build with `args` is for, those that are
    /// described in a file by its path. None: this machine's.
    pub fn platforms(&self, args: &[String]) -> Vec<String> {
        let flags = cargo_flags(args, "--target").map(|t| (t.to_string(), &*self.dir));
        let mut all: Vec<_> = flags.collect();
        if all.is_empty() {
            let variable = std::env::var("CARGO_BUILD_TARGET").ok();
            all = self.setting(&["build", "target"], variable);
        }
        let named = |(t, from): (String, &Path)| match t.ends_with(".json") {
            true => real(from.join(t)).to_string_lossy().into_owned(),
            false => t,
        };
        all.into_iter().map(named).collect()
    }

    /// The programs that they, or the variables of the same names, have a build
    /// run and name by a path: compilers, what is around them, linkers.
    pub fn programs(&self) -> Vec<PathBuf> {
        let build = ["rustc", "rustc-workspace-wrapper"];
        let mut out = Vec::new();
        let mut add = |from: &Path, program: &str| {
            // One without a `/` is looked for on the path.
            out.extend(program.contains('/').then(|| from.join(program)));
        };
        for s in self.all() {
            let of = |i: Option<&Item>| i.and_then(Item::text).map(String::from);
            let targets = s.says.at(&["target"]).map_or(&[][..], Item::table);
            let linkers = targets.iter().map(|t| of(t.item.at(&["linker"])));
            let compilers = build.iter().map(|k| of(s.says.at(&["build", k])));
            for p in linkers.chain(compilers).flatten() {
                add(&s.from, &p);
            }
            let flags = targets.iter().map(|t| t.item.at(&["rustflags"]));
            let flags = flags.chain([s.says.at(&["build", "rustflags"])]).flatten();
            for flags in flags {
                let one = flags.text().map(|t| t.split_whitespace().collect());
                let many = || flags.each().iter().filter_map(Item::text).collect();
                let flags: Vec<&str> = one.unwrap_or_else(many);
                linkers_in(&flags).for_each(|p| add(&self.dir, p));
            }
        }
        for (name, value) in std::env::vars_os() {
            let name = name.to_string_lossy();
            let of_target = name.starts_with("CARGO_TARGET_") && name.ends_with("_LINKER");
            let of_build = ["CARGO_BUILD_RUSTC", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"];
            let value = value.to_string_lossy();
            if of_target || of_build.contains(&&*name) {
                add(&self.dir, &value);
            }
            if name.ends_with("RUSTFLAGS") {
                let encoded = name.contains("ENCODED");
                let ends = |c: char| c == '\x1f' || !encoded && c.is_whitespace();
                let flags: Vec<&str> = value.split(ends).collect();
                linkers_in(&flags).for_each(|p| add(&self.dir, p));
            }
        }
        out
    }

    /// Whether one of them, or a variable, says which compiler it is.
    pub fn name_a_compiler(&self) -> bool {
        let vars = ["RUSTC", "CARGO_BUILD_RUSTC"].map(std::env::var_os);
        vars.into_iter().flatten().any(|v| !v.is_empty())
            || self.all().any(|s| s.says.at(&["build", "rustc"]).is_some())
    }

    /// The names of the variables that they set for what cargo runs: in
    /// `[env]`, or in place of a build script (`[target.<..>.<..>.rustc-env]`).
    pub fn env(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        for s in self.all() {
            s.says.walk(&mut |around, e| {
                if around == ["env"] || around.last() == Some(&"rustc-env") {
                    names.insert(e.key.clone());
                }
            });
        }
        names.into_iter().collect()
    }

    /// The lock file, where it is not beside the workspace's `Cargo.toml`.
    pub fn lockfile(&self) -> Option<PathBuf> {
        let variable = std::env::var("CARGO_RESOLVER_LOCKFILE_PATH").ok();
        let found = self.setting(&["resolver", "lockfile-path"], variable);
        found.first().map(|(p, from)| policy::plain(&from.join(p)))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// The files of a test, and a cargo started in `ws/app`.
    struct Files(PathBuf);

    impl Files {
        fn new(name: &str) -> Files {
            let dir = std::env::temp_dir();
            let dir = dir.join(format!("giong-settings-{}-{name}", std::process::id()));
            fs::create_dir_all(dir.join("ws/app")).unwrap();
            Files(fs::canonicalize(dir).unwrap())
        }

        fn put(&self, file: &str, text: &str) {
            let file = self.0.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn of(&self, args: &str) -> (Settings, Vec<String>) {
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            let home = self.0.join("home");
            let s = Settings::of(&self.0.join("ws/app"), &args, &home);
            (s, args)
        }

        fn short(&self, p: impl AsRef<Path>) -> String {
            let p = policy::plain(p.as_ref());
            let p = p.strip_prefix(&self.0).unwrap_or(&p);
            p.to_str().unwrap().replace('\\', "/")
        }

        fn platforms(&self, args: &str) -> String {
            let (settings, args) = self.of(args);
            let all = settings.platforms(&args);
            let all: Vec<String> = all.iter().map(|t| self.short(t)).collect();
            all.join(" ")
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_builds_platforms_are_where_cargo_reads_them() {
        if std::env::var_os("CARGO_BUILD_TARGET").is_some() {
            return;
        }
        let at = Files::new("platforms");
        assert_eq!(at.platforms("--release"), "");
        at.put("home/config.toml", "build = { target = \"h\" }\n");
        assert_eq!(at.platforms(""), "h");
        // The nearest one holds, but arrays are joined.
        at.put("ws/.cargo/config.toml", "[build]\ntarget = \"w\"\n");
        assert_eq!(at.platforms(""), "w");
        at.put(
            "ws/.cargo/config.toml",
            "[build]\ntarget = [\n\"a\", # b\n\"c\"]\n",
        );
        at.put("home/config.toml", "build.target = [\"h\"]\n");
        assert_eq!(at.platforms(""), "a c h");
        // What a file includes holds where that says nothing.
        at.put(
            "ws/.cargo/config.toml",
            "include = [\"x.toml\", { path = \"../y.toml\" }]\n",
        );
        at.put("ws/.cargo/x.toml", "build.target = \"x\"\n");
        assert_eq!(at.platforms(""), "x");
        at.put(
            "ws/y.toml",
            "build.target = \"y\"\n[[include]]\npath = \"y.toml\"\n",
        );
        assert_eq!(at.platforms(""), "y");
        // One in a file is relative to the directory above the file's own.
        at.put("ws/.cargo/config.toml", "build.target = \"my.json\"\n");
        assert_eq!(at.platforms(""), "ws/my.json");

        at.put("ws/more.toml", "build.target = \"c\"\n");
        let two = "--config build.target=\"x\" --config ../more.toml";
        assert_eq!(at.platforms(two), "c");
        assert_eq!(at.platforms("--config=build.target='d'"), "d");
        let lists = "--config build.target=['d'] --config build.target=['e']";
        assert_eq!(at.platforms(lists), "e d");
        assert_eq!(
            at.platforms("--config build.target='d' --target e --target=f"),
            "e f"
        );
        assert_eq!(at.platforms("--target ../my.json"), "ws/my.json");
    }

    #[test]
    fn programs_and_variables_that_settings_name() {
        let at = Files::new("programs");
        at.put(
            "ws/.cargo/config.toml",
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"tools/ld\"\n\
             [target.'cfg(unix)']\nlinker = \"clang\"\n\
             [target.wasm32-wasip1.z]\nrustc-env = { Z_TOKEN = \"1\" }\n\
             [env]\nA = \"1\"\nB = { value = \"b\", relative = true }\n\
             [build]\nrustflags = \"-O -Clinker=/ld/a --cfg linker=/no\"\n\
             [target.'cfg(windows)']\n\
             rustflags = [\"-C\", \"linker=/ld/b c\", \"--codegen=linker=lld\"]\n",
        );
        at.put(
            "home/config.toml",
            "build.rustc = \"/rust/bin/rustc\"\nbuild.rustc-workspace-wrapper = \"w/x\"\n\
             build.rustdoc = \"no/rustdoc\"\nenv.C = \"1\"\n",
        );
        let (settings, _) = at.of("--config env.D='1'");
        // Those of the machine that runs this test are not among them.
        let own = |p: &PathBuf| {
            let mut own = ["/rust", "/ld"].iter().map(Path::new).chain([&*at.0]);
            own.any(|d| p.starts_with(d))
        };
        let programs = settings.programs().into_iter().filter(own);
        let programs: Vec<_> = programs.map(|p| at.short(p)).collect();
        let want = ["ws/tools/ld", "/ld/b c", "/ld/a", "/rust/bin/rustc", "w/x"];
        assert_eq!(programs, want);
        assert_eq!(settings.env(), ["A", "B", "C", "D", "Z_TOKEN"]);
        assert!(settings.name_a_compiler());
    }

    #[test]
    fn directories_and_files_that_settings_name() {
        let at = Files::new("paths");
        at.put(
            "ws/.cargo/config.toml",
            "paths = [\"over\"]\n[source.crates-io]\nreplace-with = \"v\"\n\
             [source.v]\ndirectory = \"vendor\"\n[resolver]\nlockfile-path = \"l/Cargo.lock\"\n\
             [patch.crates-io]\nfoo = { path = \"foo\" }\nbar = { git = \"path\" }\n",
        );
        at.put("home/config.toml", "resolver.lockfile-path = \"no\"\n");
        let (settings, _) = at.of("--config source.w.directory='w' --config patch.x.y.path='y'");
        let short = |all: Vec<PathBuf>| all.iter().map(|p| at.short(p)).collect::<Vec<_>>();
        assert_eq!(short(settings.paths()), ["ws/app/y", "ws/over", "ws/foo"]);
        // Nothing is replaced with the other one, so no crate is there.
        assert_eq!(short(settings.sources("directory")), ["ws/vendor"]);
        assert_eq!(short(settings.sources("local-registry")), [""; 0]);
        assert_eq!(at.short(settings.lockfile().unwrap()), "ws/l/Cargo.lock");
        let files = settings.files().map(|p| at.short(p)).collect::<Vec<_>>();
        assert_eq!(files, ["ws/.cargo/config.toml", "home/config.toml"]);
        let of = "--config source.v.replace-with='w' --config source.w.local-registry='w'";
        let (settings, _) = at.of(of);
        assert_eq!(short(settings.sources("directory")), ["ws/vendor"]);
        assert_eq!(short(settings.sources("local-registry")), ["ws/app/w"]);
        // A setting includes files too, from where cargo is.
        at.put("ws/more.toml", "source.v.directory = \"more\"\n");
        let (settings, _) = at.of("--config include=['../more.toml']");
        assert_eq!(short(settings.sources("directory")), ["more"]);
        // Of the two names in one directory cargo reads the older.
        at.put("ws/.cargo/config", "");
        assert_eq!(short(at.of("").0.paths()), [""; 0]);
        let (settings, _) = at.of("--config resolver.lockfile-path='Cargo.lock'");
        assert_eq!(at.short(settings.lockfile().unwrap()), "ws/app/Cargo.lock");
    }
}
