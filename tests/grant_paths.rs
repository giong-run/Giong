//! Paths and programs in the rules of a grant (`unstable-grants`): what `build`
//! refuses of `files`, `connect_unix` and `run`, and what `check` says of a
//! path that the caller then opens by itself. What giong's own operations do
//! with links is in tests/grant_escape.rs.
#![cfg(all(unix, feature = "unstable-grants"))]

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};

use giong::error::{self, Code};
use giong::fs::{self, File, OpenOptions, Root};
use giong::grant::{check, is_refusal, Access, Effect, Grant, GrantBuilder};

/// A directory of the test's own, by its path without links.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("giong-paths-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir.canonicalize().unwrap())
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// A new directory in it.
    fn dir(&self, name: &str) -> PathBuf {
        std::fs::create_dir_all(self.join(name)).unwrap();
        self.join(name)
    }

    /// A new file in it, which says its name.
    fn file(&self, name: &str) -> PathBuf {
        std::fs::write(self.join(name), name).unwrap();
        self.join(name)
    }

    fn link(&self, to: &str, name: &str) -> PathBuf {
        symlink(to, self.join(name)).unwrap();
        self.join(name)
    }

    /// Of a rule: its path without that of this directory.
    fn short(&self, text: &str) -> String {
        text.replace(self.0.to_str().unwrap(), "DIR")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new() -> Rules {
    Rules(Grant::builder("t"))
}

/// A builder with methods short enough for a table.
struct Rules(GrantBuilder);

impl Rules {
    fn read(self, dir: impl AsRef<Path>) -> Self {
        Self(self.0.files(dir, Access::ReadOnly))
    }

    fn write(self, dir: impl AsRef<Path>) -> Self {
        Self(self.0.files(dir, Access::ReadWrite))
    }

    fn unix(self, path: impl AsRef<Path>) -> Self {
        Self(self.0.connect_unix(path))
    }

    fn run(self, program: impl AsRef<Path>) -> Self {
        Self(self.0.run(program))
    }

    fn rules(self, text: &str) -> Self {
        Self(self.0.rules(text))
    }

    fn build(self) -> Grant {
        self.0.build().unwrap_or_else(|e| panic!("{e}"))
    }

    /// What the error says, from the rule to the address of its page.
    fn wrong(self) -> String {
        let e = self.0.build().expect_err("the grant was built");
        assert_eq!(error::code(&e), Some(Code::GrantInvalid), "{e}");
        let e = e.to_string();
        let e = e.strip_prefix("GIONG-E0059: grant \"t\": ").unwrap();
        e.split(". See https://").next().unwrap().to_owned()
    }
}

const FILE_SYSTEM: &str =
    "it is the whole file system: the files of /proc in it give the memory and the environment of \
     this process, and those of /dev the disks. Fix: grant the directories that the work needs, \
     or open the file outside the grant and give the work the `File`";
const DEVICES: &str =
    "the files of /dev are the disks, the terminals and the memory of the machine, and /dev/fd has \
     whatever this process has open. Fix: grant the directories that the work needs, or open the \
     file outside the grant and give the work the `File`";

/// Of a program.
fn leads_through(at: &str) -> String {
    format!(
        "it leads through {at}, where the same path is one file now and another later: the work \
         could open any program there. Fix: write the path of the program itself (that of this \
         program is what `std::env::current_exe()` gives), and start it by that path"
    )
}

/// What each mistake is answered with. The spelling of paths is in
/// tests/grant_text.rs.
#[test]
fn a_rule_that_misleads_does_not_build() {
    let d = Dir::new("rules");
    let (sub, file) = (d.dir("docs/keys"), d.file("notes"));
    let docs = d.join("docs");
    d.link("docs", "current");
    d.link("none", "dangling");
    let tool = d.file("docs/tool");
    d.dir("bin");
    let linked = d.link("../docs/tool", "bin/tool");
    let mistakes = [
        (
            new().read("/"),
            format!("`files / read-only`: {FILE_SYSTEM}"),
        ),
        (
            new().write("/dev"),
            format!("`files /dev read-write`: {DEVICES}"),
        ),
        (
            new().read("/dev/fd"),
            format!("`files /dev/fd read-only`: {DEVICES}"),
        ),
        (
            new().read(&file),
            "`files DIR/notes read-only`: it is a file, and a rule names a directory. Fix: open \
             it outside the grant and give the work the `File`"
                .into(),
        ),
        (
            // The directory of all tenants, for one without a name.
            new().write(d.0.join("")),
            "`files DIR/ read-write`: the path ends with a slash, as one joined with an empty \
             name does. Fix: write `files DIR read-write`"
                .into(),
        ),
        (
            new().read(d.join("none")),
            "`files DIR/none read-only`: the directory cannot be opened (No such file or \
             directory (os error 2)). Fix: make the directory before the grant is built, or \
             leave the rule out"
                .into(),
        ),
        (
            new().write(d.join("current/keys")),
            "`files DIR/current/keys read-write`: DIR/current is a symbolic link. Fix: write \
             where it leads: `files DIR/docs/keys read-write`, and use that path in the work too"
                .into(),
        ),
        (
            new().read(d.join("dangling")),
            "`files DIR/dangling read-only`: DIR/dangling is a symbolic link. Fix: write a path \
             without links"
                .into(),
        ),
        // Less beneath more, in any order.
        (
            new().write(&docs).read(&sub),
            "`files DIR/docs/keys read-only`: it lies in DIR/docs, which is read-write, and takes \
             nothing away. Fix: leave the line out, or grant the directories of DIR/docs one by \
             one, without DIR/docs itself"
                .into(),
        ),
        (
            new().rules(&format!(
                "files {0}/docs/keys read-only\nfiles {0} read-write\n\nfiles {0}/docs read-only",
                d.0.display()
            )),
            "line 1, `files DIR/docs/keys read-only`: it lies in DIR, which is read-write, and \
             takes nothing away; nor does line 4, `files DIR/docs read-only`, in DIR. Fix: leave \
             these lines out, or grant the directories of DIR one by one, without DIR itself"
                .into(),
        ),
        // Sockets.
        (
            new().unix(&docs),
            "`connect_unix DIR/docs`: it is a directory, and a rule names a socket. Fix: write \
             the path of the socket in it, as in `connect_unix DIR/docs/app.sock`"
                .into(),
        ),
        (
            new().unix(d.join("current/app.sock")),
            "`connect_unix DIR/current/app.sock`: DIR/current is a symbolic link. Fix: write \
             where it leads: `connect_unix DIR/docs/app.sock`, and use that path in the work too"
                .into(),
        ),
        (
            new().unix(d.join("docs/keys/app.sock")).write(&docs),
            "`connect_unix DIR/docs/keys/app.sock`: the same grant may write in DIR/docs, so the \
             work could put another socket in its place. Fix: work that made the socket itself \
             can use `UnixStream::pair` or be given the connection; otherwise keep the socket in \
             a directory that the work cannot write to"
                .into(),
        ),
        // Programs.
        (
            new().run(d.join("none")),
            "`run DIR/none`: there is no such file. Fix: install the program before the grant is \
             built, or leave the rule out"
                .into(),
        ),
        (
            new().run(&docs),
            "`run DIR/docs`: it is a directory, and a rule names a program. Fix: write the path \
             of the program in it"
                .into(),
        ),
        (
            new().run(&tool).write(&docs),
            "`run DIR/docs/tool`: the same grant may write in DIR/docs, so the work could put any \
             other program in its place. Fix: keep the program where the work cannot write, or \
             start it from code outside the grant"
                .into(),
        ),
        (
            new().write(&docs).run(&linked),
            "`run DIR/bin/tool`: the same grant may write in DIR/docs, so the work could put any \
             other program in its place. Fix: keep the program where the work cannot write, or \
             start it from code outside the grant"
                .into(),
        ),
        (
            // What the work opened last.
            new().run("/dev/fd/9"),
            format!("`run /dev/fd/9`: {}", leads_through("/dev")),
        ),
    ];
    for (rules, want) in mistakes {
        let said = rules.wrong();
        assert_eq!(d.short(&said), want);
        // What it says to write builds.
        for rule in said.split('`').skip(1).step_by(2).skip(1) {
            if ["files ", "run ", "connect_unix "]
                .iter()
                .any(|m| rule.starts_with(m))
                && !want.contains("nor does")
            {
                new().rules(rule).build();
            }
        }
    }

    // The first program of that name in PATH.
    let said = new().run("sh").wrong();
    let (why, fix) = said.split_once(". Fix: write the path: `").unwrap();
    assert_eq!(why, "`run sh`: `sh` is looked up in PATH, which can change");
    new().rules(fix.trim_end_matches('`')).build();

    // What is right.
    let grant = new().read(&docs).write(&docs).write(&sub).build();
    let rules = [
        "DIR/docs read-only",
        "DIR/docs read-write",
        "DIR/docs/keys read-write",
    ];
    let rules = rules.map(|rule| format!("files {rule}\n")).concat();
    assert_eq!(d.short(&grant.rules()), rules);
    new()
        .write(&sub)
        .read(&docs)
        .run(&tool)
        .unix(d.join("docs/none.sock"))
        .build();
    new().run(&linked).write(&sub).build();
    if Path::new("/dev/shm").is_dir() && !Path::new("/dev/shm").is_symlink() {
        new().read("/dev/shm").build();
    }
}

/// `/proc/self/fd/9` is what the process has open there, which the work
/// decides, and `/proc/self/exe` is another program in each process. Nor does a
/// link hide it.
#[cfg(target_os = "linux")]
#[test]
fn a_program_is_not_what_a_descriptor_leads_to() {
    let d = Dir::new("proc");
    let tool = std::fs::File::open(d.file("tool")).unwrap();
    let there = format!("/proc/self/fd/{}", tool.as_raw_fd());
    let mine = d.link(&there, "by-link");
    let far = d.link("by-link", "by-links");
    d.link("/proc/self", "me");
    let by_directory = d.join(&format!("me/fd/{}", tool.as_raw_fd()));
    for program in [
        there.as_ref(),
        "/proc/self/exe".as_ref(),
        "/proc/none".as_ref(),
        &*mine,
        &*far,
        &*by_directory,
    ] {
        let name = program.display();
        let why = format!("`run {name}`: {}", leads_through("/proc"));
        assert_eq!(new().run(program).wrong(), why);
    }
    // Nor does a refusal say to write such a rule.
    let nothing = new().build();
    let run = std::process::Command::new("/proc/self/exe");
    let r = giong::block_on(nothing.scope(|| async { check(Effect::run(&run)) }));
    let e = r.unwrap_err();
    assert!(is_refusal(&e), "{e}");
    let e = e.to_string();
    assert!(
        e.contains("Fix: no rule can name it (it leads through /proc, ") && !e.contains("add `"),
        "{e}"
    );
    // The program itself, by the path that the error speaks of.
    let me = std::env::current_exe().unwrap();
    new().run(&me).build();
}

/// However often a directory is named, it is one rule to go through at each
/// check, and one descriptor.
#[test]
fn a_rule_that_is_given_twice_is_there_once() {
    let d = Dir::new("twice");
    let docs = d.dir("docs");
    let tool = d.file("tool");
    let text = format!(
        "files {0} read-only\nfiles {0} read-write\nrun {1}\nconnect_unix {2}\n\
         connect a.example:1\nconnect_private a.example:1\nconnect 10.0.0.0/8:1\n\
         listen 127.0.0.1:1\n",
        docs.display(),
        tool.display(),
        d.join("s.sock").display()
    );
    let grant = new().rules(&text.repeat(100)).read(&docs).build();
    let sorted = |text: &str| {
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    assert_eq!(sorted(&grant.rules()), sorted(&text));
    if cfg!(target_os = "linux") {
        let open = std::fs::read_dir("/proc/self/fd").unwrap();
        let of = open.filter(|fd| {
            std::fs::read_link(fd.as_ref().unwrap().path()).ok() == Some(docs.clone())
        });
        assert_eq!(of.count(), 1);
    }
    let work = || async {
        check(Effect::write(&docs.join("a")))?;
        fs::write(docs.join("a"), "a").await?;
        fs::read(docs.join("a")).await
    };
    assert_eq!(giong::block_on(grant.scope(work)).unwrap(), b"a");
}

/// Under another grant, an error of `build` says nothing that this does not
/// show: not where a link leads, nor what is outside.
#[test]
fn a_rule_under_another_grant_does_not_say_what_is_there() {
    let d = Dir::new("under");
    let docs = d.dir("docs");
    let (tool, secret) = (d.file("tool"), d.dir("secret-4711"));
    d.link("../secret-4711", "docs/link");
    let outer = new().write(&docs).run(&tool).build();
    let work = async {
        let link = new().read(docs.join("link")).wrong();
        assert_eq!(
            d.short(&link),
            "`files DIR/docs/link read-only`: DIR/docs/link is a symbolic link. Fix: write a path \
             without links (where this one leads is not said under another grant)"
        );
        let bare = new().run("sh").wrong();
        assert!(
            bare.ends_with("write the path of the program, as in `run /usr/bin/wc`"),
            "{bare}"
        );
        // What the grant around does not give is refused in the same words,
        // there or not.
        let refusal = |g: Rules| {
            let e = g.0.build().unwrap_err();
            assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
            e.to_string()
        };
        let there = refusal(new().read(&secret));
        let none = refusal(new().read(d.join("none")));
        assert_eq!(there.replace("secret-4711", "none"), none);
        let there = refusal(new().run("/bin/sh"));
        let none = refusal(new().run("/bin/no-sh"));
        assert_eq!(there.replace("/bin/sh", "/bin/no-sh"), none);
        new().read(&docs).run(&tool).build();
        Ok::<_, io::Error>(())
    };
    giong::block_on(outer.scope(|| work)).unwrap();
}

/// Which file is at `path` to the kernel, for a caller that opens it.
fn file_at(path: &Path) -> Option<(u64, u64)> {
    let there = std::fs::File::open(path).and_then(|f| f.metadata()).ok()?;
    Some((there.dev(), there.ino()))
}

/// Of all the ways to write a path: where `check` allows it, giong's own
/// functions do too, and whoever opens the path gets the file that the grant
/// gives. To change, the same but for the granted directory itself.
#[test]
fn check_allows_a_path_only_where_it_leads_to_what_is_granted() {
    let d = Dir::new("check");
    let docs = d.dir("docs");
    d.dir("docs/sub");
    d.dir("other/sub");
    for file in ["docs/a", "docs/sub/b", "other/a", "other/sub/b", "a", "b"] {
        d.file(file);
    }
    d.link("../other", "docs/out");
    d.link("sub", "docs/near");
    d.link("a", "docs/also-a");
    d.link("../a", "docs/secret");
    d.link("docs", "way");
    let grant = new().write(&docs).build();
    let names = [
        "docs",
        "docs/",
        "docs/.",
        "docs/a",
        "docs//a",
        "docs/./a",
        "docs/sub/b",
        "docs/new",
        "docs/sub/new",
        "docs/none/new",
        "docs/a/new",
        "docs/sub/../a",
        "docs/out/../a",
        "docs/out/a",
        "docs/out/sub/b",
        "docs/near/b",
        "docs/also-a",
        "docs/secret",
        "docs/../a",
        "other/a",
        "way/a",
        "way",
        "docs/sub/",
        "docs/a/",
        "docs/..",
        "a",
    ];
    let work = async {
        let mut allowed = Vec::new();
        for name in names {
            let path = &d.join(name);
            let asked = [check(Effect::read(path)), check(Effect::write(path))];
            let [read, write] = &asked;
            // A grant for both tells no two answers.
            let itself = ["docs", "docs/", "docs/."].contains(&name);
            let writes = write.is_ok() || itself;
            assert_eq!(read.is_ok(), writes, "{name}: {asked:?}");
            if itself {
                let e = write.as_ref().unwrap_err().to_string();
                assert!(e.contains("not to remove or rename it itself"), "{e}");
                fs::rename(path, d.join("gone")).await.unwrap_err();
                fs::remove_dir(path).await.unwrap_err();
            }
            let Err(e) = read else {
                allowed.push(name);
                let here = path.canonicalize();
                let real = here.unwrap_or_else(|_| path.parent().unwrap().to_path_buf());
                assert!(real.starts_with(&docs), "{name} is {real:?}");
                // macOS opens a file by a name with a slash after it at one
                // time, and not at another.
                if cfg!(target_os = "macos") && name == "docs/a/" {
                    for read in [fs::read(path).await, std::fs::read(path)] {
                        assert!(read.map_or(true, |text| text == b"docs/a"));
                    }
                    continue;
                }
                match file_at(path) {
                    Some(there) => {
                        let ours = File::open(path).await?;
                        // SAFETY: the descriptor is open as long as `ours` is.
                        let fd = unsafe { BorrowedFd::borrow_raw(ours.as_raw_fd()) };
                        let ours = std::fs::File::from(fd.try_clone_to_owned()?);
                        let ours = ours.metadata()?;
                        assert_eq!((ours.dev(), ours.ino()), there, "{name}");
                    }
                    None => {
                        let e = fs::read(path).await.unwrap_err();
                        let theirs = std::fs::read(path).unwrap_err();
                        assert_eq!(e.kind(), theirs.kind(), "{name}: {e}");
                    }
                }
                continue;
            };
            assert!(is_refusal(e) || name == "docs/a/new", "{name}: {e}");
        }
        assert_eq!(
            allowed,
            [
                "docs",
                "docs/",
                "docs/.",
                "docs/a",
                "docs//a",
                "docs/./a",
                "docs/sub/b",
                "docs/new",
                "docs/sub/new",
                "docs/none/new",
                "docs/sub/",
                "docs/a/"
            ]
        );
        // The caller's directory need not be this one's.
        let e = check(Effect::read("Cargo.toml")).unwrap_err();
        assert!(e.to_string().contains("the path is relative"), "{e}");
        let e = check(Effect::read(&d.join("docs/out/a"))).unwrap_err();
        assert!(
            d.short(&e.to_string())
                .contains(": DIR/docs/out is a symbolic link."),
            "{e}"
        );
        // Of what no rule covers it says the same whatever is there.
        let said = |name: &str| {
            let e = check(Effect::read(&d.join(name).join("a"))).unwrap_err();
            e.to_string().replace(name, "NAME")
        };
        let link = said("way");
        assert!(link.contains("it allows"), "{link}");
        assert_eq!(link, said("nowhere"));
        Ok::<_, io::Error>(())
    };
    giong::block_on(grant.scope(|| work)).unwrap();
}

/// A name that is empty, or a dot, is the directory that the names are joined
/// to: whoever asks before it removes a tree by such a name must not remove
/// all of them.
#[test]
fn check_does_not_give_the_granted_directory_itself() {
    let d = Dir::new("itself");
    let all = d.dir("tenants");
    d.dir("tenants/one");
    let out = d.dir("out");
    let remove = |path: PathBuf| {
        check(Effect::write(&path))?;
        std::fs::remove_dir_all(&path)
    };
    let grant = new().write(&all).write(&out).build();
    let work = async {
        for name in ["", ".", "./", "one/.."] {
            let e = remove(all.join(name)).unwrap_err();
            assert!(is_refusal(&e), "{name:?}: {e}");
        }
        // What is moved leaves the directory that it is in.
        let e = check(Effect::write(&all.join(""))).unwrap_err();
        let said = d.short(&e.to_string());
        assert!(
            said.contains(
                "refused to write DIR/tenants/: the rule for DIR/tenants gives what is in that \
                 directory, and not to remove or rename it itself, which would change the \
                 directory it is in"
            ),
            "{said}"
        );
        // Another grant inside, for one of them.
        let one = new().write(all.join("one")).build();
        let ask = || async { check(Effect::write(&all.join("one"))) };
        assert!(is_refusal(&one.scope(ask).await.unwrap_err()));
        ask().await
    };
    giong::block_on(grant.scope(|| work)).unwrap();
    assert!(all.join("one").is_dir());
}

/// The same for a socket.
#[test]
fn check_allows_a_socket_only_without_a_link() {
    let d = Dir::new("check-unix");
    let (docs, app) = (d.dir("docs"), d.join("docs/app.sock"));
    let grant = new().unix(&app).build();
    let ask = |path: PathBuf| {
        let work = async { check(Effect::connect_unix(&path)) };
        giong::block_on(grant.scope(|| work)).map_err(|e| {
            assert!(is_refusal(&e), "{e}");
            e.to_string()
        })
    };
    // Not there yet.
    ask(app.clone()).unwrap();
    let e = ask(d.join("docs/x/../app.sock")).unwrap_err();
    assert!(e.contains("`..`"), "{e}");
    ask(d.join("docs/other.sock")).unwrap_err();
    d.link("other.sock", "docs/app.sock");
    let e = ask(app.clone()).unwrap_err();
    assert!(e.contains("goes through a symbolic link"), "{e}");
    std::fs::remove_file(&app).unwrap();
    std::fs::rename(&docs, d.join("moved")).unwrap();
    d.link("moved", "docs");
    ask(app).unwrap_err();
}

/// A grant holds the directory it was built for. Whoever opens a path does
/// not: once another is in its place, `check` allows none.
#[test]
fn check_allows_nothing_in_a_directory_that_took_the_place() {
    let d = Dir::new("replaced");
    let docs = d.dir("docs");
    let file = d.file("docs/a");
    let [read, write] = [new().read(&docs).build(), new().write(&docs).build()];
    let ask = |g: &Grant, effect| giong::block_on(g.scope(|| async { check(effect) }));
    let refused = || {
        for (g, effect) in [
            (&read, Effect::read(&file)),
            (&write, Effect::read(&file)),
            (&write, Effect::write(&file)),
        ] {
            let e = ask(g, effect).unwrap_err();
            assert!(is_refusal(&e), "{e}");
            let said = d.short(&e.to_string());
            assert!(
                said.contains("DIR/docs is no longer the directory")
                    || said.contains("goes through a symbolic link"),
                "{e}"
            );
        }
    };
    ask(&write, Effect::write(&file)).unwrap();
    let moved = d.join("moved");
    std::fs::rename(&docs, &moved).unwrap();
    refused();
    d.link("moved", "docs");
    refused();
    std::fs::remove_file(&docs).unwrap();
    d.dir("docs");
    d.file("docs/a");
    refused();
    // giong's own functions go to the one it holds.
    std::fs::write(moved.join("a"), "granted").unwrap();
    let ours = giong::block_on(read.scope(|| fs::read(&file))).unwrap();
    assert_eq!(ours, b"granted");
    // Back in its place.
    std::fs::remove_dir_all(&docs).unwrap();
    std::fs::rename(&moved, &docs).unwrap();
    ask(&write, Effect::write(&file)).unwrap();
}

/// Two grants for the same path, built one outside the other, before and after
/// the directory was replaced: neither gives what the other does not, whichever
/// is the inner one.
#[test]
fn a_directory_that_was_replaced_is_in_no_two_grants() {
    let d = Dir::new("two");
    let (data, sub) = (d.dir("data"), d.dir("data/sub"));
    let (file, deep) = (d.file("data/a"), d.file("data/sub/b"));
    let build = || [new().write(&data).build(), new().write(&sub).build()];
    let old = build();
    let (moved, out) = (d.join("moved"), d.join("out"));
    std::fs::rename(&data, &moved).unwrap();
    d.dir("data/sub");
    for file in [&file, &deep] {
        std::fs::write(file, "new").unwrap();
    }
    let new = build();
    let read = |grants: [&Grant; 2], file: &PathBuf| {
        let work = || async {
            let read = fs::read(file).await;
            let asked = check(Effect::read(file));
            // Beside it, one that nobody has asked about before.
            fs::metadata(file).await.map(drop).and(asked).and(read)
        };
        giong::block_on(grants[0].scope(|| grants[1].scope(work)))
    };
    let refused = |grants, file| {
        let e = read(grants, file).unwrap_err();
        assert!(is_refusal(&e), "{e}");
        e.to_string()
    };
    for (one, other) in [(0, 0), (0, 1), (1, 1)] {
        for grants in [[&old[one], &new[other]], [&new[other], &old[one]]] {
            let said = refused(grants, &deep);
            assert!(
                said.contains("is one directory to a grant in force"),
                "{said}"
            );
            let work = || fs::rename(deep.clone(), out.clone());
            let e = giong::block_on(grants[0].scope(|| grants[1].scope(work)));
            assert!(is_refusal(&e.unwrap_err()));
        }
        // Those that were built for the same one go together.
        for grants in [[&new[one], &new[other]], [&new[other], &new[one]]] {
            assert_eq!(read(grants, &deep).unwrap(), b"new");
        }
    }
    refused([&old[0], &new[0]], &file);
    // The one that is built under another goes with it, wherever that is.
    let inner = giong::block_on(old[0].scope(|| async { self::new().write(&sub).build() }));
    let work = || fs::read(&deep);
    let held = giong::block_on(old[0].scope(|| inner.scope(work)));
    assert_eq!(held.unwrap(), b"data/sub/b");
    // A rule further up in the same grant may give the new one too.
    let wide = self::new().write(&d.0).build();
    assert_eq!(read([&wide, &new[1]], &deep).unwrap(), b"new");
    std::fs::rename(&data, &out).unwrap();
    std::fs::rename(&moved, &data).unwrap();
    assert_eq!(read([&wide, &old[0]], &file).unwrap(), b"data/a");
}

/// A program with the set-user-ID bit runs with the rights of the service for
/// whoever starts it, long after the grant is gone.
#[test]
fn no_file_is_made_with_a_set_id_bit() {
    let d = Dir::new("set-id");
    let work = async {
        let root = Root::new(&d.0).await?;
        let options = |mode| {
            let mut options = OpenOptions::new().write(true);
            options = options.mode(mode);
            options
        };
        for mode in [0o4755, 0o2755, 0o6000] {
            let path = d.join(&format!("{mode:o}"));
            let name = path.file_name().unwrap();
            for made in [
                options(mode).create(true).open(&path).await,
                options(mode).create_new(true).open(&path).await,
                options(mode).create(true).open_in(&root, name).await,
            ] {
                let e = made.unwrap_err();
                assert!(
                    is_refusal(&e) && e.to_string().contains("set-user-ID"),
                    "{e}"
                );
            }
            assert!(!path.exists());
        }
        // The sticky bit gives nobody anything; and a mode is for a file that
        // is made.
        options(0o1755).create(true).open(d.join("a")).await?;
        options(0o4755).open(d.join("a")).await?;
        Ok::<_, io::Error>(())
    };
    giong::block_on(new().write(&d.0).build().scope(|| work)).unwrap();
    let mode = std::fs::metadata(d.join("a")).unwrap().mode();
    assert_eq!(mode & 0o6000, 0);
    // Without a grant it is the program's own business, and the system's:
    // macOS makes no such file by an open.
    let path = d.join("own");
    let options = OpenOptions::new().write(true).create(true).mode(0o4755);
    giong::block_on(options.open(&path)).unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o4000, 0o4000);
}

/// The entry that a companion crate works with: also where the grant may write
/// to a directory above (macOS has no path for the one that is held open), and
/// with a link to elsewhere in the place of that directory.
#[test]
fn an_entry_stays_in_the_directory_that_was_checked() {
    use giong::companion::{Create, EntryAt, Opening};
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let dir = Dir::new("entry");
    let (own, others) = (dir.dir("own"), dir.dir("others"));
    let sorted = |at: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(at)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let at = |path: &str| EntryAt::new(&own.join(path), "make");
    let new = |mode| Opening {
        create: Create::New,
        mode,
        ..Opening::WRITE
    };
    let work = async {
        // Nothing holds it yet, nor may one be made in what is not there.
        assert_eq!(at("a/b").unwrap_err().kind(), io::ErrorKind::NotFound);
        at("a").unwrap().make_dir(0o700).unwrap();
        at("a/b").unwrap().make_dir(0o700).unwrap();
        let again = at("a/b").unwrap().make_dir(0o700).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);

        let file = at("a/b/file").unwrap();
        assert!(!file.exists().unwrap());
        let tmp = file.beside(Path::new("file.new"));
        std::fs::rename(own.join("a"), own.join("moved")).unwrap();
        symlink(&others, own.join("a")).unwrap();
        std::fs::create_dir(others.join("b")).unwrap();

        tmp.open(new(0o600)).unwrap().write_all(b"text").unwrap();
        let there = tmp.open(new(0o600)).unwrap_err();
        assert_eq!(there.kind(), io::ErrorKind::AlreadyExists);
        tmp.rename(&file).unwrap();
        file.sync_dir().unwrap();
        assert!(file.exists().unwrap() && !tmp.exists().unwrap());
        let mut text = String::new();
        let mut open = file.open(Opening::READ).unwrap();
        open.read_to_string(&mut text).unwrap();
        assert_eq!(text, "text");
        let mode = open.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(file.names().unwrap(), ["file"]);

        // What is there under the name can be a link itself.
        symlink(others.join("b"), own.join("moved/b/link")).unwrap();
        let link = file.beside(Path::new("link"));
        assert!(link.exists().unwrap());
        assert!(is_refusal(&link.open(Opening::WRITE).unwrap_err()));
        link.remove().unwrap();
        file.remove().unwrap();
        assert_eq!(file.names().unwrap().len(), 0);
        assert_eq!(file.remove().unwrap_err().kind(), io::ErrorKind::NotFound);
    };
    let grant = Grant::builder("t").files(&own, Access::ReadWrite);
    giong::block_on(grant.build().unwrap().scope(|| work));
    assert_eq!(sorted(&others), ["b"]);
    assert_eq!(sorted(&others.join("b")), [""; 0]);
}

