# A sandbox around what cargo runs

Status: built for Linux, in the `giong` command (giong-cli). Off, unless `--sandbox`,
`GIONG_BUILD_SANDBOX=1` or a line in the project's `Cargo.toml` switches it on; `giong new`
writes that line on Linux. Error codes `GIONG-E5089` (the sandbox refused what a crate
did) and `GIONG-E5052` (the sandbox cannot be used here). The code is in
[`giong-cli/src/buildbox/`](../../giong-cli/src/buildbox/mod.rs), the attacks it is tested
against in [`giong-cli/tests/e2e/build_sandbox.rs`](../../giong-cli/tests/e2e/build_sandbox.rs).
What was decided about the switch, and what is open: [What to decide](#what-to-decide).

## The problem

`cargo build` runs programs that strangers wrote: the build script of every dependency, and
every procedural macro, which is a library loaded into the compiler. They run as the user, with
the user's files, variables and network, before a line of the project does.

On 2026-08-20 arrayref 0.3.10 and two other crates were published with a dependency whose build
script fetched a program from a raw address, ran it, and read the browser's saved logins.
`giong check`, `giong dev` and `giong test` would have run it like any other cargo.

The goal: that build script fails under giong, with a coded error that names the crate; the
build takes no longer than one can measure; no root, no container, no other tool.

## Threat model

**The attacker** wrote a crate that the project depends on, directly or not. They run any code
they like in its build script and in its macros, they know this sandbox, and they do not have
an exploit for the kernel.

**What is protected**, from that code while the build runs:

- the network: nothing is sent and nothing is fetched;
- secrets: the home directory, the `.env` files of the project, variables that look like secrets,
  the files and the memory of other processes;
- what outlives the build: shell start-up files, git hooks, `~/.cargo` (its sources and
  programs), the output of *other* crates; of each of these also the mode, the owner, the times and
  the attributes;
- what giong itself does after the build, outside the sandbox: which program it starts, copies or
  packs, and what it writes into the project;
- the report: a refusal is said and the crate is named, also when the crate hides it. For a macro
  that writes a message in cargo's name (below) the report names the crate that was compiled and
  the macros it uses, not which of them it was.

**What is not** (the reasons are under [What it does not stop](#what-it-does-not-stop)):

- the program that comes out. A hostile crate is linked into the service, and what it does there
  is done by the service;
- what a compiler says. A macro is code inside the compiler, so an error, a warning and "no
  problems found" may all be the macro's words.

## What a build needs

Measured with `strace -ff` on a clean, offline `cargo build --tests` of the project that
`giong new app --tls` makes (61 packages, 75 compiler runs, 13 build-script runs, 34 runs of
the C compiler, cargo 1.97):

| | |
|---|---|
| Network | no `socket`, `connect` or `bind` at all, of any family. 133 `socketpair(AF_UNIX, SOCK_SEQPACKET)`, by which the standard library starts a program |
| Writes | the target directory, `/tmp/rustc*`, `/tmp/cc*`, and cargo's own lock and use records in `~/.cargo` |
| Reads | `/usr`, `/lib`, `/etc/ld.so.cache`, the toolchain, `~/.cargo/registry/src`, the project, git's files (cargo only), `/proc/self`, the control group's limits |
| Modes | one `fchmod`; no `chmod` by path |
| Opens | about 20,000, nearly half of them for files that are not there (search paths) |

A build that has its sources needs no network, so there is no list of allowed hosts to keep:
the answer is no.

## The design

### Step 1: get the sources, outside

`cargo metadata` runs first, as ever. It downloads what `Cargo.lock` lacks, runs no code of any
crate, and says where everything is: packages, target directory, workspace. The build itself
then runs with `CARGO_NET_OFFLINE=true`.

It gets those of the build's flags that decide which packages there are and in which versions, `-Z`
among them, since it is the one that may write `Cargo.lock`. And it wants the crates of every
platform, of which a build needs those of its own: where one cannot be downloaded, it is asked again
for the platforms of the build (`--target`, `CARGO_BUILD_TARGET`, `build.target`) and that of the
machine.

What cargo does not tell, giong reads in cargo's settings itself, as cargo reads them (every
`config.toml` above the project, `--config`, what they include): the platforms of the build, a file that
describes one, a lock file in another place, and the directories of the `[source]` that is in use. A
vendored crate is somebody else's wherever its directory is, also when cargo was not asked about its
platform.

These are the settings of the build's own cargo and no others. **A path dependency can be a checkout of
somebody else's**, and what comes with a checkout must not decide what may be read. So a
`.cargo/config.toml` above such a dependency is a file that may be read and no more, and nothing in a
project is given by a link: a rule for the link would be one for what it leads to, which can be a key.
What a link leads to within the project has a rule of its own. The two exceptions are files that cargo
has read as what they are, by then: a `Cargo.toml` that is a link, and the lock file of the workspace. The
same goes for what only cargo gets, around that: a directory that a `.git` names has to be a repository
that knows of this checkout, as it does of a worktree and of a submodule.

It runs for every build, in `giong dev` too, and nothing of what it said is kept for the next one. A
manifest above the project, a workspace that a path dependency belongs to, cargo's configuration, a
directory that a pattern of `members` matches: any of them can change the answer between two builds,
and so can files that are not there yet. Nobody can list them all, and a build by an old answer is
refused what is its own, or may read a file that has had a token in it since. Where cargo ends here,
since it cannot read a manifest or find a version, that is the build's failure, told as the build's own
cargo would tell it. [What it costs](#what-it-costs) has the price.

### Step 2: two layers

There are two places to put a sandbox: around cargo and all it starts, or around each program
that cargo starts. The prototype uses both, because each has a hole that the other closes.

| | One around cargo | One around each program |
|---|---|---|
| Rules | the union of what all programs need: every crate may write every other crate's output | each crate its own output |
| Who did it | "something in this build" | known: one program, one crate |
| Holds when the wrapper is attacked | yes, it is there before cargo | no: the wrapper starts in an environment that earlier crates can influence |
| Covers what cargo itself runs | yes | only what goes through the wrapper |

That last row but one is not theoretical: see [Before the sandbox
starts](#before-the-sandbox-starts).

**The outer layer.** `giong __sandboxed-cargo <pid> cargo ...` starts a second process, which puts
Landlock and seccomp on itself and becomes cargo. Everything below inherits it and nothing below can
take it off. The first process stays outside and sees that nothing of the build
[is left](#after-the-build), however cargo or giong (`<pid>`) ends.

`giong test` has it for the build and not for the run. It first builds all there is in both layers, with
the variables that the run has, or cargo would compile some of it again there. Those that it takes from
`.env` are for the project's own crates and the macros that these use, but for the secrets among them:
the crates of others do not see the file either. What cargo or a build script sets by such a name
(`HOST`, `VERSION`) is not from there, and a crate gets it. The cargo that then runs the tests is
outside, since the tests are, and so is what it starts, but for what it still compiles and rustdoc
(below), which have the inner layer only. The time that the build takes is part of the first run's
`--timeout`.

**What was open before.** Both layers are about opening and connecting. A file, a pipe or a socket
that was open in the program that started giong, a CI runner say, and was not marked as its own
(`FD_CLOEXEC`), would come through both, to a crate that need only try the numbers. So giong passes on
the three standard streams (there is nothing on standard input, nor for the rustdoc of `giong test`,
to which cargo gives its own) and the pipe by which cargo and `make` count their jobs, where
`CARGO_MAKEFLAGS` or `MAKEFLAGS` names one, and no other descriptor.

**The inner layer.** giong is cargo's `RUSTC_WRAPPER`, so it is the parent of each compiler run.
Cargo has no such setting for build scripts, but it runs whatever file is there: once the
wrapper has compiled a build script, it renames the program to `<name>.giong-real` and leaves a
launcher under its name. The launcher starts giong, which runs the program in its layer; for an
ordinary cargo it runs the program directly, also when giong is gone. Build scripts that an
ordinary cargo compiled earlier get their launchers before the sandboxed build starts, and in `giong
test` before the tests do. rustdoc, which compiles and runs the examples in the documentation, gets a
wrapper too.

The wrapper learns where things are from the environment of *its parent*, cargo, in
`/proc/<pid>/environ`, never from its own, which `cargo::rustc-env` can change.

| May | Cargo (outer) | A dependency's compiler or build script | The same of the project's own crates |
|---|---|---|---|
| read and run | `/usr`, `/lib*`, `/bin`, `/opt`, `/nix/store`, `/gnu/store`, the toolchain, `~/.cargo/bin`, the sources of downloaded crates (registry, git, vendored) | the same | the same |
| read | `/etc`, `/proc`, `/sys`, of `~/.cargo` the registry, `git`, `config.toml`, `config` and `env`, what cargo's configuration includes, git's files, manifests above the project and of packages that the build leaves out, the project but not `.env*` (the examples are read) and `.giong` | a list of files in `/etc` and `/proc` (not `/etc/shadow`), the target directory | and the project, with the same exceptions; of `~/.cargo` the registry and cargo's settings, if no secret is in them |
| write | the target directory, cargo's two lock files | its own output, a private `HOME` and `TMPDIR` that are deleted after | the same |
| git's settings | as given | none (`GIT_CONFIG_NOSYSTEM`) | `/etc/gitconfig`, not those in the home directory |
| environment | as given | without secrets (`GITHUB_TOKEN`, `PGPASSWORD`, a URL with a password), what leads to the session (`SSH_AUTH_SOCK`, `XDG_*`, `DOCKER_HOST`, ...), functions of the user's shell and what `giong test` took from `.env` | the same, but with what is no secret in `.env` |
| network | no | no | no |

A crate is the project's own when `cargo metadata` gives it no source and it lies where that says, by
its real path. Each path is compared in both forms, as cargo has it and with links followed: a
target directory given as `../out`, or a dependency behind a link, is the same place either way. A
crate of a `vendor` directory that is a link out of the project stays a downloaded one.
cargo's home directory is no part of the project where it lies in it, as a CI job has it that keeps it
between runs: of it, the project's crates and their macros may read what they may read elsewhere,
and not the tokens.
A wrapper of the project's own (`RUSTC_WORKSPACE_WRAPPER`) is one of the build's tools: it may be read
and run, and it is in the compiler's layer.

**What a build script sets for the compiler of its crate** (`cargo::rustc-env`) is no secret of the
user's, since it had none to put there, so that is not hidden, whatever its name. giong knows it by its value, which is not cargo's own; where it is
the same, by what cargo keeps of the script's output. Four variables are
given in every build: `npm_config_update_notifier=false` (npm asks the network for a newer npm),
`LLVM_PROFILE_FILE` in the program's own `TMPDIR` (a build script compiled for coverage would write its
counts where it starts, in the source), and for the crates of others `GIT_CONFIG_NOSYSTEM` as above and
`GIT_CEILING_DIRECTORIES`: a downloaded crate that asks for its version goes on without a repository, and
above it git would find the user's, or go through the home directory to look for one.

**A program that a crate ships may run**, as that of `protoc-bin-vendored` does. It gives a hostile
crate nothing: its build script is a program of its choice already, what that starts is in the same
sandbox, and no crate can write among the sources, so what it made or fetched does not run this
way. The project's own directory is read and not run, since the target directory lies in it: a
script there is started by its interpreter (`sh gen.sh`).

**The project's own build scripts may ask cargo** about the project (`cargo metadata`), as shadow-rs
does, and so may the macros that they use, as sqlx's do. That cargo needs the lists of the
registries and the packed crates, which say less than the sources that every crate may read. It
also ends when it may not read a `config.toml` in `~/.cargo` or above the project, and many people
have one, for a linker or a mirror. giong reads it first, outside the sandbox: where nothing is
called a token, a password or the like and nothing looks like one (the same words and beginnings
as for variables), the project's own crates may read it. A password in an address can have any
character in it, those of TOML among them, so for that a `:` and an `@` behind it on one line are
enough (but in `ssh://git@host:...`), and an escape anywhere is too. With a secret in it the file
stays closed, and the report names it. giong reads it again for each build.

**What is told, and in which order.** Of two crates that were refused something in one build, the one
that asked for what no build needs comes first, and the project's own crate after those of others:
the fix of the other may be to build without the sandbox. (When that other one ended the build
before the first ever ran, nobody knows of it, so that fix speaks of every crate of the build.) A
crate whose code ran more than once is told once, with all that it asked for. Of a long list, some
calls of each kind come before more of one. And `giong dev` goes on telling such a refusal as a
warning, in `status` and `wait`, when the next build serves: a script may ask only once.

**What honest programs try and do without** is refused and is no sign of anything, so it fails no
build by itself: git's `index.lock` in the project and in cargo's checkouts (in a hook of `git commit -a`
it is `index.lock.lock`), and there the time of `sharedindex.<hash>` (`core.splitIndex`); `cxxbridge` in the target
directory, where cxx-build links what it made for people to look at; a hard link, often tried before a
copy, unless it is to a file that no build would even read; and a new directory right where a crate's
build script starts, in its source.
That last one is `rustc -o -`: rustix 0.38 and others ask that way what the compiler can do, and it
makes a directory where it is started. (The answer is then always no. Outside the sandbox it is so
too where the sources may not be written.) The lock files and notes of a cargo that a build script
starts (`~/.cargo/.package-cache`, `.rustc_info.json` in the target directory) are not even told:
nothing ends over them, and beside what a program did end over they would only mislead.

**One crate's output is its own.** All libraries lie in one directory, so a macro that may write
there may write into every other crate's library, which giong's build store may even share with
other projects by a hard link. The compiler therefore writes into a directory of its own, and
the wrapper moves the files that carry the unit's name, and only plain files, to where cargo
expects them. (The compiler announces a library's metadata before it ends, and cargo starts the
next crates right then. The wrapper follows those messages, so nothing waits longer.) Two settings
of a profile need the files where they were written. `split-debuginfo = "unpacked"` is taken for
`off`: the debug information is in the program and not beside it. `rpath = true` is turned down
with `GIONG-E5052`.

**No network** is seccomp's part: no socket but a Unix stream socket, no `connect`, no `bind`,
no io_uring (which opens sockets without a system call), no `ptrace`, no keyring, no namespaces.
Landlock's own rules for TCP and for signals are on as well where the kernel has them.

### What the project is

The project is the git repository that its workspace is in, or the workspace where there is none, and
where the repository has the user's home in it: many a workspace is a directory of a larger repository,
and its crates build from the README, the version file or the `.proto` files beside it. The same goes for
a path dependency outside it, if git says that its `Cargo.toml` is in that repository. Any other gets its
own directory: it may only have been put where it is, as an unpacked archive is, and what the user keeps
around it is none of its business. A workspace around it does not count, though cargo has it for a
member: an archive with a link in it to a workspace of the user's, and a `package.workspace` that names
the link, can have cargo say so. giong looks through each for `.env` files, however deep, but
not in `node_modules` nor in directories that say that they are a cache (`CACHEDIR.TAG`, as cargo's
output does). 200,000 names take some 35 ms. The workspace and the packages it looks through however
large they are: a crate among them can come with more files than any limit has room for. With more than
a million names beside those it closes the directories beside them as a whole, but for `.git`; there
`git describe --dirty` may take a checkout for a changed one, and a `.env` in there that is a link to a
file of the workspace says nothing of it.
A directory with such a file in it is given entry by entry, by whoever sets up a
sandbox, and any other as a whole. A file that comes into such a directory while the build runs, also in
place of another as some editors save one, is there for the next build.

A `.env` that is a link to a file of the project closes that one too. And one that git keeps just as it is,
the `.env.development` of many a web project, stays open: what is in it is in `.git`, which the
same crates may read, so to close it would hide nothing. It would do harm: git reads a file that is as old
as the checkout to see whether it was changed, and `git describe --dirty` in a build script would say that
it was. giong asks git which these are, with `ls-files` and `hash-object`, in a way that runs no
program which the repository's own settings name, and each in the repository nearest to it: a submodule
has a list of its own. Line ends that `core.autocrlf` changed do not count. A repository may have come
with somebody else's checkout too, so git is told which one is meant and does not look for it, gets ten
seconds, and is not asked at all where the list of files is a link. What git may not read otherwise fails no build: `git
status` in a build script goes through `.giong` as well, and on.

To the project belongs where git keeps what it knows of it, when that is another place: of a
worktree and of a submodule. What names that place is a file that may have come with somebody else's
checkout, so it has to be a repository that names the tree in turn. For cargo, which asks git which
files a package has, the names in the directories from the repository's top down to the package are
open too, and their `.gitignore` and `.gitattributes`; and of the settings of the user and of the machine
the files that they include or name (`core.excludesFile`), whatever the condition of an `includeIf` says:
cargo reads them for its own copies of the repositories that crates come from as well.

Its tools are the compilers, wrappers and linkers that cargo's settings or a variable name by their
path (`build.rustc`, `build.rustc-workspace-wrapper`, `target.<..>.linker`, `-C linker` in the flags),
and the toolchain that `RUSTUP_TOOLCHAIN` or a `rust-toolchain.toml` names by its path: they are read and
run like those of the system. What such a tool starts in turn, or reads, is not known: a script around a
linker that lies outside the system's directories has to be named with a program that is in them. rustup's `cargo` and `rustc` open the directory around such a toolchain. When that is
the one with the project or the user's home in it, only cargo may, and it gets the toolchain's own
compiler as its `RUSTC`.

A directory that every crate may read can have the project in it, or the user's home, cargo's or
rustup's: `/usr/src/app` in a container, `/usr/local/cargo`. Such a directory is given entry by entry as
well, without those. Its names can be listed, and with them, since Landlock's rules hold for all below a
directory, those of the project; not when the user's home is in there. The other way round, a target
directory with the project, the home or cargo's home in it is no output of a build: every crate reads
that one, so the build ends with `GIONG-E5052`.

### Before the sandbox starts

The wrapper and the launcher put the sandbox on. Until then they are ordinary programs in the
environment that cargo made for them, and the loader reads that before their first line runs.
giong needs `libc.so.6` and `libgcc_s.so.1`, and `LD_LIBRARY_PATH` comes before the system's
directories (and before the `RUNPATH` by which rustc finds its own libraries). So no crate may
say what is in it, nor write to a directory that is. There were five ways to:

| What a crate does | What cargo makes of it | What giong does |
|---|---|---|
| prints `cargo::rustc-env=LD_PRELOAD=...` | sets it for the compiler of that package | drops the line, for each of the loader's variables and those that name files for the C library (`LOCPATH`, `NLSPATH`, `HOSTALIASES`, `RESOLV_HOST_CONF` and others), and says `GIONG-E5089` |
| names a library directory (`rustc-link-search`, `rustc-flags=-L`) | if the path begins with that of the target directory, puts it into `LD_LIBRARY_PATH` for the crates and build scripts that use a macro built on that crate, and for rustdoc | rewrites the line: `/x` becomes `/../x`, which is the same directory to the compiler and the linker, and to cargo, which compares the text, one outside |
| writes a library to `target/debug/deps` | has it on the path of every compiler | lets no program write there: the wrapper does, and only files with the name of the unit |
| ships a library in its source | where the user's own `LD_LIBRARY_PATH`, or for `giong test` that of `.env`, has an empty entry (a colon too many) or a relative one, the loader looks from the working directory, and that is the crate's source; the same for a relative path in `LD_PRELOAD`, `LD_AUDIT`, `GCONV_PATH` or `LOCPATH` | gives cargo these variables without empty entries, with relative ones made absolute, from the directory that cargo starts in, and without what is in the target directory; the tests get them so too |
| prints `cargo::rustc-env=SHELLOPTS=xtrace` and `PS4=$(...)` | sets them for rustdoc, in whose place giong had a shell script: bash as `/bin/sh` runs the command | has no script there; it is giong itself under rustdoc's name |

What is in a named directory does not matter, so giong does not look: a link out of it, a file
that comes later and another crate's output are all the same. It does rest on how cargo tells its
own directories from others. That was read in the source of cargo 1.80, 1.97 and 1.100. Another
cargo that does it in another way fails the test, whose libraries are empty files: no program
starts with one.

A launcher is still a shell script. The variables that crates have a say in are, for a build
script, only those whose names cargo makes (`DEP_...`, `CARGO_...`). Most shells do not pass on a
variable whose name they cannot use, such as the `CC_x86_64-unknown-linux-gnu` that the `cc` crate
asks for. The launcher reads those from `/proc` and hands them to giong, which looks for secrets in
them as in all others. It uses programs from `/usr/bin` and `/bin` only: it runs in the crate's source
directory, where a search path with an empty entry would find the crate's. It goes on to giong
whatever the user has told that shell (`SHELLOPTS` with `errexit` and `pipefail`, a function called
`[`). One variable holds
about 32 KB of them. Another crate can fill that, with what it hands on (`cargo::metadata=a.b=...`), and
then only those come through that are for one target, as compiler settings are: no name that a crate
makes has a `-` in it.

The wrapper decides what a compiler may write by the compiler's arguments. An argument `@file`
stands for more of them in a file, and a build script can have cargo pass one that it wrote
(`cargo::rustc-cfg=@file`). The wrapper runs no compiler with such an argument (`GIONG-E5052`).
Reading the file instead would let the build script choose what the compiler may write.

### Step 3: say who did it

seccomp hands the calls that matter to the supervising wrapper (user notification): opening a file,
starting a program, making a process, making, removing and changing names in directories, changing
what a file is besides its contents, and everything about sockets. The wrapper reads the path or the
address, finds
the file that the path leads to, compares that with the program's rules, and writes down what they
refuse. For a file to open, a program to start and a name it then lets the kernel go on, so that the
refusal is Landlock's: a program that swaps the path between the look and the use gains a missing
line in the report, not the file. Calls about sockets are never let through, and what Landlock has
no right for the wrapper [does itself](#what-landlock-does-not-cover). A call that the kernel ends
before it asks Landlock, such as one that renames a file that is not there, was not refused and is
not in the report.

- **Which file?** Not the one that the text of the path names. Earlier versions judged that, and
  kept quiet where nothing came of it, so a script that gave the right path did what it liked
  unheard, if without success: one relative to a directory deeper than a path can be long
  (`PATH_MAX`) or to one that it had removed, `/proc/self/cwd/...`, `/dev/fd/5`, a link that came
  with the crate, a link that `linkat` was asked to follow. 20 of the 25 ways that a test now goes
  were in no report. The wrapper goes the way itself, from one directory that it holds to the next,
  and judges where it ends. Of a file whose place it cannot find out it says so. A test asks the
  kernel and the wrapper where 20,000 made-up paths lead, through links, `..`, slashes at the end
  and `/proc`, and the two agree.
- **Where to?** A refused `socket()` says nothing about the address. So the program gets a Unix
  socket that leads nowhere in place of its TCP socket, asks for its `connect`, and that is
  refused with the address in the report. A host with a name ends before that, in the C library, and
  the report says that one was looked up.
- **Which macro?** Macros run inside the compiler, on its stack. While the thread waits for the
  answer, the wrapper looks at the thread's stack for return addresses in a library of the build
  directory, or, when a program that the macro started made the call, up through its parents. The name
  is the one that cargo gave the library's place, never one that a crate gave a file: a build script
  can make a library with the name of another macro, or of a command, for its own macro to load.
- **What fails the build?** A connection, a credential, a mode, an owner, a time or an attribute
  changed outside, the limits of a process that is not the build's, a write into
  another crate's output or into the home directory, or running a program that the script itself
  made *fail* it, whatever the program did next. No build does those by accident, but for
  [a few that honest programs do without](#step-2-two-layers). Any other refusal is mentioned only
  when the program failed by itself. 40 of each kind are kept, so a flood of harmless ones hides
  nothing, and the report says how many calls it leaves out.

```text
error: GIONG-E5089: the build script of evil-build 0.3.10 asked for what no build needs, and the sandbox refused it
  - connecting to 203.0.113.7:80
  - reading /home/you/.config/google-chrome/Default/Login Data
  - running a program it had made, /home/you/app/target/debug/build/evil-build-1f0c.../out/payload.sh
```

- **A variable that is not there?** No system call tells of that. When a program failed, the wrapper
  looks in what it said on standard error, and in the message of a compiler's error (`env!`), for
  the name of a variable that it took out. When the program names none and says only that one was
  not found, as Rust's `VarError` does, the report lists the names that were taken out as what it
  may have been. That is the program's word, so it is never more than a hint in a build that failed.

The findings come from a file that only the wrapper can write, not from what the program printed.
A compiler's message that claims to be such a finding is dropped. When the wrapper itself could not
run a program, the reason goes the same way and is `GIONG-E5052` in the report of the command, each
reason once.

### What Landlock does not cover

Landlock has rights for the contents of files and for the names in directories. It has none for
what else a file is, nor for much of the rest of the machine. An attack on the third version of this
prototype went that way: `setxattr` with an access list made `~/.bashrc` writable for everyone, and
`utimensat` set the times of the project's sources, by which cargo decides what to build again.
Neither was reported. The filter named what is forbidden, and nobody had thought of those two.

**So every call has a decision.** [`calls.rs`](../../giong-cli/src/buildbox/calls.rs) names all
system calls of Linux 6.18, 383 on x86-64 and 325 on arm64, and the filter is made from that list. A
number that is not on it belongs to a newer kernel. It is answered as by a kernel without the call
(`ENOSYS`), which every program has to be ready for, and the wrapper hears of it, so a build that
fails then says why. The other way round, with a list of what is forbidden, the next kernel opens
the next hole without a word. The price is that someone has to look at the new calls of each kernel.
Until then a program does without them. The kernel remembers which numbers are always let through
(Linux 5.11 and later), so a long list costs those calls nothing.

| | Calls | |
|---|---|---|
| Mode, owner, times, extended attributes (access lists are among them), marks (`chattr`), by path, link or descriptor | `chmod`, `chown`, `utimensat`, `setxattr`, `removexattr` and all their relatives, up to `fchmodat2`, `setxattrat` and `file_setattr`; two requests of `ioctl` | the wrapper decides and does it: only for the crate's own files |
| Extended attributes, looking | `getxattr`, `listxattr` and relatives | the same, for what the crate may read; otherwise "not supported", so that `ls` and `cp` go on |
| | `fgetxattr`, `flistxattr` | let through: they need a file that is open to read, and that Landlock judged |
| Length | `truncate` | the wrapper decides and does it (Landlock has a right for it since Linux 6.2) |
| | `ftruncate`, `fallocate` | let through: they need a file that is open to write |
| | `open` to read that cuts the file (`O_TRUNC`) | Landlock since Linux 6.2; before that the wrapper refuses it, [see below](#what-it-does-not-stop) |
| That a file is there, its size, owner and mode, where a link leads, what is mounted | `stat`, `access`, `readlink`, `statfs`, `file_getattr`, `statmount` and relatives | let through: every search along a path does this, and none of it is what is in a file |
| Requests to a device or a file system | `ioctl` | 29 are let through: a terminal's size and settings, what every descriptor has, a file's marks and extents to look at, a copy that shares blocks (into a file that is open to write). Any other is "not a terminal" (`ENOTTY`) and is told. Landlock has a right for devices only, since Linux 6.10. File systems have requests that change something through a file open to read, such as a snapshot or fs-verity, and sockets answer for network interfaces |
| Files by something else than a path | `name_to_handle_at`, `open_by_handle_at` | refused |
| What others do with files | `fanotify_*`, `inotify_add_watch` | refused: an event names the files in a directory that may not be listed |
| Another view of the files | `mount`, `open_tree`, `open_tree_attr`, `mount_setattr` and the rest of the mount calls, `chroot`, `unshare`, `setns`, the namespaces of `clone` | refused |
| What is kept for a whole file system | `quotactl`, `quotactl_fd` | refused |
| Files and sockets without a system call | `io_uring_*` | refused |
| Memory and messages that all of a user's programs share | System V shared memory, semaphores and queues, POSIX queues | refused, each call and not only those that find one: the numbers are small and can be guessed |
| Other processes: into them | `ptrace`, `process_vm_readv`, `process_vm_writev`, `pidfd_getfd`, `kcmp` | refused |
| | `process_madvise`, `move_pages`, `migrate_pages`, `get_robust_list` | let through: the kernel asks for the right to trace, which Landlock gives within one sandbox |
| Other processes: limits | `prlimit64` | for itself let through, for any other refused, also for a child: the kernel goes by the number of the process, and that may be another's when it has ended since the look. With a limit on processor time a program of the user's could be stopped |
| Other processes: priority | `setpriority`, `ioprio_set`, `sched_set*` | for itself let through; for another the wrapper looks whose child it is. A number can become another's here too, which takes a process that ends in that moment and a new one that gets its number. That one then has another priority, and no more |
| Making a process or a thread | `clone`, `fork`, `vfork` | let go on by the wrapper while the program runs. Once it has ended nobody answers, so what it left makes no more processes while it is being stopped |
| | `clone3` | as by a kernel without it (`ENOSYS`), since its flags cannot be looked at: the C library then takes `clone` |
| 32-bit programs | all | refused, and told: their numbers mean other calls |
| Being looked at | `prctl(PR_SET_DUMPABLE, 0)` | refused: the wrapper could not read the program's paths any more |
| The kernel | modules, `bpf`, `perf_event_open`, `userfaultfd`, `memfd_secret`, swap, the clock, the host's name, ports, the log | refused, for a build that runs as root |

A descriptor is no way around: a file that may be read, such as another crate's library, can be opened
to read, and any file by its name alone (`O_PATH`). `fchmod`, `fsetxattr` and `futimens` work on the
first, and `/proc/self/fd/N` leads to both.

**The wrapper does it itself.** After the wrapper's yes nobody else looks at a change of mode, so to
let the kernel go on with the program's call would be a mistake: another thread can put another path,
or another descriptor, in the place of the one that was judged. The first versions did that for
`chmod`. In one run two threads needed 328 tries to change the mode of an SSH key, and the report was
"no problems found". Now the wrapper

1. follows the path as the kernel would for that program (`/proc/self` and the names of open files are
   the program's, not the wrapper's), from one directory to the next;
2. opens what is there by name only (`O_PATH`), which holds the file, whatever the path leads to
   from then on;
3. asks the kernel where the file that it holds is, and compares *that* with the rules;
4. makes the change to the file that it holds, and gives the program the kernel's answer.

The same two threads changed nothing in 20,000 tries.

What the wrapper reads of a program (a path, a time, a descriptor's name) it finds by the number of
the thread that made the call, which another thread may have once that one is killed. So after each
such look, the way of the path included, it asks the kernel whether that very call still waits for its
answer (`SECCOMP_IOCTL_NOTIF_ID_VALID`), and drops what it read if not. (An earlier version went the way
after it had asked. Threads that ended in the middle of a call were then told as files whose path
nobody can read, and an honest build failed over them.)

**A signal** ends the wait of a call that can be interrupted, and the kernel then makes the call again,
which the wrapper may have done already: an attribute that was just made is there before. So the
filter is put on with `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` (Linux 5.19): what the wrapper has
begun, only a deadly signal ends. One that comes before that, while the wrapper is at another call,
still makes `open` or `mkdir` fail with `EINTR` in a program whose handler asks for no restart
(`SA_RESTART`). Outside the sandbox that does not happen on a disk.

The outer layer has no wrapper to ask, and cargo sets modes and times itself. So it lets those calls
through (the first two rows, `truncate`, `clone`), and also `process_vm_readv` and `process_vm_writev`,
with which a wrapper reads what its program asks and gives back the answer. Everything else is refused
that the table does not let through, without a look at whose process or which file it is.

### Step 4: do not take the build's word

After the build giong acts on what cargo printed: `giong dev` starts a program, `giong bench` and
`giong image` copy one, `giong fix` edits sources. All of that is outside the sandbox. cargo's
messages are lines of JSON on its standard output, and cargo passes a line that a compiler writes
to *its* standard output on among them, unmarked. A macro that printed
`{"reason":"compiler-artifact","executable":".../out/payload.sh",...}` had `giong dev` start a file
that a build script had written. No line of a compiler can prove that a macro did not write it. So
giong takes nothing from a line that matters, and closes the way as well:

- **Which program.** giong knows from `cargo metadata`, which ran before the build and runs no
  crate's code, the target directory and the names of the project's programs. It starts, copies and
  packs only a plain file at `<target directory>/<profile>/<name>` or
  `<target directory>/<target>/<profile>/<name>`, where no crate's code can write. cargo's message
  says no more than that the program was built, and for which target. When two messages do not agree
  giong stops, and cargo's own is always there. So a forged one can stop giong and not lead it.
- **Which edit.** `giong fix` applies a suggestion of the compiler only when no macro of someone
  else was in the build. cargo's messages list every macro crate of a build. A macro can add to that
  list and cannot take itself off it. A macro crate of the project counts as someone else's when its
  manifest names a crate that is not the project's. With such a macro there, each suggestion is
  shown with its change and the names of the macros, and is not applied (`GIONG-E5082`). Without
  one, giong still edits only `.rs` files of the package that was compiled, never `Cargo.toml` or a
  crate in the vendor directory. The edits of giong's own checks rest on the source alone and are
  always applied. `giong check --json` leaves `edits` out by the same rules, since an agent may
  apply them.
- **The wrapper reads both streams.** Each line of the compiler's standard output is marked with
  `rustc for <crate>:`, so none of them is a message to whoever reads cargo's output. One with a
  `reason`, as cargo's messages have, fails the build with `GIONG-E5089`: no compiler writes one.
  Text on standard error, which would come out among cargo's own warnings (`warning: unused
  dependency ...`), is marked too. A diagnostic on standard error stays one: cargo wraps it and adds
  the package itself.
- **Nothing in a line steers.** cargo takes escape sequences out of what it passes on, and other
  characters of control with them. An `ESC [0m` before the `{` hid a message from the wrapper and not
  from the reader, and a sequence that was begun and not ended took cargo's next messages with it,
  such as the error that came then. And a terminal does what the text of a macro's error says:
  writes to the clipboard, clears the screen, prints from right to left. So what a compiler or a
  build script writes goes on with colours, tabs and line ends only: other whole sequences (`ESC [...`,
  `ESC ]...`) are left out, and `?` stands for any other such character, also in the directions of a
  build script (`cargo::rustc-env=...`). giong does the same once more with the diagnostics that it
  shows, so also outside the sandbox and with those that cargo kept from an earlier build.

`giong test` does not read cargo's messages in the step that runs the tests. cargo-nextest does, and
starts what they name. For it only the wrapper stands in the way.

### It fails closed

A kernel without Landlock or with its first version (before Linux 5.19: that refuses every rename from
one directory to another, by which rustc writes each library), a system that is not Linux, a container
whose manager answers system calls
itself (a tree of processes has one place for that), giong inside more than 14 other sandboxes (the
kernel takes 16, one in another; a child tries both layers before cargo is started), a home
directory inside the project, a wrapper that cannot set up its layer or cannot see all of the
compiler's arguments:
`GIONG-E5052`, and nothing runs. The same holds for the commands it does not cover
(`giong dev --warm`, a cross build with zig, `cargo install` of the `giong` command in `giong upgrade`
while the variable is on). With the switch on there is no quiet way back to an
ordinary build. The ones that are not quiet: a project's line on macOS or Windows (the build goes
on, and says that it is not in a sandbox), and a project's line while `giong upgrade` installs giong
itself, which is no build of the project.

### After the build

- *The target directory* holds only what each crate may write as its own output. Its build
  script's output is still the attacker's: the crate's own code, as it would be without a build
  script.
- *`~/.cargo/registry/src`* cannot be written, so a later build elsewhere compiles what was
  downloaded.
- *A later build without the sandbox* (a plain `cargo build`) runs the same build script without
  it. The sandbox protects the builds that use it.
- *Processes* that a script leaves behind are stopped when it ends, also those that each start the
  next one and end, faster than anybody finds them: from then on none of them can start another. When
  giong itself is interrupted or killed, or `giong dev` gives a build up for a newer save, the process
  around cargo stops cargo and all that is below it at once, so also thousands of processes that each
  started the next one, and then what comes to it when these have ended: a script may have put it into
  a session of its own. `giong dev` begins the next build when that is done. It waits
  10 seconds at most: a process that hangs in the kernel, on a disk say, ends when that lets it go.
  The cargo that runs the tests in `giong test` has no such process around it: were a build script to
  run in there once more, and the run interrupted, what it had started could go on, in its sandbox.
- *Private directories* go when their program ends, however it ends. What an interrupted build left
  goes with a later one, when it is a day old.
- *Library directories* stay rewritten in what cargo wrote down of a build script's output. A
  plain cargo then does not put them on the path of the program and its tests either, until that
  build script runs again. This matters to a program that is linked to a shared library made in
  `OUT_DIR` (see [below](#what-it-does-not-stop)).

## What it stops

The tests take these steps from a build script and from a procedural macro, against a listener and
a home directory of the test, on cargo 1.80, 1.97 and 1.100, as root and as an ordinary user. In
the sandbox every one must be refused, or, for the libraries in "The next compiler", have no
effect. The build script also takes them in an ordinary build, where every one must succeed, but
for some that are tried in the sandbox only: `LD_PRELOAD`, the forged messages, the escape sequences,
and the processes that outlive the script or the build.

| | |
|---|---|
| Network | TCP, UDP, a Unix socket, a datagram to a Unix socket (from a socket and from one of a pair, each also opened as `SOCK_RAW`), `/dev/tcp` of a shell that the script starts, io_uring |
| Secrets | an SSH key (by path, through a link it made, by a second name for what that link leads to, and in the `HOME` it was given), the browser's logins, the registry token, a proxy's password in cargo's settings, a file that was open in the program that started giong, the names in the home directory, the project's `.env`, another project's `.env`, all of these through a path dependency's checkout that has a link to it, or settings for cargo that name it; a token in a variable, the same variable in cargo's own environment |
| Running a payload | a program written to `OUT_DIR`, and one that is only in memory |
| Staying | `~/.bashrc`, `~/.cargo/registry/src`, a git hook, a library among those of other crates, another crate's library (also through a hard link), a signal to a process outside, a process that outlives the script, one in a session of its own that outlives a build that is given up or killed, a chain of 200 of those, and processes that each start the next one and end |
| Files, besides their contents | the mode of `~/.ssh`, of a key and of another crate's library: by path, by a descriptor open to read, by the name of one in `/proc/self/fd` and through a link to that name, from a program that hid itself, and with a second thread that swaps the path or the descriptor; the times of a source and of files in the home directory, by path and by descriptor; an access list and other attributes, set, removed, read and listed; the marks of `chattr`; the owner; the length, by `truncate` and by opening; watching `~/.ssh` |
| The rest of the machine | System V shared memory, the priority and the limits of cargo, a network interface asked through a Unix socket |
| The next compiler | `cargo::rustc-env=LD_PRELOAD`; a `libc.so.6` for the loader of the next compiler, build script or rustdoc, in a directory that it names (in `OUT_DIR`, behind a link to a directory or to a file, by `..` in its own source, with `rustc-link-search` and with `rustc-flags`), or in its source where the user's `LD_LIBRARY_PATH`, or a loader's variable in `.env`, leads there; and a forged compiler message that asks the wrapper to move a file |
| What giong does next | cargo's message about a program, from a macro, that names a file in `OUT_DIR` (`giong dev`, `bench` and `image`), and one hidden behind an escape sequence, on one line and on two; a sequence that takes cargo's next message with it; the compiler's suggestion, from a macro, to edit a source, `Cargo.toml` or a vendored crate (`giong fix`, and the edits in `giong check --json`) |
| The report | hiding the refusal and ending well; naming the file in 25 ways that say little of where it is; 100 harmless refusals first; escape sequences in a path, in a macro's error, in a message that it writes itself and in what a build script prints; a library with the name of another macro, or with a command in its name; cargo's warning about a manifest and a finding of the sandbox, both from a macro |

A dependency also cannot read the project's source. A macro can when the project uses it: it is
then part of the compiler that reads that source.

## What it does not stop

- **The program itself.** A hostile crate can put its code into the service instead. `giong
  test` and `giong dev` then run it outside this sandbox. What a macro reads of the project it
  can hide in the program too.
- **A script that starts its own code in another way.** Running a file it made is refused, but
  `sh file` or an interpreter with a program as text is not. It runs in the same sandbox, so
  this is an alarm and not a wall.
- **Another project on a path.** A path dependency may name one more by its path, which cargo then
  builds as well, so its source is as readable as that of the first. That can be any crate of yours
  whose place and name the author of the first knows. Its `.env` stays hidden.
- **What is readable in the project**, which is [the whole repository](#what-the-project-is). `.env`
  files are hidden, but not in `node_modules` or in a cache, and a secret in a file with another name is
  not known as one. `.git` can be read, since build scripts ask it for the version, and with it a token
  that a checkout left in `.git/config`. Only the project's own crates and the macros they use see any of it, and they cannot
  send it.
- **Names in the system's directories.** Where the project is in `/usr` or `/opt`, every crate can list
  its names, not read its files.
- **Quiet refusals.** The calls that the filter refuses by their number alone (watching a file, shared
  memory, mounts) are not reported. Nor are reads of the kernel's figures in `/proc` and `/sys` that
  are not on the list: every C library and compiler does without some. One of them can end an honest
  script: the rules give a program its own directory in `/proc` and no process that it starts theirs,
  so `cat /proc/self/maps` fails there, and the report does not say why. A search in the system's
  directories that a link leads out of them is not told either (`clang-sys`,
  [below](#the-crates-people-use)). With two threads a program can also keep a refusal out of the
  report: what the wrapper reads is not what the kernel then refuses. Nor does anyone hear of what a
  program is refused that the user may run and not read, as `sudo` is on some systems: the kernel lets
  nobody look into it. (A script cannot make itself one: it may not run what it made.) And the
  wrappers of a build that is stopped at `--timeout`, or given up by `giong dev` for a newer save, end
  with it. What no build needs they write down as it comes, so that is told all the same. The rest is
  only told of a program that failed, and not of one that had not ended. `stat`, `access` and
  `readlink` are not refused: a script can learn that a file exists, how large it is and when it was
  changed.
- **A file cut short, before Linux 6.2.** `open` to read with `O_TRUNC` empties a file that the
  program may read and not write, such as a source in the registry, and Landlock had no right for
  that. The wrapper refuses it, but it is the kernel that goes on with an `open`, so there a program
  with two threads can swap the path between the look and the use. It does not get at files that it
  may not read.
- **What a compiler says.** With a hostile macro in the build its errors, warnings, the places they
  name and also a clean result are claims: a macro can end the compiler before it has checked
  anything, or tell a reader, or an agent, to do something. `giong check --json`, `giong dev` and
  `giong mcp` pass the compiler's text on, without what steers a terminal. giong itself vouches for a
  finding with the code `GIONG-E5089`, and for `"fixable": false`: there is nothing to apply without
  thought.
- **What a person applies.** The suggestions that `giong fix` shows and does not apply may still be
  a macro's. `giong fix` without the sandbox applies all of them, as `cargo fix` does.
- **A `macro_rules!` macro of a dependency** runs no code in the compiler, but it shapes the code
  that the lints look at, and so what they suggest. What is written is still the compiler's own
  wording. Where a crate words a suggestion itself (`#[deprecated(suggestion = "...")]`, on a
  nightly compiler only) giong takes a name and nothing else.
- **Incremental compilation** of the project's own crates shares one directory, which a macro
  used by one of them can write. The compiler also repeats earlier diagnostics from there, which is
  why one macro of someone else anywhere in the build is enough for `giong fix` to apply no
  suggestion.
- **Kernels**: Linux 5.19 is the oldest that will do. This was run on 6.18 and on the kernels of
  the machines of CI (7.0 on arm64), and on none of the versions between 5.19 and those.
  Refusing TCP does not depend on the version. Before Linux 6.12 a script can send
  signals to the user's processes. giong's wrapper is one: a script that stops it fails the build,
  and the report has cargo's words about it and not what was refused. The process around cargo is
  another: without it, what the script put into a session of its own may outlive the build. Where
  Yama's `ptrace_scope` is 2 or 3 everything is still refused, but addresses and paths are not named.
  An honest `chmod` by path is then refused too, and so is every change of times and attributes,
  since the wrapper cannot read what it is asked for. A mode set by descriptor, as Rust's `fs::copy`
  does it, works. (This is from the source of the kernel and of giong; it was not run.)
- **A file deeper than a path can be long.** The kernel has no name for it, so nobody can say
  whose it is. A crate can make, write and read one, and set its mode by a path from the
  directory. By descriptor (`fchmod`, `futimens`, so also `touch` and `cp -p`) that is refused, and
  told if the build fails. The C library, asked for the working directory down there, reads the
  directories above it one by one, which is told as reading them.
- **Which rustdoc.** Build scripts get the `RUSTDOC` that cargo would have given them, as far as giong
  can tell: from that variable, `CARGO_BUILD_RUSTDOC` or rustup's toolchain. A `build.rustdoc` in
  cargo's configuration files is not looked at, and the program it names not run for the tests in
  documentation either.
- **What the outer layer cannot tell.** A change of mode, time or attribute is judged in the inner
  layer only. A crate that got out of that one (none here did) would still have no network, not see
  what is in the home directory or a `.env` of the project, and write to nothing but the target directory
  and cargo's lock files. It could change the modes and times of the user's files.
- **What an earlier build left.** The target directory may hold what a plain cargo or an editor
  built there, and the build store (`~/.giong/store`) units of another project. That code ran
  without the sandbox when it ran, and could change what cargo keeps there, the project's program
  among it. cargo also reads the old output of a build script again instead of running it, and
  giong does not filter the variables and directories in that. Begin with `cargo clean` where it
  matters.
- **The name of a crate that is not from a registry's download** (vendored, from git), while it is
  compiled, is what `CARGO_PKG_NAME` says, and its build script can set that with
  `cargo::rustc-env`. The report of a macro then has a wrong name after "while"; that of the macro
  is taken from the stack and is right.

And it refuses some honest crates, which have no way in yet:

- a macro that asks a database about a query, and a build script that downloads a prebuilt
  library: no network (use the crate's offline mode);
- a build script that runs a program it has just compiled or unpacked, as the checks of `configure`
  and some of CMake do (`tikv-jemalloc-sys`, `libsodium-sys`, `libffi-sys`), or that builds something
  with cargo ([how many](#the-crates-people-use));
- a test that starts cargo itself, as `trybuild` does, in `giong test`: what it then compiles is no
  part of the build that giong looked at, and is refused with `GIONG-E5089` or `GIONG-E5052`;
- a build without a network of a part of the project, when a crate that only another part uses was
  never downloaded (another member's, or a dev-dependency for `giong dev`): `cargo metadata` wants all
  of them, and the build ends with `GIONG-E5002`. `cargo fetch` gets them;
- a compiler that `RUSTC` or `build.rustc` names without its path (`GIONG-E5002`);
- a program in the project's directory that a build script runs, such as one that `CC` names in the
  `[env]` of cargo's settings, or that `RUSTC_WRAPPER` names: the project is read and not run, and
  giong is the `RUSTC_WRAPPER`. As a linker or a `RUSTC_WORKSPACE_WRAPPER` such a program does run;
- a variable in that `[env]` that is called like a secret (`TOKEN_LIFETIME`), and one of the user's that
  a crate asks for with `option_env!`: it is not there, and nothing says so when the crate goes on;
- files beside the workspace where there is no git repository, as in a container whose image was made
  without `.git`. `git init` at the top makes one;
- git's answers about a repository that was made with `--separate-git-dir`, `--shared` or `--reference`,
  or whose `.git` is a link: what git knows is then in a place that does not know of this tree;
- files outside the directory of a path dependency that is in no repository, in one of those, or not yet
  added to it, or where there is no git to ask: a `README.md` or a `.proto` file of its workspace, say.
  `git add` is enough, also after a `git init`. A `.env` that is committed is closed without git, too;
- a package that names no `rerun-if-changed`, in a repository whose own settings name a file in the home
  directory (`core.excludesFile` in `.git/config`): cargo ends with `GIONG-E5002` and "Permission denied".
  That repository may have come from somebody else, so what it names stays closed. `git config --global`
  or `.git/info/exclude` does the same and is read;
- a file that is no secret and whose name begins with `.env`, such as `.envoy`;
- a linker that writes more than the program, as a map (`-Wl,-Map=...`): only the files with the name
  of the crate go on;
- a build script that looks at the directory above the project;
- a link in the project that leads out of it, as to a directory that several repositories share: a
  build script is refused what is there. cargo itself ends with `GIONG-E5002` and "Permission denied"
  when a build script names no `rerun-if-changed`, since it then looks through the whole package,
  links too;
- a build script that writes outside its `OUT_DIR`, into the target directory or the source, or
  sets modes or times there; and one that removes `OUT_DIR` itself to begin with an empty one, and
  does not go on when that fails: its name is in a directory of cargo's;
- a tool that needs System V shared memory or queues, or POSIX semaphores or shared memory (files in
  `/dev/shm`, which Python's `multiprocessing` makes), that watches files, that asks a file system
  for something with a request of `ioctl` that is not on the list, or that sets the limits of a
  process other than itself;
- a 32-bit program;
- a program or a macro that needs a shared library which a build script made in its `OUT_DIR`. It is
  built, but the loader does not look there, so the tests, the examples or the macro do not start.
  A static library is not affected, nor is a shared one in a system directory;
- a profile with `rpath = true`, and flags in a file (`RUSTFLAGS=@file`);
- a macro that prints one of cargo's messages to standard output. Other lines come through, with the
  mark;
- `giong fix` has little to apply in a project that uses the macros of serde, as `giong new` makes
  it: it shows the compiler's suggestions, and applies those of giong's own checks;
- examples in the documentation that use the network or write into the project, since rustdoc
  compiles and runs them in one go; the project's tests run outside the sandbox and are not affected;
- tools installed in the home directory (`~/.local/bin`), and `sccache`, whose place as
  `RUSTC_WRAPPER` giong takes.

## What it costs

**A clean `giong test`** of the project of `giong new app --tls` (SQLite built from its source,
three tests on two drivers), with a release giong of the code before the last rounds of fixes, on
2026-12-25 on Linux 6.18 with 4 cores, two cargo jobs, no incremental compilation, six rounds. Each
round has the command twice with `--no-sandbox` and once with `--sandbox`, in rotating order
([script](../../bench/build-sandbox.py),
[raw data](../../bench/results/build-sandbox/2026-12-25.jsonl)). No other heavy work ran beside it:
the load of 2 to 3 is the build's own, and what was left of earlier work in the first round (4.3).
CPU time of giong and all it started:

| | Median | Ratio to the first one of the same round, median (range) |
|---|---|---|
| without | 55.7 s | 1 |
| without, again | 54.2 s | 0.99 (0.95 to 1.07) |
| in the sandbox | 55.9 s | 1.01 (0.98 to 1.04) |

So the sandbox costs less than two runs of the same build differ by. Wall time says the same: medians of
28.0 s and 27.2 s without and 28.2 s in the sandbox, which is 1.02 (0.98 to 1.05) times the first one of
the same round, and 0.99 (0.95 to 1.07) for the one without, again. After those fixes there were two rounds
more, later on the same day ([raw data](../../bench/results/build-sandbox/2026-12-25-cost-again.jsonl)):
61.2 s and 62.7 s in the sandbox, 59.3 s to 64.8 s in the four builds without it.

**The parts**, which can be measured one at a time (CPU time, median and range of interleaved pairs, a
compiler and a launcher on 2026-12-24, the others on 2026-12-25 with the code as it was then but for the
look at a slash behind a name), with their numbers in a clean `cargo build --tests` of that project:

| | Each | In that build |
|---|---|---|
| a compiler run through the wrapper | 4.8 ms (3.0 to 6.6) | 75 times, 0.36 s |
| a build script through its launcher | 4.2 ms (3.9 to 4.5) | 13 times, 0.05 s |
| a file opened, asked about and let through | 15.1 µs (13.4 to 15.4); by a relative path 15.7 (13.6 to 16.4) | about 10,000 times, 0.15 s |
| a file that is not there | 10.3 µs (10.0 to 12.7) in `/usr/include`, 14.8 (13.0 to 14.9) in `OUT_DIR`, 23.3 (18.7 to 28.6) where its directory is not there either | about 10,000 times, 0.10 to 0.23 s |
| a name made or removed | 16.0 µs (16.0 to 16.1) | about 1,200 times, 0.02 s |
| a process or a thread made | 4.3 µs (3.1 to 9.6) | not counted |
| `cargo metadata` before the build (wall time, on 2026-12-26, see below) | 45 ms, with 221 packages 105 | once |

The launcher now also starts three small programs, for the variables that a shell drops: 4.4 ms more
each time, measured alone on a busy machine, so 0.06 s for those 13.

The sum is 0.7 to 0.9 s of CPU time, about 1.5% of that build, spread over its jobs. A build with
nothing to do pays only the last line, and each build of `giong dev` pays it. Switching the sandbox on
or off makes cargo build only those crates again that ask for a variable which is another one in there
(`HOME`, a token), with what needs them. And in the sandbox `giong dev` starts the new build
once cargo has exited, some 10 ms after cargo's last message, and outside it at that message: what was
refused is known when nothing runs in there any more. To look for the file and not only read its path
costs about 5 µs of those 15 (it was 10.6 before), so 0.1 to 0.2 s in that build. In it the compilers
and build scripts set one mode between them. The numbers for files, names and threads are from three
pairs of builds (five for `/usr/include`, the directory that is not there and threads) of a project
whose build script makes the call 100,000 times (or makes and removes a directory, or starts and awaits
a thread, 20,000 times), one in the sandbox and one outside it.

**`cargo metadata`** is most of what the sandbox adds to a small build. Measured on 2026-12-26 and 27 with
cargo 1.100 and a release giong, on a machine that was busy with other builds (load 3 to 5), so the
times are rough and the counts are what to go by. cargo keeps what the compiler says of itself in the
target directory (`.rustc_info.json`), for one `RUSTC_WRAPPER` only. The cargo that is asked and the
one that builds in the sandbox had different ones, so each threw away what the other had kept and asked
the compiler again. Now both have giong; `cargo clippy` adds a wrapper of its own, so for that the one
that is asked keeps nothing. A project with 66 packages, with nothing to compile:

| | Runs of `rustc` or `clippy-driver`: outside, in the sandbox before, now | Time, median: outside, before, now |
|---|---|---|
| `giong check` | 0, 5, 2 | 0.18 s, 0.38 s, 0.28 s |
| `giong check --no-clippy` | 0, 5, 0 | 0.12 s, 0.33 s, 0.16 s |
| `giong test --quick` | 0, 10, 0 | 0.15 s, 0.53 s, 0.30 s |

`giong test` also asks once for its build and its first run, where it asked twice. `giong dev` once kept
the answer while no manifest and no package's directory changed. Without that, a save of the same
project is served some 0.05 to 0.1 s later: medians of 0.34 s outside, 0.42 s with the kept answer and
0.52 s now in one round of measuring, 0.55 s, 0.56 s and 0.63 s in a busier one.

**What honest builds ran into.** A copy of giong that wrote down every refusal, also those that
are not reported (but not the terminal and a program's own descriptors), found none in clippy
over this whole workspace with all features (cargo 1.100, 32 build scripts, among them
aws-lc-sys, ring, libsqlite3-sys and libdeflate-sys), nor in the tests of giong-flate and
giong-durable. The template's own tests build in the sandbox and pass on both drivers.

That was before the filter became a list of all calls. Since then a project with aws-lc-sys 0.47,
ring 0.17, libsqlite3-sys 0.40 (built from source), libdeflate-sys 1.26 and a CMake project that
copies with permissions, installs, touches, and packs and unpacks a tar was checked in the sandbox,
with no finding. A copy of giong that wrote down every refusal found none about a call that the list
does not name, and none about a mode, a time or an attribute. The tests also have `cp -p`, `cp -a`,
`install`, `touch` and `tar` keep modes and times in `OUT_DIR`, as root and as an ordinary user.
`protoc` came [later](#the-crates-people-use).

The workspace was built once more after all of the fixes that this page tells of but the last, `cargo
check` with all features on a nightly compiler: 34 build scripts and 443 runs of a compiler, and
nothing was refused to any of them.

## The crates people use

On 2026-12-25 projects that use one crate each were checked in the sandbox
([script](../../bench/build-sandbox-crates.py), [cases](../../bench/build-sandbox-crates.toml),
[raw data](../../bench/results/build-sandbox/2026-12-25-crates.jsonl)), on Linux 6.18 with cargo 1.97, as
root, and with a copy of giong that writes down every refusal, also those it keeps to itself
([patch](../../bench/results/build-sandbox/every-refusal.patch)). The first group are those of the 611
crates with the most downloads of the last 90 days that have a build script or are a macro. They were
all built outside the sandbox as well. The others are cases where trouble was to be expected, and were
built outside where something was refused or failed, but for those that download. In all, the build
scripts of 187 crates ran. A project counts as built only if that of the crate in question, where it
has one, was among them.

| | Projects | Build in the sandbox | Fail outside too | Refused | Not run |
|---|---|---|---|---|---|
| the most downloaded, with a build script or a macro | 132 | 130 | 2 |  | 75 |
| C and C++ libraries | 63 | 48 | 7 | 8 | 14 |
| other languages (`pyo3`, `cxx`, `bindgen`, `cmake`, ...) | 17 | 15 |  | 2 |  |
| what reads git, cargo or the clock (`vergen`, `built`, `shadow-rs`, ...) | 14 | 14 |  |  |  |
| queries and migrations in macros (`sqlx`, `diesel`, `refinery`) | 10 | 5 |  | 5 |  |
| `.proto` files (`prost-build`) and a grammar (`lalrpop`) | 6 | 4 | 1 | 1 | 4 |
| what downloads at build time | 10 | 1 |  | 9 | 6 |
| Together | 252 | 217 | 10 | 25 | 99 |

In the first group nothing was refused, and each build script told cargo the same in both builds, but
for one list whose order changes from run to run, and left files of the same names in its `OUT_DIR`.
"Fail outside too" are cases that want a library, a tool, a feature or a system that is not here.
(openblas-src, which downloads, is counted as refused.)

**What is in the files** that build scripts leave in `OUT_DIR` was compared in a second run over the
first group, on the same day with the code as it is now (three crates were run again after the last
fault below was mended; [data](../../bench/results/build-sandbox/2026-12-25-content.jsonl)): line by
line, or whole where a file is not a text, once the path of the target directory is taken out. Where
a file is not the same, the project is built outside a second time, and a line counts as the
script's own doing only if the two builds outside differ in that very line. Most scripts leave no
file: of the 89 crates of the group that have one 20 do. With what these crates use, 121 build
scripts of 94 crates ran, 29 of them left 1,142 files (986 are those of aws-lc-sys, built twice with
other features), and every file was the same in the sandbox and outside. The same was done for three
cases that write down the time and the commit: the file of `built` and that of `shadow-rs` differ in
nothing but such lines, and `build-data` leaves none. In this run 129 of the 132 built. `clang-sys`
failed too, inside and outside: there is no libclang here, and in the first run it was built
together with a crate that has it look for one later.

**Once more after the last round of attack**, which changed how the wrapper goes the way of a path and
what the filter asks about: fourteen crates of the first group, picked for many build scripts and much C
code (`aws-lc-rs`, `ring`, `zstd-safe`, `openssl`, `libsqlite3-sys`, `quinn`, `pyo3`, `bindgen` and
others; [data](../../bench/results/build-sandbox/2026-12-25-again.jsonl)). All built, nothing was
refused, and the 635 files of their 43 build scripts were the same inside and outside.

What the numbers do not say:

- 143 of the 252 were built as members of a workspace with up to 24 others (77 of them in the first
  group): there cargo gives a crate that they share the features that any of them wants, and runs its
  build script once. Such a build is not quite the one of a project with that crate alone. A crate
  to which something was refused in a workspace was built again by itself.
- "Not run" are the cases of the list that were not reached, and in the first group the others among
  the 1,000 most downloaded. `rdkafka-sys` and `protobuf-src` are in that column: the first is refused
  (below) but its run was not finished, and the second had nothing refused when it was stopped after
  20 minutes. The list has four more groups of which none ran (templates in macros, other systems, what
  asks the compiler what it can do, large trees).
- The first four faults below were mended while the survey ran, so its lines come from several
  copies of giong, and each let through no more than the last one does. Four more lines, not counted
  here, are from before all of that, and have the commit.

**Faults of the sandbox** that this found, now mended:

- a crate could not run a program that it ships (`protoc-bin-vendored`, and what uses it);
- `cargo metadata` in a build script of the project ended when there was a `config.toml` in `~/.cargo`,
  and without one failed the build as an attack (`shadow-rs`, `cbindgen`, `cargo_metadata`);
- a directory or a link that could not be made was not told (`create_dir_all("src/gen")`). Once it was,
  it failed the build of crates that only try it (`rustix` 0.38, `cxx-build`);
- a download was told as three files in `/etc` and a socket;
- a build script found `rustdoc` in `RUSTDOC`, where cargo under rustup gives the path of the toolchain's
  own. `built` writes that into the program;
- the build script of `clang-sys`, where there is no libclang, was said to have failed over
  `/etc/ssl/private`, where its search came by a link in `/usr/lib`; and `/etc/locale.alias`, which
  `/usr/share/locale` leads to, was refused to every program.

**What stays refused:**

| What | Met in | Why |
|---|---|---|
| running a program that the build script has just compiled or unpacked | `tikv-jemalloc-sys`, `jemalloc-sys`, `libsodium-sys`, `libsodium-sys-stable`, `libffi-sys`, `turbojpeg-sys`, `ncurses`, `try_run` of CMake; also `rdkafka-sys`, which is not in the table | it is a check of `configure` or CMake, and runs in the same sandbox: the refusal is an alarm and no wall ([above](#what-it-does-not-stop)). The attack of August did it as well |
| the network | `torch-sys`, `tensorflow-sys`, `openblas-src`, `skia-bindings`, `ffmpeg-sys-next`, `cef-dll-sys`, `playwright`, `utoipa-swagger-ui`; `sqlx::query!` with a server | a download, or a database |
| a write outside the crate's own output | `v8` (a lock beside all build scripts), `webrtc-sys` (a download into the output of another crate, `scratch`, that several crates share); in the project `cbindgen` to `include/`, `tonic-prost-build` to `src/`, a SQLite file for `sqlx::query!` | it would reach other crates or outlive the build |
| a secret | `sqlx::query!` with a `.env`, or with a password in `DATABASE_URL` | hidden from all code that a build runs. sqlx 0.8 opens a `.env` that is there in its offline mode too, and ends when it may not |

## macOS

Not built and not run: there was no Mac here. What follows was read, not tried, and has to be
tried before anyone relies on it.

`sandbox-exec -p <profile> <program>` needs no root and comes with the system. Apple calls it
deprecated; Bazel's sandbox [is built on it](https://bazel.build/docs/sandboxing) all the same.
It refuses the network and files by rule, and children inherit it. Three things differ from
Linux:

1. **One layer.** "You cannot run `sandbox-exec` inside a process that's already being
   sandboxed" (Bazel's documentation). The place for the one layer is around each program, as
   only that keeps crates apart and names them. The wrapper itself is then outside, so what a
   build script may tell cargo has to be filtered first (`DYLD_INSERT_LIBRARIES` and the library
   path), as giong does on Linux. It also means that giong, started inside a sandbox,
   could only say `GIONG-E5052`.
2. **No one is asked.** A refusal goes to the system log, as text. A rule can kill the process
   instead ([`(with send-signal SIGKILL)`](https://northpole.security/docs/workshop/rules/sandbox-rules)).
   The wrapper then knows the crate and that it was killed, but not the address.
3. **No `/proc`.** The wrapper would read its layout from a file in the build directory that no
   sandboxed program can write.

The profile for one program, a draft that no Mac has parsed, with the paths as parameters
(`-D OUT=...`; the last rule that matches wins):

```scheme
(version 1)
(deny default)
(import "system.sb")                              ; the loader, sysctls, /dev/null
(allow process-fork)
(allow signal (target same-sandbox))
(allow file-read-metadata)                        ; names and sizes, not contents
(allow file-read* process-exec
    (subpath "/usr") (subpath "/bin") (subpath "/sbin") (subpath "/System")
    (subpath "/Library/Developer") (subpath "/Applications/Xcode.app")
    (subpath "/opt/homebrew")
    (subpath (param "TOOLCHAIN")) (subpath (param "CARGO_BIN")))
(allow file-read*
    (subpath (param "REGISTRY_SRC")) (subpath (param "TARGET")))
; for the project's own crates only:
; (allow file-read* (subpath (param "PROJECT")))
; (deny file-read* (regex #"/\.env[^/]*$") (subpath (param "GIONG_STATE")))
(allow file-read* file-write*
    (subpath (param "OUT")) (subpath (param "PRIVATE")))
(deny process-exec (subpath (param "OUT")) (subpath (param "PRIVATE")))
(deny network* (with send-signal SIGKILL))
```

To try first: whether `cc`, which is `xcrun` underneath, works without its cache in
`/var/folders` (setting `DEVELOPER_DIR` and `SDKROOT` should avoid it), and what the profile
costs for each of the compiler runs.

## Windows

Not built and not tried. There is no counterpart to Landlock that a program can put on itself.
What an unprivileged process has:

- **AppContainer**: a process without the network capabilities gets no connection, and opens
  only what its container is allowed to by the file's access list. That fits, but the toolchain,
  the registry and the target directory would each need an entry for the container, which giong
  would have to write into the user's folders and take out again.
- **A restricted token at low integrity** stops writes to the user's files. It stops neither
  reads nor the network, so not this attack.
- **A job object** stops what a script leaves behind. giong has one for its children already.

Neither says what was refused, so the report would name the crate that failed and not the reason.
`RUSTC_WRAPPER` works there; the launcher would have to be an `.exe`. I would look at Windows
after macOS, with AppContainer, and until then say `GIONG-E5052` as today.

## What to decide

**Decided on 2026-12-24**

- `giong check|test|dev|fix|bench|image` take `--sandbox` and `--no-sandbox`.
- One line decides for a project: `build-sandbox = true` under `[workspace.metadata.giong]` in the
  workspace's `Cargo.toml`, or under `[package.metadata.giong]` of a package that is its own root.
  `GIONG_BUILD_SANDBOX` stays, for a machine or a CI job, and says off as well as on.
- The flag goes before the variable, that before the line, and nothing means off. So nothing
  changes for a project that exists. `giong new` writes the line switched on where the sandbox
  works, with a comment that says how to turn it off.

What follows from that, in [`switch.rs`](../../giong-cli/src/buildbox/switch.rs):

- The line is read in what `cargo metadata` said of the project, which every command that builds
  has asked for before it starts. So cargo decides which `Cargo.toml` is the root (`exclude`,
  `package.workspace`) and what the TOML means, and a build without the sandbox takes no longer
  than before. Three ask cargo once more (`cargo metadata --no-deps`): one with `--manifest-path` of
  another project, the next build of `giong dev` after a `Cargo.toml` was saved, and a later build of
  a command that builds more than once (below). A value that is neither `true` nor `false`, and a key
  that giong does not know, are `GIONG-E5052` with the file and the line.
- With `--manifest-path` for cargo it is the line of the project that cargo then builds. giong asks
  cargo with the same argument and does not follow the path itself: a member of another workspace may
  be a link into this one, and cargo goes by where the link is. In the sandbox the build of another
  project that way is `GIONG-E5052`. When cargo cannot say, giong looks for the word in that manifest,
  in those above it and in the one that it names as its workspace. Where one of them has it nothing is
  built: the line may be on, and the build's own cargo may get further than the one that was asked.
- A member's own line is not read, and each build says so. One workspace is one build: cargo compiles
  a shared dependency once, for all members. `giong new` asks cargo (`cargo locate-project`) when
  there is a `Cargo.toml` above, and writes the line of a new member as a comment. A line in a table
  that nobody reads (`[metadata.giong]`, `[package.metadata.Giong]`, `[package.metadata]` alone, or
  `[profile.release]` where that is the last one in the file) is said as well.
- On macOS and Windows the flag and the variable end in `GIONG-E5052`, since a person asked. The
  line does not, since a team shares the file: the build goes on, and says that it ran without.
- Every command says when it built in the sandbox, `giong dev` with its first build and when that
  changes. The JSON has `build_sandbox` with `on`, `by` and `notes`.
- `giong dev` decides again when a `Cargo.toml` that has a say changes, or appears above the project.
  While cargo cannot read them it builds nothing: the last decision may not be the file's any more.
  Where nobody has decided and no such file has the word in it, the build goes on to fail as it does
  without a sandbox. What it tells is the same either way.
- A command that builds more than once decides again before each later build: `giong fix` with each
  round, `giong bench --against` for the working tree's build, `giong upgrade` once everything is
  downloaded, `giong image` when the build for musl failed, `giong test` before the run on the second
  driver. Minutes lie in between, and whoever saves the line may save a new dependency with it. cargo
  is asked only when one of the project's `Cargo.toml` has the word in it, so a project that never
  spoke of the sandbox pays nothing. What was on stays on. `giong test` does not go on in the sandbox
  where the first run was outside: it ends with `GIONG-E5052` and asks to be run again.
- A project has one `giong dev`, which keeps the flag or the variable that it was started with and
  reads the line by itself. A second `giong dev --background` that is for builds in the sandbox, while
  the one that runs builds outside it, is `GIONG-E5022`. So is the other way round when a flag or the
  variable asks for it.
- `GIONG_BUILD_SANDBOX` in `.env` has no effect (`GIONG-E5088`): the file is the project's, and the
  variable is for the machine.
- `giong mcp` gives `--no-sandbox` to no tool: it hands the machine's secrets to every build
  script, which is for a person to decide.

**Still open: allowances.** Proposed: an allowance names a crate and what it may do, in the same
table, and is printed when it is used: `build-sandbox.allow = { "libfoo-sys" = ["network"] }`. Never
for all crates. Until then a crate that needs more than the sandbox gives means `--no-sandbox` for
the whole build.

**Still open: on for everyone.** Proposed: on Linux, once the crates above have an allowance and the
sandbox has met more real projects.

**Open questions**

1. Should the tests run in a sandbox as well? They are where a hostile crate's code in the
   program first runs. They need the network and the project's `.env`, so it would be another
   set of rules.
2. The project's own build scripts are trusted code. They get the same sandbox today, which is
   simple and reports the same way. Is that wanted, or should they be left alone?
3. Examples in the documentation: compile inside and run outside, as the tests do? rustdoc can
   do it (`--no-run` with a kept directory), at the price of a second run.
4. `sccache` and other wrappers: chain them inside the layer (their server is a connection), or
   say that they do not go together?
5. The codes: `E5089` and `E5052` were the free numbers. The sandbox may want a range.
6. `cargo install giong-cli` in `giong upgrade` cannot build in the sandbox: it is refused with the
   variable and only said with a project's line. It has no project to ask `cargo metadata` about; the
   source could be fetched first and then built like one.
7. Should `giong fix` apply more than it does when macros of others are in the build? It could
   work out some lints from the source by itself (`x.len() == 0`), or take the macros of crates that
   the project names in the table above.
8. A suggestion that is held back has the code `GIONG-E5082`, "a fix no longer matches the code",
   with a second cause on its page. It may deserve one of its own.
9. A refusal that did not fail the build is not told: honest programs look for files that they can do
   without. Should `--json` list them for the crates of the project itself?
10. What an earlier build outside the sandbox left is taken as it is
    ([see](#what-it-does-not-stop)). giong could keep a mark in the target directory and say it once
    when the switch is turned on.