#[cfg(target_os = "linux")]
fn mount(from: &Path, to: &Path, kind: &std::ffi::CStr, flags: libc::c_ulong) -> io::Result<()> {
    let c = |path: &Path| {
        let path = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
        std::ffi::CString::new(path).unwrap()
    };
    let (from, to, data) = (c(from), c(to), std::ptr::null());
    // SAFETY: valid C strings, and no data.
    match unsafe { libc::mount(from.as_ptr(), to.as_ptr(), kind.as_ptr(), flags, data) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Runs `test`, the one that calls this, again in a process with mounts of
/// its own: there this gives a directory with `dirs` in it. `None` in the
/// first process, and where such mounts are not permitted.
#[cfg(target_os = "linux")]
fn own_mounts(test: &str, dirs: &[&str]) -> Option<PathBuf> {
    const CASE: &str = "GIONG_TEST_MOUNTS";
    const NOT_HERE: &str = "mounts of its own are not permitted here";

    let Some(base) = std::env::var_os(CASE) else {
        let d = Dir::new(test);
        for dir in dirs {
            d.dir(dir);
        }
        let me = std::env::current_exe().unwrap();
        let child = std::process::Command::new(me)
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(CASE, &d.0)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{said}");
        if said.contains(NOT_HERE) {
            eprintln!("skipped: {NOT_HERE}");
        }
        return None;
    };
    let private = libc::MS_REC | libc::MS_PRIVATE;
    // SAFETY: takes no pointer. What is mounted from here on, this process
    // alone has, which is this one test.
    let own = match unsafe { libc::unshare(libc::CLONE_NEWNS) } {
        0 => mount(Path::new("none"), Path::new("/"), c"none", private),
        _ => Err(io::Error::last_os_error()),
    };
    if let Err(e) = own {
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        eprintln!("{NOT_HERE}");
        return None;
    }
    Some(base.into())
}

/// On macOS what is on the volume of data has a second path, and most disks
/// take a name in any case: the directory is one all the same.
#[cfg(target_os = "macos")]
#[test]
fn a_directory_with_two_paths_is_one() {
    let d = Dir::new("two-paths");
    d.dir("data/run");
    d.file("data/tool");
    let on_volume = Path::new("/System/Volumes/Data").join(d.0.strip_prefix("/").unwrap());
    let which = |path: &Path| std::fs::metadata(path).map(|there| (there.dev(), there.ino()));
    let here = which(&d.join("data")).unwrap();
    let mut seen = 0;
    for other in [on_volume.join("data"), d.join("DATA")] {
        // A disk can tell the cases apart.
        if which(&other).ok() != Some(here) {
            continue;
        }
        seen += 1;
        let data = || new().write(d.join("data"));
        let named = d.join("data").display().to_string();
        for (grant, why) in [
            (data().read(&other), "it lies in"),
            (data().read(other.join("run")), "it lies in"),
            (
                data().run(other.join("tool")),
                "the same grant may write in",
            ),
            (data().unix(other.join("s")), "the same grant may write in"),
        ] {
            let (e, why) = (grant.wrong(), format!("{why} {named}, "));
            assert!(e.contains(&why), "{e}");
        }
        // The rule is for the path that it has.
        let work = async {
            assert!(is_refusal(&fs::read(other.join("tool")).await.unwrap_err()));
            assert!(is_refusal(&fs::remove_dir(&other).await.unwrap_err()));
            fs::read(d.join("data/tool")).await
        };
        let read = giong::block_on(data().build().scope(|| work));
        assert_eq!(read.unwrap(), b"data/tool");
    }
    assert!(seen > 0, "{on_volume:?}");
}

/// The devices are no rule however they are written, nor is a program that is
/// what this process has open.
#[cfg(target_os = "macos")]
#[test]
fn no_rule_reaches_the_devices() {
    let d = Dir::new("devices");
    let tool = std::fs::File::open(d.file("tool")).unwrap();
    let there = format!("/dev/fd/{}", tool.as_raw_fd());
    let link = d.link(&there, "by-link");
    let shout = there.to_uppercase();
    for program in [Path::new(&there), Path::new(&shout), &link] {
        let why = format!("`run {}`: {}", program.display(), leads_through("/dev"));
        assert_eq!(new().run(program).wrong(), why);
    }
    for dir in ["/dev", "/DEV", "/Dev/fd"] {
        let why = format!("`files {dir} read-only`: {DEVICES}");
        assert_eq!(new().read(dir).wrong(), why);
    }
}

/// A directory that is mounted at two places has two paths and is one: what a
/// rule for the one path gives, work has at the other too.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_with_two_paths_is_one() {
    let dirs = [
        "data/run",
        "again",
        "data/in",
        "srv/run",
        "other",
        "proc",
        "data/a/tmp",
        "opt",
        "other/sub",
        "sub",
    ];
    let Some(base) = own_mounts("a_directory_with_two_paths_is_one", &dirs) else {
        return;
    };
    let at = |path: &str| base.join(path);
    for (from, to) in [("data", "again"), ("srv", "data/in")] {
        mount(&at(from), &at(to), c"none", libc::MS_BIND).unwrap();
    }
    for tool in [
        "data/tool",
        "srv/tool",
        "other/tool",
        "opt/tool",
        "opt/other",
    ] {
        std::fs::write(at(tool), "").unwrap();
    }
    // Single files, as containers have them.
    for (from, to) in [("data/tool", "opt/tool"), ("other/tool", "opt/other")] {
        mount(&at(from), &at(to), c"none", libc::MS_BIND).unwrap();
    }
    let data = || new().write(at("data"));
    let named = at("data").display().to_string();
    for (grant, why) in [
        (data().read(at("again")), "it lies in"),
        (data().read(at("again/run")), "it lies in"),
        (data().read(at("srv/run")), "it lies in"),
        (data().run(at("again/tool")), "the same grant may write in"),
        (data().run(at("srv/tool")), "the same grant may write in"),
        (data().run(at("opt/tool")), "the same grant may write in"),
        (data().unix(at("again/s")), "the same grant may write in"),
        (data().unix(at("srv/run/s")), "the same grant may write in"),
    ] {
        let (e, why) = (grant.wrong(), format!("{why} {named}, "));
        assert!(e.contains(&why), "{e}");
    }
    let e = data().read(at("srv/run")).wrong();
    let then = format!("leave the line out (the work then uses the path that it has in {named}), ");
    assert!(e.contains(&then), "{e}");
    let e = data().read(at("data/in")).wrong();
    assert!(e.contains("leave the line out, or grant"), "{e}");
    let beside = data().read(at("other")).run(at("other/tool"));
    let beside = beside.run(at("opt/other"));
    drop(beside.unix(at("other/s")).build());

    // Also with another file system on the way: `data/a` can be given another
    // name, although that one is mounted in it.
    mount(Path::new("none"), &at("again/a/tmp"), c"tmpfs", 0).unwrap();
    std::fs::write(at("again/a/tmp/tool"), "").unwrap();
    let e = data().run(at("again/a/tmp/tool")).wrong();
    let why = format!("the same grant may write in {named}, ");
    assert!(e.contains(&why), "{e}");
    drop(data().read(at("again/a/tmp")).build());

    // In a `chroot`, whose table of mounts has none for `/`.
    mount(Path::new("none"), &at("proc"), c"proc", 0).unwrap();
    std::os::unix::fs::chroot(&base).unwrap();
    std::env::set_current_dir("/").unwrap();
    let from = Path::new("/other/sub");
    mount(from, Path::new("/sub"), c"none", libc::MS_BIND).unwrap();
    for (dir, path) in [
        ("/data", "/again/tool"),
        ("/data", "/again/run/tool"),
        // What lies in `/other` is mounted elsewhere, one file and one
        // directory, and `/other` itself nowhere.
        ("/other", "/opt/other"),
        ("/other", "/sub/tool"),
    ] {
        std::fs::write(path, "").unwrap();
        let e = new().write(dir).run(path).wrong();
        let why = format!("the same grant may write in {dir}, ");
        assert!(e.contains(&why), "{e}");
    }
    drop(new().write("/data").run("/opt/other").build());
}

/// proc and sysfs give the memory of this process and the settings of the
/// machine: no rule is for a directory with one of them in it. Other mounts
/// are directories like others, and containers mount single files.
#[cfg(target_os = "linux")]
#[test]
fn no_rule_reaches_proc_or_sysfs() {
    // By the name alone, whatever is mounted there: cgroups are, for one.
    for dir in ["/proc", "/proc/sys", "/sys", "/sys/fs/cgroup", "/sys/none"] {
        let (_, top) = dir.split_at(1);
        let top = top.split('/').next().unwrap();
        let e = new().read(dir).wrong();
        let why = format!("`files {dir} read-only`: the files of /{top} give the memory and");
        assert!(e.starts_with(&why), "{e}");
    }
    let fix = "Fix: grant the directories that the work needs, beside that one";
    let dirs = ["with/deep/proc dir", "tmp", "from", "jail/pts", "jail/dev"];
    let Some(base) = own_mounts("no_rule_reaches_proc_or_sysfs", &dirs) else {
        return;
    };
    let (none, base) = (Path::new("none"), &*base);
    let with = &base.join("with");
    let before = new().read(with).build();
    let at = &with.join("deep/proc dir");
    mount(none, at, c"proc", 0).unwrap();
    for dir in [with, &with.join("deep")] {
        let e = new().read(dir).wrong();
        // In quotes, as there is a space in it.
        let why = format!("proc is mounted at {at:?}, whose files");
        assert!(e.contains(&why) && e.ends_with(fix), "{e}");
    }
    assert!(new()
        .read(at)
        .wrong()
        .contains("it is on proc, whose files"));
    // A program there is what somebody runs or has open too.
    let e = new().run(at.join("self/exe")).wrong();
    assert!(
        e.contains("it leads through proc, where the same path"),
        "{e}"
    );
    let (jail, pts) = (&base.join("jail"), &base.join("jail/pts"));
    mount(none, pts, c"devpts", 0).unwrap();
    assert!(new()
        .read(pts)
        .wrong()
        .contains("it is on devpts, whose files"));
    let why = format!("devpts is mounted at {}, whose files", pts.display());
    assert!(new().read(jail).wrong().contains(&why));
    // The devices, which say that they are a tmpfs, by a directory in them:
    // nothing there is opened. (Shown again, not mounted anew: there is one of
    // them, and a mount sets the options of all.)
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let are_here = |line: &str| line.contains(" / /dev ") && line.contains(" - devtmpfs ");
    if table.lines().any(are_here) {
        let dev = &base.join("jail/dev");
        mount(Path::new("/dev"), dev, c"none", libc::MS_BIND).unwrap();
        let on = |dir: &Path| std::fs::metadata(dir).unwrap().dev();
        let there = std::fs::read_dir(dev).unwrap().map(|e| e.unwrap());
        let mut dirs: Vec<_> = there
            .filter(|e| e.file_type().unwrap().is_dir())
            .map(|e| e.path())
            .collect();
        dirs.retain(|dir| on(dir) == on(dev));
        dirs.push(dev.clone());
        for dir in dirs {
            let e = new().read(dir).wrong();
            assert!(e.contains("it is on devtmpfs, whose files"), "{e}");
        }
    }
    // Under a grant that was built before, one says no more than that grant.
    let work = async { Ok::<_, io::Error>(new().read(with.join("deep")).build()) };
    giong::block_on(before.scope(|| work)).unwrap();
    // Beside it, and another kind of mount.
    let (tmp, from) = (&base.join("tmp"), &base.join("from"));
    mount(none, tmp, c"tmpfs", 0).unwrap();
    std::fs::write(tmp.join("a"), "").unwrap();
    std::fs::write(from.join("secret"), "mounted").unwrap();
    mount(&from.join("secret"), &tmp.join("a"), c"none", libc::MS_BIND).unwrap();
    let work = async {
        check(Effect::read(&tmp.join("a")))?;
        fs::read(tmp.join("a")).await
    };
    let read = giong::block_on(new().read(tmp).build().scope(|| work));
    assert_eq!(read.unwrap(), b"mounted");
}
