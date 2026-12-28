# giong-cli

The `giong` command: start, run, check and ship services on the [Gióng](https://github.com/giong-run/Giong) async runtime. One small binary (the standard library, giong-json, and libc on Unix), the same on Linux, macOS and Windows.

```sh
curl -fsSL https://giong.run/install.sh | sh                 # Linux, macOS
powershell -c "irm https://giong.run/install.ps1 | iex"     # Windows
cargo install giong-cli --locked                            # anywhere Rust runs
```

The install scripts download the prebuilt binary of the latest release from GitHub, check its SHA-256 and put it in `~/.giong/bin` (`%USERPROFILE%\.giong\bin` on Windows) without asking for root; where no binary is published they build it with cargo. `GIONG_VERSION=1.5.0` picks a version, `GIONG_INSTALL=/path` another folder, `GIONG_DOWNLOAD_URL` a mirror of the release downloads.

Each release archive, and the binary in it, has a signed [build provenance attestation](https://docs.github.com/en/actions/security-guides/using-artifact-attestations-to-establish-provenance-for-builds) saying which workflow built it from which commit, and a CycloneDX SBOM (`giong-<version>-<target>.cdx.json` on the Release) listing every crate compiled in. With the GitHub CLI, check an installed command or a downloaded archive:

```sh
gh attestation verify ~/.giong/bin/giong --repo giong-run/Giong \
  --signer-workflow giong-run/Giong/.github/workflows/release.yml
```

The binary also carries that list of crates itself ([cargo auditable](https://github.com/rust-secure-code/cargo-auditable), a few hundred bytes), so `cargo audit bin ~/.giong/bin/giong`, Trivy, Grype or osv-scanner can check it for known advisories. Then:

```sh
giong new api    # a users API on SQLite that builds and passes its tests now, nothing to install
giong doctor     # is this machine (and project) ready?
giong dev --background  # build, run on localhost and rebuild on every save; returns once it serves
giong dev status        # what runs, where, and how the last build went (logs, restart, stop: the same way)
giong dev wait          # after an edit: returns once the files as they are now serve, or with the error
giong add redis  # put PostgreSQL, MySQL or Redis into the project you have
giong check      # compiler errors, clippy and giong's own checks in one report
giong upgrade    # move the project (and this command) to the newest giong release
```

## One shape for every command

`giong --help` (`-h`) lists the commands, `giong <command> --help` tells how to use one, and `giong --version` (`-V`) which release this is. Every command prints text for people, or one JSON document with `--json` for agents and scripts. Every problem it reports is a finding with a code, a severity, the place in the source when there is one, the cause and the fix:

```json
{"command": "check", "version": "1.5.0", "ok": true,
 "findings": [{"code": "GIONG-E5006", "severity": "warning",
               "title": "std::fs blocks the worker inside an async function", "detail": "...", "fix": "...",
               "url": "https://github.com/giong-run/Giong/blob/v1.5.0/docs/errors/E5006.md",
               "file": "src/main.rs", "line": 14, "column": 19, "fixable": false}],
 "data": {"tool": "cargo clippy", "took_ms": 812}}
```

The exit status is 0 when nothing is wrong, 1 when a finding is an error, and 2 when the command could not do its job at all (no project here, cargo missing). `giong explain GIONG-E5006` prints the page of any giong error code, of the runtime, every giong crate or this command, without the network; a code written without `GIONG-` that giong has no page for, such as the compiler's `E0425`, is explained by `rustc --explain`. Fields of the JSON document are only ever added, never renamed.

## giong dev

```sh
giong dev [--background] [--bin NAME] [--release] [--listen ADDR[,ADDR]] [--lan] [--workers N] [--prod-like] [--once] [--ui] [--ui-port N] [--warm] [--sandbox | --no-sandbox] [-- service arguments]
giong dev status [--all]
giong dev wait [--timeout S]
giong dev restart [--timeout S]
giong dev logs [--lines N] [--follow]
giong dev stop [--all]
```

Builds the service and runs it. On every save it builds again, starts the new build next to the old one, and swaps it in once it accepts connections: measured 0 failed requests out of 102,061 over 100 restarts under constant load ([method and raw output](../bench/results/dev-restarts/)). A response in progress, a streamed one too, finishes on the old build when it ends within the grace, the smaller of the service's `shutdown_grace` (10 s in the web template) and `--grace` (30 s); a longer one is cut there, without the end of its body ([streamed responses over 50 restarts](../bench/results/dev-restarts-streaming/)). It never serves code older than the files: a change that does not compile, or that compiles and then stops before it serves (a panic at start-up, a port it cannot bind, no bind within `--ready-timeout`), stops the running build too and closes the port, so a request is refused at once rather than answered by the old code or left waiting; requests that build has taken get the same grace to finish, and the error does not wait for them (on macOS the port stays open until they are done). The terminal shows the compiler's errors or the service's last lines with a coded error and its fix, `giong dev status` says `failed` with the same (`failure` in its JSON: the compiler's text of the first 3 errors, up to 4 KB, in `detail`, and the place of each in `errors`; or the code, message and fix of the giong error the service ended with, such as `GIONG-E5043` for a changed migration), and the dashboard shows it at the top; the next save builds and starts again. A service that stops by itself later is reported the same way and waits for a save, so a crash at start-up does not loop. A build that may compile dependencies, as the first one does, says after 4 s and then every 10 s that it still runs and how many crates it has compiled (the `building` event). A change to `.env` alone restarts without building. A change whose build comes out byte for byte the same as the binary that serves (a README, a test, a comment) leaves it serving, unless a file the service could read while it runs changed with it (anything but code, cargo's settings, Markdown at the top of the project or under `docs/`, tests, benchmarks, examples and CI files: a `content/post.md` the service reads restarts it); the `ready` event comes either way, with `"kept": true` when the build that served was kept.

How the swap works: `giong dev` binds the service's listening sockets itself and hands them down (`GIONG_DEV_LISTEN`). `giong::net::TcpListener::bind` on the same address takes the socket it was given instead of binding a new one, so the old and the new build accept on one socket and the kernel queues connections between them rather than refusing them. Once the new build accepts, the old one is told at once to stop accepting, so every new connection goes to the new code, and finishes the connections it already took; the new build counts as started 30 ms after each of its listeners is first asked for connections, or, with an older giong or a listener nobody accepts on, once it has stayed up 200 ms after binding (one that binds and then fails in its start-up is a failed start), and then the old one gets `SIGTERM` (`--grace` seconds, 30 by default, before `SIGKILL`). The runtime takes a socket only from the `giong dev` that started it; anywhere else `bind` binds as usual. The hand-off is compiled into debug builds, and into release builds only with giong's `dev` feature, which `giong dev --release` and `--prod-like` turn on for their own builds; a release build without it, started by `giong dev`, refuses to bind with a coded error.

The listening addresses come from `--listen`, else `LISTEN` in the environment, else `LISTEN` in `.env`, else (except with `--once`) `LISTEN` in `.env.example`, which a project fresh from `giong new` has without a `.env` (a note says so; a value there that is not an IP address and port is left aside with a note). On such a project, knowing the address took a save to the new code's first response from 1013 ms to 608 ms (median of 21; what `giong dev` adds to cargo's build, from 270 ms to 47 ms), and 16 clients looping across 20 saves saw no failed request instead of 2,055 refused ones ([method and raw output](../bench/results/dev-loop/)). The addresses are read again at each start, so a `LISTEN` changed in `.env` moves the service: the old port closes, and the `ready` line, `giong dev status` and `.giong/dev.json` name the new address. One that cannot be bound is a start that failed (`GIONG-E5014`), and the next save tries again. `0.0.0.0` or `[::]` (every network interface, as a container in production wants) is served on loopback, `127.0.0.1` or `::1` with the same port, with a warning (`GIONG-E5024`); the service gets `LISTEN` set to the address `giong dev` listens on. In a git worktree (`git worktree add`), where the same files name the same port, `giong dev` takes the next free one of the 50 after it when that port is in use, and says which: several branches, or several coding agents, are served at once. An address from `--listen` or the environment is never changed. `--lan` keeps the address, to reach the service from another device. Without one, with a giong older than 1.5, or on Windows, `giong dev` stops the old build before starting the new one: restarts still work, with a moment where the port is closed. Without an address, a build counts as started once it has run for 300 ms after its first sign that its own code runs (a line of output, or its giong-mcp socket), and never sooner than 300 ms after its spawn: macOS checks a new program before its first run, and each build is a new file there, so `main` began 282 to 298 ms after the spawn on an iMac, and up to 700 ms with a test suite running ([#908](https://github.com/giong-run/Giong/issues/908)). There a program that prints nothing and starts no giong-mcp is waited for up to 2 s, then counts for being alive; elsewhere it counts 300 ms after its spawn, as before. Such a start still says nothing of when the service listens: name the address (`LISTEN`) for a request sent the moment `giong dev` says `serving`.

What it watches: the project (in a workspace, all of it), and every package outside it that the service is built from by path, a path dependency or a `[patch]` with a path, with the packages those name in turn. Cargo names them in the messages of each build, so nothing is asked of it before a build, and a dependency added while `giong dev` runs is watched from then on. So is every other file that the build read, by cargo's own list of them: what `include_str!` or a build script's `rerun-if-changed` names outside the project, code behind a symbolic link, and a file that git ignores but the binary has in it, such as a front end's `dist` (also when git has nothing of the directory but a hidden file: `dist/*` with `!dist/.gitkeep`, or a `.gitignore` in it that says `*`); one that was away when the build ended counts once it comes back. So is the file behind a `.env` that is a link, or becomes one. A file there is named as seen from the project (`../shared/src/lib.rs changed`) and counts like the project's own.

How a save is seen: the system tells `giong dev` when a file under the project changes (inotify on Linux, FSEvents on macOS), and the build starts 10 ms after every file written was closed or renamed into place (120 ms while one is still open for writing). A save that comes while it builds, the next file of an editor's "save all" or a formatter's, ends that build with everything it started, and the newest files are built at once; what a build older than the files says is never shown. After two builds in a row ended that way the next one starts once the files have been quiet for 30 ms (50 ms on macOS, whose events come in batches) and runs to its end, so a file written over and over does not keep the service from serving, and a build that may compile dependencies (the first one, or after a change to `Cargo.toml` or of the toolchain) is never ended. Nor does a save end what rustup does before cargo starts when the project comes to name a toolchain that is not installed while `giong dev` runs: `giong dev stop` and the key `q` do. Everything is also looked at every 2 s in case an event was missed (up to every 5 s in a project so large that a look takes more than 20 ms). On Windows, on a network file system (NFS, SMB, 9p such as WSL's Windows drives, FUSE), when the inotify watches are used up (a note says so and how to raise `fs.inotify.max_user_watches`), when events do not come (a note says so too), or with `GIONG_DEV_WATCH=poll`, it looks at the files' times and sizes instead, during a build too: every 50 ms in a small project and every 250 ms in a large one (the pause is 20 times what a look takes), and waits for 10 ms without a change (120 ms before a build that is not ended by a newer save). The `watching` event says which (`"watch": "events"` or `"polling"`). Either way it skips `target`, version control and dependency folders, directories cargo marked as its own, what git ignores (by the `.gitignore` files of the project's directories and of the repository around it; but not `.env`; and a `*` in the project's own `.gitignore`, there to keep all of it out of a repository, does not count, while what else that file names does), editors' swap files and SQLite databases (a running service writes them). While git writes the files (a checkout, a stash, a rebase of several commits), the build waits for the end of it, for 2 s at most. A file that a build script writes into `src/` with the content it had is no change. A file that the project writes itself (a log that the service writes to as it starts or ends, a front end's `dist` that a build script makes with something else in it each time) is a change four times in a row. The fourth time `giong dev` first waits for a save, for some 5 to 12 s, a little longer than it took from one of those times to the next, and says so in a note: somebody who saves again and again while a slow service starts saves in that time too. When the start or the build script after that writes the file as well, it is left out from then on, but only when it is written while the service starts or ends or a build script runs: a save at any other time is a change. What a service writes only as it ends, or in the first second and a half after it began to serve, is a change up to eight times, from the fourth on after such a wait: an old build can live for all of its grace, when a page that is open in a browser holds a connection, and may then end just after somebody saved. For the same reason only the last second of that time counts until the file is known. What a service writes later than that is a save to `giong dev`, which starts it again each time. When a file has changed the same time after each of eight starts, a note says to list it in `.gitignore`. A start or a build that was given up for a newer save does not count, and what the build reads, a `Cargo.toml`, a `Cargo.lock` and a `.env` are left out only when a build script writes them: a service that writes one of these at each start is started again each time. A note names it (its directory, when the files there have new names each time), and so does `own_files` in `giong dev status --json`. What git ignores does not end a build that runs, which may be what writes it (a front end's `dist`): it is built after it.

One project has one `giong dev`, and it is the way to run the service while developing: not `cargo run`, `cargo build --release`, a container or a second terminal. `--background` starts it detached from the terminal (its own process group: Ctrl-C or the end of an agent's shell does not stop it), waits until the first build serves, prints its address (with `--ui` the dashboard's too, `dashboard` in the JSON) and returns; a build that fails comes back as findings, and the runner stays to build again on the next save. Started again while one runs, it reports that one; when the start asks for something else than what runs (another `--bin`, the directory of another package of the workspace, `--release`, another `--listen` or `--workers`), it is the error `GIONG-E5022` with the commands to run, exit status 1. In a workspace there is one for all its packages, and `status`, `logs`, `stop`, `wait`, `giong routes`, `giong top` and `giong record` find it from any of their directories. Started again right after a Ctrl-C (or after the runner was killed), it waits for the service of the one before, which finishes the requests it has: a second at most, then it tells that service to end. `giong dev status` says what runs (`state`: `building`, `starting`, `serving` or `failed`; address, process ids, the last build, why nothing serves when nothing does, the containers giong started for the project; `recent_errors`, the last 5 requests that went wrong in the build that serves, or in the last one started when none does, read from its output: a panic (`"kind": "panic"`) with its message, `file`, `line` and `column`, or a `5xx` (`"kind": "error"`) with its cause, which the client never sees; both with the time (`at`) and the request's `method`, `path`, `route` and `status` when giong-web logged it; `warnings`, the last build's compiler warnings, their `count` and the `first` 5; `own_files`, what the project writes itself, as above; and, as the warning `GIONG-E5055`, a worker that one task holds at that moment, which answers nothing and logs nothing), `--all` for every project on this machine (`~/.giong/run`); `giong dev wait` returns once the build of the files as they are now serves (a new build, or the one that served when the new one came out the same) with the status's document and exit status 0, or has failed, with the same findings and exit status 1: an agent saves, runs `giong dev wait --json`, then sends its requests, and never gets an answer from older code. It asks the runner to look at the files at once, so a save made just before it counts even before the runner has seen it; with no `giong dev` running it fails with `GIONG-E5057`, and after `--timeout` seconds (120) with `GIONG-E5029`. `giong dev restart` starts the service again without a build, for what a save does not show, such as a row it read as it started or a server that is back, and returns as `giong dev wait` does, with the same document, exit status, `--timeout` and errors, about the process started after it was asked; when there is no binary of the files as they are, because the last build failed or after `cargo clean`, it builds them. A `giong dev --once` runs the service one time, and it says so. `giong dev logs` prints the service's last lines, and with `--follow` (`-f`) every new one as it comes, through the move to `dev.log.1`, until Ctrl-C or the runner stops (with `--json`, one `{"event": "line", "line": ...}` object per line, then the report); `giong dev stop` asks the runner to stop (it stops its service gracefully), signals it only if it does not, and stops what giong started for the project besides (`.giong/processes.json`: a database container from `giong db up`, its data kept), which the next `giong dev` starts again with `giong db up` before it builds. When `.giong` was deleted while `giong dev` runs, as `git clean -fdx` does, the next command said in the project finds the runner in `~/.giong/run` and has it write `.giong` again, with what `giong db up` recorded there (the container and its password). The runner does not do so by itself, which would disturb a deletion of the whole project, and `--all` only says that it runs there. When the port is taken, when `giong dev` binds it or when the service does, the error names the process that holds it (Linux, macOS, Windows), and the project when it is another `giong dev`.

The service gets the variables of `.env` (those not already set; in a workspace the root's and those of its own package, which win key by key, as for `giong test`, `giong env`, `giong db`, `giong doctor` and `giong bench`), `WORKERS=2` so a laptop stays usable (`--workers N` sets another number, `--prod-like` leaves it to the service: every core), `RUST_BACKTRACE=1`, and `GIONG_MCP` set to a Unix socket so [giong-mcp](https://github.com/giong-run/Giong/tree/main/giong-mcp) can answer. Its output goes to the terminal, where a backtrace is cut to the frames of the project's own code, and whole to `.giong/dev.log` (the last 16 MB of it, and up to as much before that in `dev.log.1`); `.giong/dev.json` holds the state of the session (process ids, addresses, the last build and its errors) for other tools, and `--json` prints one event per line. `--once` builds, runs the service until it exits, and stops. `--ui` also serves the [dashboard](#giong-dashboard) on `http://127.0.0.1:7700` (or the first free port of the nine after it; `--ui-port N` picks another start); when all ten are taken the service runs without it and a `GIONG-E5053` warning says so.

Cargo 1.99 and later compiles without its incremental cache when `CI` is set, which the shell of a coding agent often does, and each save then compiles the whole crate. `giong dev` keeps the cache for its own debug builds (`CARGO_INCREMENTAL=1`), and so does `giong test` in a project where `giong dev` runs or ran, since cargo shares nothing between builds with the cache and without it. Not when `CARGO_INCREMENTAL` or `CARGO_BUILD_INCREMENTAL` is set, when the project or cargo's configuration turns the cache off for the dev profile (for the tests, the test profile too), or with a wrapper around rustc (sccache refuses such a build).

In a terminal `giong dev` writes for a person. Its own lines have colours, and so does each request that giong-web logs, on one row: `08:40:01Z GET /users/7 200 153 µs` (the time is UTC, as in the log), with the error and its cause on the next line for a `5xx`. The other events of giong-web come as the time, the level, the event and its fields, and every other line as the service wrote it. A client chooses the path of its request, so control characters in it are shown as the log has them (`\u001b`) and never act on the terminal. A build of more than a second shows what cargo does on one line, which is gone when the build ends (none while `giong dev` is in the background, nor while cargo fetches a git repository, when git may ask for a password there, nor in a build that has asked for something). A letter and Enter do the rest (not with `--once`):

| Key | Does |
|---|---|
| `r` | starts the service again without a build, as `giong dev restart` does |
| `o` | opens the service's address in the browser |
| `c` | clears the screen |
| `q` | stops, as Ctrl-C does |
| `h` | lists the keys |

The terminal stays as the shell set it up. What you type is read only while `giong dev` is in its foreground: after Ctrl-Z and `bg`, or when it was started with `&`, it is the shell's, and in `giong dev | less` the pager's. It is not read either during a build that may fetch dependencies (the first one, or after a change to `Cargo.toml`), when git or ssh may ask for a password; the keys typed then count once it ends (not on Windows, where they are dropped). A build that has to ask there (git and ssh for a password, or a build script) is started again when it does, which `giong dev` says, and then has the terminal for the answer. In the background of the shell it waits for `fg` with that, and the service goes on serving. A save ends a build that asks like any other after a save, but not while git asks. The service itself cannot read the terminal: `giong dev` gives it an empty standard input. With `NO_COLOR` set or `TERM=dumb` a terminal gets the plain lines and has the keys. A pipe or a file gets plain lines, the service's as it wrote them but for the backtrace of a panic, which is cut there too; `.giong/dev.log` has every line whole.

`--warm` (off by default) also builds, once a build serves and nothing has changed for a second, what `giong check` and `giong test` build first: `cargo clippy --workspace --all-targets` (or `cargo check`, as `giong check` decides), then `cargo test --no-run` with the variables of `.env`, with their arguments, environment and target directory, so cargo takes the result as theirs. It runs in the background at the lowest priority (`nice -n 19`; below normal on Windows), its output is thrown away (`giong check` reports what fails), and each state that serves is warmed once. A save stops it at once, with every process it started, before the save's own build, and nothing warms while `giong dev` builds. On Unix it is a process group of its own, which ends when `giong dev` does, however that ends; `giong check` and `giong test` also ask it to stop before they start cargo, rather than wait behind a build at low priority, and it starts again once the runner is idle, keeping what it finished. `warm` in `giong dev status --json` and `.giong/dev.json` says where it is (`state`: `idle`, `running`, `done`, `failed` or `cancelled`, the `step`, `took_ms`; `null` without the flag); `--once` ignores it. On a `giong new` web project with SQLite (4 shared vCPUs), the first `giong check` and `giong test` of a session, 30 s after `giong dev --background` returned, took 0.17 s and 0.31 s instead of 11.1 s and 14.1 s (median of 5); after an edit, 10 s after `giong dev wait`, 0.18 s and 0.32 s instead of 0.42 s and 1.03 s (median of 6). Run at once, or on a machine too busy for a build at low priority to get anywhere, they took as long as without it. The cost is CPU when nothing uses what it built: 2.3 s per save there, 45 s for a session's first state; when `giong check` and `giong test` follow, the total stays within 4% ([method and raw data](../bench/results/devkit/warm-2026-12-11/)).

## giong new

```sh
giong new <dir> [--template web|grpc|worker] [--db none|redis|sqlite|postgres|mysql[,redis]] [--tls] [--name NAME] [--no-git] [--no-ai] [--dry-run]
```

Writes a project that builds, passes `clippy -D warnings` and passes its tests from the first minute, then runs `git init` and `giong ai init` in it. Every project has one worker per core with graceful shutdown on `SIGTERM`, giong-mcp (off until `GIONG_MCP` is set), an end to end test, `.env.example`, a Dockerfile, a GitHub Actions workflow with the database services it needs, and a dev profile that builds faster: on a PostgreSQL, Redis and TLS service a clean debug build takes 12.6 s instead of 15.3 s and the target directory 296 MB instead of 640 MB (Rust 1.100, [method](https://github.com/giong-run/Giong/tree/main/bench/results/devkit/template-profile)).

| Template | What it is |
|---|---|
| `web` (default) | A JSON API on giong-web with `/health` (and `/ready` when it has a database): a users API on SQLite by default, or on PostgreSQL or MySQL with `--db` (with Redis as a cache when `redis` is added), counters on Redis (`--db redis`), or a hello service without a database (`--db none`). Migrations in `migrations/`, which the service applies at start. |
| `grpc` | A gRPC service from `proto/service.proto` with health and reflection, built by giong-grpc-build (no `protoc` to install). |
| `worker` | A job runner: jobs claimed from a table with `FOR UPDATE SKIP LOCKED` (PostgreSQL, or MySQL at READ COMMITTED), from a Redis list, or on a timer, with retries and backoff. The table comes from `migrations/`, which the worker applies at start. |

SQLite needs nothing installed or started: the database is the file `data/<name>.db`, made at the first start, compiled in through rusqlite (feature `bundled`). Its calls block, so the project's `src/db.rs` runs each one on giong's blocking lane (`giong::spawn_blocking`), with one write connection and a few read connections in WAL mode shared by every worker; the tests use a file of their own each, and the CI workflow starts no service. One copy of the service owns a file; for several machines start from `--db postgres`.

`--tls` serves HTTPS or gRPC over TLS when `TLS_CERT` and `TLS_KEY` are set. `sqlite`, `postgres` and `mysql` exclude each other, `grpc` takes no database and `worker` one, without `--tls`: anything else is refused with `GIONG-E5032` and the choices that work. The directory must be new or empty (`GIONG-E5031`); a write that fails takes back everything it made. Every combination is built, linted, tested on io_uring and on epoll against real databases, started and stopped with `SIGTERM` on every pull request.

## giong add

```sh
giong add <postgres|mysql|redis> [--dry-run]
```

Puts a store into the project you have, as `giong new --db` would have: one command, safe to run twice. In the project of the current directory (a member of a workspace when you are in one) it

- adds the crate to `Cargo.toml` in the form giong itself has there: the same version, a path beside it, or `workspace = true`;
- adds `DATABASE_URL` or `REDIS_URL` to `.env.example`, and to the package's `.env` when there is one (the workspace's is every member's, so `giong db up` writes the member its own); a key that is there already stays as it is, also when it is the workspace's file that has it, whose variables a member gets too (the address of another database in the workspace's `.env.example` is another member's, and does not count);
- writes the template's files: for PostgreSQL and MySQL `build.rs`, `src/migrations.rs`, `migrations/0001_init.sql` and a users API in `src/users.rs`, for Redis counters in `src/counters.rs`;
- prints the lines that connect them in your own code, each with its file and line (`snippets` in the JSON document; the line numbers are those before any of them is put in), then the commands that come next.

```text
$ giong add redis
Added Redis to api:

  changed     Cargo.toml  (+ giong-redis)
  changed     .env.example  (+ REDIS_URL)
  created     src/counters.rs

Your code is not edited. These lines connect it:
(The numbers are those of the files as they are now: start with the last of a file.)

src/lib.rs
  before line 23: pub mod db;
    mod counters;
  after line 28: pub struct State {
        pub redis: giong_redis::Pool,
...
```

It never edits Rust code and never replaces a file: one that is there already is named and left alone. Everything is worked out before the first write, and a step that fails puts back what was written. In a project that `giong new` wrote, the lines fit as printed. In a project laid out in another way, the worker and grpc templates included, it adds the crate, the variable and the migrations, and prints the lines that connect any service, without an example; where `build.rs` is the project's own, the migrations are not embedded and `giong db migrate` applies them. Nor are they embedded where `migrations/` holds files that are not named `NNNN_name.sql`, another tool's for example: the template's `build.rs` stops the build at such a file, so it is not written, and the output names the file. A crate that `Cargo.toml` has under another name (`pg = { package = "giong-postgres", .. }`) is called by that name in what is written and printed. With serde under another name there is no example, since serde's derive macros need its own.

A project has one SQL database: `postgres` and `mysql` are refused beside another one, SQLite included, with `GIONG-E5032`, and nothing changes. `giong new <name> --db postgres` starts a project on PostgreSQL with the same layout to move your code to. Redis goes with any of them. Other crates come with `cargo add`.

## giong ai init

```sh
giong ai init [--dry-run]
```

Teaches the project to coding agents: `AGENTS.md` (the Gióng rules and this project's commands, read by Codex, Copilot, Cursor, Gemini and others), `CLAUDE.md` (imports `AGENTS.md`), `.cursor/rules/giong.mdc`, the Gióng skill of this release in `.claude/skills/giong/`, and the `giong` server in `.mcp.json`. Run it again at any time: in a file you wrote it replaces only its own marked block, a whole file only while it carries its `giong:owned` line, and in `.mcp.json` it adds its server when missing and keeps everything else. A file it cannot read is left alone, and a `CLAUDE.md` that links to `AGENTS.md` stays a link; it writes through no other link (a repository can commit `.mcp.json` as a link to a file elsewhere) and says so (`GIONG-E5036`). It warns when the project uses another giong version than the command (`GIONG-E5038`).

## giong test

```sh
giong test [--quick] [--nextest] [--timeout SECS] [--sandbox | --no-sandbox] [-- cargo test arguments]
```

Runs `cargo test` with the variables of `.env` (those not already set; cargo and rustc settings stay out, `GIONG-E5088`), then on Linux again with `GIONG_DRIVER=epoll`, the driver a container without io_uring gets. Each failing test is a `GIONG-E5083` finding naming the driver it failed on, what it printed and the line where it panicked; the second run streams only its progress and results. A run longer than `--timeout` (1800 s; 0 for none; the build before the first run counts too) is stopped with every process it started, naming the tests still running (`GIONG-E5086`). `--quick` runs once, `--nextest` uses cargo-nextest.

## giong check

```sh
giong check [--no-clippy] [--sandbox | --no-sandbox] [-- cargo arguments]
```

Runs `cargo clippy` (or `cargo check`, when clippy is not installed or with `--no-clippy`) on every target of the workspace, with cargo's own warnings about the manifests (a dependency the code never uses: `cargo::unused_dependencies`), and adds giong's own checks of the source:

| Code | Finds |
|---|---|
| `GIONG-E5006` | a blocking call (`std::fs`, `std::thread::sleep`, `std::net::TcpStream::connect`, `std::process::Command`, `reqwest::blocking`, reading standard input) inside async code, where it stops every task of the worker |
| `GIONG-E5007` | a listener bound to a host name (`localhost:8080`), which binds whichever address the name resolves to first |
| `GIONG-E5008` | a `RefCell` borrow held across an `.await`, which panics when another task borrows it meanwhile |
| `GIONG-E5004` | a dependency that needs the Tokio runtime (`reqwest`, `sqlx`, `axum`, ...), at its line in Cargo.toml: it panics at its first call |
| `GIONG-E5078` | files that `cargo fmt --check` refuses, as the CI of a new project does: one warning for the whole project. A project in which most files differ hears it as a remark, unless its CI, a hook or a Makefile runs that check, and one with `disable_all_formatting` in `rustfmt.toml` not at all |

Code in `spawn_blocking`, threads and tests is left out. Fixes that can be applied as they are come as `edits` in the JSON document. While `giong dev` runs, its last build is in the report too.

## giong fix

```sh
giong fix [--dry-run] [--allow-dirty] [--sandbox | --no-sandbox] [-- cargo arguments]
```

Applies the fixes that need no judgement: the compiler's and clippy's machine-applicable suggestions and the `edits` of `giong check`'s findings, then looks again, up to three rounds, and formats the code with `cargo fmt` at the end, in the packages that the cargo arguments choose (not a project in which more than ten files and more than half of all differ, whatever its CI runs: it says so, and leaves `cargo fmt` to you). Each fix is applied whole or not at all, two fixes that touch the same code are never both applied, an edit outside the project is refused, and a file that changed while it ran is not written (`GIONG-E5082`). Nothing is written while the code does not compile (`GIONG-E5081`), and a round of fixes after which it no longer compiles is taken back. It refuses a git repository with changes that are not committed (`GIONG-E5080`), files git does not track and a repository without a commit included, unless `--allow-dirty`; `--dry-run` shows the diff. What it leaves needs a decision: `giong check` lists it.

## The build sandbox

```sh
giong check --sandbox
giong check --no-sandbox
```

A build runs programs that strangers wrote: the build script (`build.rs`) of every dependency, and every procedural macro, which runs inside the compiler. In the sandbox they have no network, see neither your home directory nor the `.env` files of your project nor variables that look like secrets, and write only their own output. One that asks for such a thing fails the build with `GIONG-E5089`, which names the crate and what it asked for, also when the crate hid that. A build script that fails over a variable or a file that it did not get has that beside its own error. Of the variables that `giong test` takes from `.env`, those that look like secrets reach no crate, and the others only your own crates and the macros they use. The sandbox needs Linux 5.19 or newer on x86-64 or arm64, and neither root nor a container; `giong doctor` says whether it works here, and has an error when it is asked for and does not.

It is off unless something switches it on, and the first of these that says anything decides:

1. `--sandbox` or `--no-sandbox`, on `giong check`, `test`, `dev`, `fix`, `bench` and `image`;
2. `GIONG_BUILD_SANDBOX`, for a machine or a CI job: `1`, `on`, `true` or `yes`, and `0`, `off`, `false` or `no`;
3. the project's line in `Cargo.toml`, for everyone who works on it.

```toml
[package.metadata.giong]
build-sandbox = true
```

In a workspace the line goes under `[workspace.metadata.giong]` in the workspace's `Cargo.toml`; a member's own is not read, and giong says so. `giong new` writes the line switched on where the sandbox works. Elsewhere, and in a member of a workspace, the line is a comment, and giong says why. `giong upgrade` follows the variable and the line when it checks that the project still builds.

One `giong dev` builds one way: `giong dev --background` that asks for another way than the one that runs ends with `GIONG-E5022`, and `giong dev status` says which it is. A changed line counts from the next build on. While cargo cannot read `Cargo.toml`, nothing is built.

A build that cannot be in the sandbox then fails with `GIONG-E5052` rather than run outside it. On macOS and Windows, which have no sandbox yet, a project's line is not a reason to fail: the build goes on without it and says so on standard error. The JSON document of a command that builds has `build_sandbox`: `on`, `by` (`flag`, `variable`, `project` or `null`) and `notes`.

What it does not do:

- The program that comes out is not sandboxed, and neither are the tests while they run: a hostile crate's code runs there as you. The sandbox stops what happens at build time only.
- It does not hide the rest of the project from your own crates and the macros they use: a `.env` in a directory without a `Cargo.toml`, or a token that a checkout left in `.git/config`. They cannot send it while the project is built, but a macro can put it into the program.
- `cargo build`, `cargo test`, an editor's rust-analyzer and the project's Dockerfile do not go through giong, so they build without it. cargo then takes what they built as it is: `cargo clean` before the first build in the sandbox has everything built in it.
- There is no exception for a single crate: one that has to download something in its build script needs `--no-sandbox`, which is for the whole build.
- `giong dev --warm` and cross builds with zig are not covered and refuse to run with it, and so does `giong upgrade` where it would build the `giong` command itself with `cargo install` while `GIONG_BUILD_SANDBOX` is on. `sccache` does not work inside it.
- `giong fix` shows the compiler's suggestions instead of applying them when procedural macros of others ran in that compiler, since a macro can write one (`GIONG-E5082`). Most projects that use serde's derive are such a project; `giong fix --no-sandbox` applies them.

How it works, what it was tested against and what it costs: [docs/design/build-sandbox.md](../docs/design/build-sandbox.md).

## giong doctor

```sh
giong doctor [--machine] [--offline]
```

Checks the Rust toolchain and the linker, the kernel and whether io_uring is allowed, whether [the build sandbox](README.md#the-build-sandbox) works, the locked-memory and open-files limits, and a container's seccomp profile; inside a project also the crates that need the Tokio runtime, a dev profile that writes full debug information (slow builds), `.env` against `.env.example`, the port the service uses, and the disk its builds take. Every problem comes with its code and its fix.

In a project that takes giong crates from crates.io, it also reads `Cargo.lock`: giong crates on different releases (`GIONG-E5091`), a newer giong release out (`GIONG-E5090`) and this command older than it (`GIONG-E5092`). The newest release comes from `cargo info giong`, with your cargo configuration, at most once a day (`~/.giong/cache/releases.json`); `--offline` or `CARGO_NET_OFFLINE=true` skips the question, and `GIONG_LATEST=1.5.0` answers it (a mirror, or a company that approves releases).

## giong upgrade

```sh
giong upgrade [--to 1.5.0] [--dry-run] [--offline]
giong upgrade --self [--to 1.5.0] [--dry-run]
```

Moves every giong crate of the project to the newest release (or `--to`). The giong crates are released together with one version, and a 1.x release only adds, so this is one step: the version of each giong dependency in every `Cargo.toml` of the workspace, written as you wrote it (`"1.4"` becomes `"1.5"`, `"~1.4.2"` becomes `"~1.5.0"`; comments, features and every other byte stay), `cargo update` of the giong crates to exactly that release, the release's `rust-version` against rustc and the project's own `rust-version`, and `cargo check`. If a step fails, every file is put back as it was (`.giong/upgrade/` holds the originals while it runs). Then the agent files `giong ai init` wrote are refreshed for the new release. It never moves back, across a major version, or past a pinned requirement (`=1.4.2`: `GIONG-E5095`); path and git dependencies are left to you. `--dry-run` lists the edits; `--offline` moves to this command's own release with cargo offline.

This command writes templates and agent files for its own release, so a release newer than the command updates the command first, then the new command moves the project. `giong upgrade --self` updates only the command, the way it was installed: from the install script's folder with the release archive (checked against its SHA-256, `GIONG_DOWNLOAD_URL` honoured), or with `cargo install giong-cli --locked --version x.y.z`. A command installed another way is left alone, with the command to use (`GIONG-E5096`). In `giong mcp`, `upgrade --dry-run` reads and `upgrade` writes; neither ever replaces the command.

## giong clean

```sh
giong clean [dir...] [--days N] [--all] [--dry-run]
```

Frees the disk old builds use and keeps what the next build needs: removes what cargo built with another Rust version, and incremental data unused for 14 days, from this project's build directory, or from every cargo build directory under the folders given (`giong clean ~/code`). `--days N` also removes units unused for N days, `--all` empties the build directory, `--dry-run` only says what would go. It understands both of cargo's build-directory layouts and touches only directories cargo made.

## giong cache

```sh
giong cache [status]
giong cache share [dir...]
giong cache fill
giong cache gc [--budget SIZE] [--dry-run]
```

Keeps one copy on disk of each dependency build for every project on the machine. Each Rust project builds its own copy of every dependency, and cargo never removes one; the build store replaces the files a registry or git dependency's build wrote with hard links to one copy in `~/.giong/store` whenever the bytes are the same. Each project keeps its own `target/`, so there is no shared lock to wait on, no binary of one project overwriting another's, and `cargo clean` in one project drops only that project's links. Cargo sees every build as fresh afterwards: the shared files get the same modification time in every project (2020-01-01 plus the unit's height in the dependency graph), so a unit stays newer than what it depends on. A build directory is changed only while giong holds cargo's own lock on it.

`giong dev` shares each build in the background once the service is ready, and runs `gc` once an hour. Before a dev build whose dependencies changed (the first one too), it also fills the project's `target/debug` with the dependency builds other projects already made, so a new project compiles only its own code: eight projects from `giong new`, built one after another, took 58.7 s instead of 131.0 s for their first builds and test builds, and a second web + SQLite project 3.1 s instead of 23.6 s (`bench/results/dev-first-build`). Cargo names each unit's directory after its own hash of everything that makes it, and checks the fingerprint inside before using it, so it builds again whatever differs. A unit comes only with its dependencies from the same project (or when the ones here have the same bytes), and release builds are never filled. `giong cache fill` does it by hand. `giong cache share` does it for projects already built, giong or not (`giong cache share ~/code`). `giong cache gc` removes what no project links any more, and when the builds of the projects giong knows use more than the budget (`--budget`, `GIONG_STORE_BUDGET`, default `30G`, `off` for none) frees what an older Rust built and incremental data unused for 14 days, then the whole build of projects not built for 14 days, the longest idle first; never the project `giong dev` serves, never a build cargo is using (of any cargo version), and only directories cargo marked as builds (its `CACHEDIR.TAG`). `giong cache` says what the store saves. `GIONG_STORE=off` turns it off; `GIONG_STORE_DIR` moves it (it must be on the same drive as the projects). Needs cargo 1.100 or later (its build-dir layout) and a `giong` built with Rust 1.89 or later; anything else is left as it is (`GIONG-E5025`).

## giong mcp

```sh
claude mcp add giong -- giong mcp
```

Serves giong's commands as tools to coding agents over the Model Context Protocol on standard input and output, each answering with the command's JSON document. The tools only read unless the server is started with `giong mcp --allow-writes`, which adds what changes the project but can be undone (`fix`, `clean`, `env init`, `db up`, ...); what destroys data or reveals secrets (`db reset`, `db down`, `clean --all`, `env get`, `--reveal`, `image --push`) is never a tool. Neither is `test`, which runs the project's own code (an agent runs `giong test` in its shell, where the person approves it), nor `new`, `add`, `ai`, `gateway`, `dashboard`, `serve`, `help` and `version`. `upgrade` is a tool with `--dry-run` (read-only) and, with `--allow-writes`, without it; `--self` never is. `dev` is a tool for `status`, `wait` and `logs` (read-only; not `logs --follow`, which does not return) and, with `--allow-writes`, `--background` and `stop`; `dev_status` reads `.giong/dev.json` as it is.

It speaks MCP 2026-07-28, where every request names its version and there is no handshake, and the versions that begin with `initialize`: 2025-06-18, 2025-03-26 and 2024-11-05.

The tools take named parameters: each command's flags by name (`{"dry-run": true}`, `{"lines": 100}`), `explain` its `code` (`{"code": "GIONG-E5009"}`), and `dev`, `db`, `env`, `record` and `cache` their subcommand as `action` (`dev`: `status`, `logs`, `stop`, `wait`; `db`: `up`, `down`, `status`, `new`, `migrate`, `reset`; `env`: `show`, `check`, `init`, `get`; `record`: `list`, `show`, `save`, `replay`; `cache`: `status`, `share`, `fill`, `gc`) with what follows it named: `name` for `db new`, `exchanges` for `record show` and `save`, `dirs` for `cache share`. An action the policy above refuses is still refused. `words`, the array of words after the command that the tools took before, is still accepted alone but deprecated; given with the named parameters it is a usage error (`GIONG-E5000` in the error's `data.code`). Commands without named parameters (`bench`'s URL, `clean`'s directories, `sandbox`) take their words as `words`.

Each tool's description is the command's summary and what the tool may do, so the tool list costs an agent about 16 KB of context (20 KB with `--allow-writes`). The usage is behind `giong <command> --help`, and a call with arguments the tool does not take is refused with JSON-RPC's invalid params (-32602) and the command's usage in the error's `data.usage`.

## giong routes and giong openapi

```sh
giong routes [--mcp ADDRESS] [--base-url URL]
giong openapi [--out FILE] [--title TEXT] [--mcp ADDRESS] [--base-url URL]
```

`giong routes` asks the running service which routes its giong-web apps serve: method, pattern, path parameters, streamed bodies, middleware, the line that added each route, and a curl line to try it. The service needs giong-mcp with its `web` feature; it is found through `.giong/dev.json` while `giong dev` runs, or `--mcp` (`GIONG_MCP` and `GIONG_MCP_TOKEN` otherwise).

`giong openapi` writes an OpenAPI 3.1 document from the same list: every path and method, path parameters, the coded problem+json answers giong-web makes itself (a parameter that does not parse, a body too long or not JSON, a handler that failed or timed out) and a curl sample per operation. Bodies are marked as not described, because giong-web reads them at run time and a guessed schema would mislead. Operation ids are unique, methods keep their case (only the standard upper-case ones are OpenAPI operations; others are listed under `x-giong-other-methods`), and routes of one shape share one path.

## giong record

```sh
giong record list [--route TEXT] [--method M] [--status 404|4xx] [--limit N] [--from LOG]
giong record show NUMBER
giong record save NUMBERS|3-7|last|all [--name NAME | --out FILE] [--append | --force] [--keep-secrets]
giong record replay [FILE...] [--base-url URL] [--timeout-ms N]
```

Turns real requests into tests. Add giong-web's `Record` middleware to the router; while `giong dev` runs, every answered request is written to `.giong/dev.log` with its headers and bodies, secret headers redacted. `list` and `show` read them, the log's older part (`.giong/dev.log.1`, where it moves at 16 MB) first, and `save` writes the chosen ones to `tests/recorded/<name>.json` as cases:

- dates, UUIDs, hex ids and tokens the service made become placeholders such as `{{uuid}}` and `{{time}}`
- an id the service made and a later request uses is captured (`{{capture:user_id}}`) and filled in again, so the cases pass against a service whose ids start elsewhere
- values the request itself sent stay literal, and the answer refers to them by name (`"no user {{user_id}}"`)
- secrets stay out of the file: redacted headers, and request fields whose names say secret (`password`, `token`, `api_key`, `client_secret`, `card_number`, `cvv` and the like) in the query, a form or a JSON body, are read from `GIONG_RECORD_<NAME>` when the cases run (`card.number` from `GIONG_RECORD_CARD_NUMBER`); such fields in answers become `{{string}}`
- `save` refuses, with `GIONG-E5050`, to write a value that still looks like a secret: a card number (by the Luhn check), a JWT, or a value under a secret name. `--keep-secrets` saves it anyway, for test values such as the `4242 4242 4242 4242` test card

`replay` sends the cases in order to the running service (or `--base-url`; from `.giong/dev.json` it takes only an address on this machine, so a cloned repository cannot send your environment's values elsewhere) and checks each answer: the status, `Content-Type`, the headers recorded and the body field by field. A difference is a `GIONG-E5066` error at the case's line with the expected and actual values, so `giong record replay` fails a CI run the way a test does. Case files are plain JSON, meant to be read, edited and committed.

## giong sandbox check

```text
GIONG_EFFECTS_LEARN=effects.learned cargo test
giong sandbox check effects.manifest effects.learned
```

A service built with giong's `unstable-grants` feature can give the runtime an effect manifest (`Builder::effects`, read with `GrantBuilder::rules`): the directories it may read or change, the ports it may listen on and connect to. `giong::sandbox::seal()` turns it into kernel rules. Run the service or its tests with `GIONG_EFFECTS_LEARN` set and the run refuses nothing and adds each effect it had to the file, as manifest lines (`connect db.example.com:5432`, `connect_private` for a name that led into a private network, `files "/srv/my docs" read-only`). `giong sandbox check` then fails (`GIONG-E5026`, exit 1) for each effect no manifest rule allows, so a CI run catches the code reaching for something the sealed service would be refused. Rules the run did not use are listed as `GIONG-E5027`, without failing. A path through a symbolic link is learned as where it leads, since a rule names no link. A socket or a program in a directory that the run changed is left out, with a word on stderr: no manifest takes one beside that directory. Remove the learned file before the run: each process adds its lines.

## giong dashboard

```sh
giong dashboard [--port N] [--mcp ADDRESS] [--base-url URL] [--log FILE]
```

One page in the browser for the service `giong dev` runs in this project, on `http://127.0.0.1:7700` (or the first free port of the nine after it; `--port N` takes that port or fails with `GIONG-E5053`):

- the build state and the last compiler error
- the live request log, with status and time taken, and bodies when `Record` is on; each request can be copied as curl, sent again, or saved as a `giong record` case
- routes, with a Try button, curl lines and an OpenAPI download
- workers and tasks by the line that spawned them, with a one-second profile
- connection pools, the service's own output, and its warnings with their error pages
- a box to send any request to the service

It reads what the service already gives, its output and its giong-mcp, so the service runs no extra code for it. Only the person who started it can use it. It listens on 127.0.0.1 and answers only a loopback `Host`. Each start makes a random token, which is part of the address printed (`http://127.0.0.1:7700/#t=...`), and the API refuses any request without it (`GIONG-E5051`). The token comes after `#`, so no request line, log or `Referer` carries it, and the page takes it out of the address bar once read. A web page cannot read the dashboard or send requests through it, and neither can another program or user on the machine, though the request log holds bodies. `giong dev --ui` starts it with the service and prints its address.

## giong db

```sh
giong db up            # a development PostgreSQL, MySQL or Redis in Docker or Podman (SQLite: nothing to start)
giong db new add_users # migrations/0002_add_users.sql
giong db migrate       # apply what is new; giong db status shows what is applied
giong db down          # stop it; --volumes also deletes the data
```

Starts the databases the project depends on in containers, with a random password, a free port and a volume, and writes `DATABASE_URL` or `REDIS_URL` into `.env` (owner-only, git-ignored). Each checkout gets its own container, named after the package, the engine and a short hash of the project's path (`giong-shop-postgres-3fa2c1`), so two copies of a project never share a database. The container is recorded in `.giong/processes.json`: `giong dev status` lists it and `giong dev stop` stops it, keeping its data; the next `giong dev` starts it again. A workspace has one such record, at its root, for the databases of all its members. Migrations are forward-only SQL files `migrations/NNNN_name.sql`; each PostgreSQL file runs in one transaction (unless its first line is `-- giong:no-transaction`), each applied file is recorded with its SHA-256 checksum, a changed applied file is refused, a failing one names its line, and one without a statement yet (as `giong db new` writes it) is left for when it has one. With a `DATABASE_URL` of your own, `migrate` and `status` work on that database. `giong db reset --yes` empties a database `giong db up` started. The services `giong new` writes (SQLite, PostgreSQL or MySQL) apply the same files themselves when they start, recorded the same way, so the command and the service each skip what the other applied and both refuse a changed file (`GIONG-E5043`); copies of a service that start at once, and `giong db migrate`, take turns through a lock in the database (a PostgreSQL advisory lock, MySQL's `GET_LOCK`, waited for at most 60 seconds), so each file runs once. Without `psql`, `mysql` or `sqlite3` installed, `migrate` and `status` say so, and the service needs none of them.

SQLite (a project that depends on rusqlite) has no server: `giong db up` only writes `DATABASE_URL=sqlite:data/<name>.db` into `.env` when it names no SQLite file yet, and without it `migrate` and `status` use the file the service opens by default. They run through the `sqlite3` shell (apt install sqlite3, brew install sqlite; macOS has it), each file in one transaction. `giong db reset --yes` needs no shell: when the file is inside the project, it moves what is in it aside, with its `-wal` and `-shm`, to a file with the time in its name (`data/api.db-before-reset-20261225T014006Z.db`), deletes nothing and leaves an empty database, where a service from `giong new` makes its tables at its next start. `giong dev` stops its service for the reset. While another program (a service started by hand, a database viewer) reads or writes the database, or has it open in WAL mode or on Windows, the reset is refused (`GIONG-E5033`) and nothing changes; one that has it open otherwise goes on with the emptied database. A relative name counts from the directory `giong dev` starts the service in: the project, or the root of the workspace for a member, so both have the same file open. `cargo run` in the member's directory counts from there instead: `giong db status` says so when it finds the file only there.

A `giong dev` that runs in the project starts the service again after a reset of SQLite. When the service did not start for want of its database, `giong db up`, `migrate` and `reset` have it started again too, with no source file saved. `giong dev --once` neither stops its service for a reset nor starts it again.

## giong env

```sh
giong env [show|check|init|get <KEY>]
```

The service's configuration comes from the environment only; `.env` is for development. `show` lists every key of `.env.example`, `.env` and the environment with where its value comes from, secrets masked (`--reveal` shows them). `check` reports a key with no value at the line of `.env.example` that lists it, a key only in `.env` (but not `GIONG_RECORD_*`, the secrets `giong record replay` reads), and a line `.env` cannot read. `init` writes `.env` from `.env.example`, and leaves an existing `.env` as it is (its JSON then says `"written": false, "reason": "exists"`); `get` prints one value for scripts. In a member of a workspace it reads the root's files too, as `giong dev` does, and says which file a value or a finding is from; `init` writes the member's own.

## giong top

```sh
giong top [--interval 1000] [--once] [--profile <ms>] [--tasks 20]
```

The running service seen from inside, through its giong-mcp: workers (tasks, I/O in flight, polls), memory, threads and descriptors, the tasks by the line that spawned them, pools, and warnings, such as a worker stuck in one task (`GIONG-E5055`). Redraws every second; one snapshot with `--once`, `--json` or when the output is not a terminal. Nothing is recorded while nobody watches, and nothing needs a rebuild.

## giong bench

```sh
giong bench [<url>] [--rate <n>|auto|max] [--conns 50] [--duration 10] [--sandbox | --no-sandbox]
giong bench --against main [--rounds 5] [--max-regression 5]
```

Load at a fixed rate, with each request's latency counted from when it was due, so a stall is charged for every request behind it (no coordinated omission): p50, p99, p99.9 and the maximum. `auto` finds the most the service answers and measures at half of it; `max` measures throughput. Without a URL it builds the service in release mode and starts it on a free port with every core, and without `--path` it measures `/health`, or `/` where that does not answer with success, and says which. Where neither does, it stops, and names the GET routes to choose from where the service's giong-mcp lists them (not on Windows): a route that nobody named gets no load, because it may call somebody else's service. The request goes out by itself first: a path the service refuses ends the run before any load (`GIONG-E5063`). The URL of a service that `giong dev` runs is that of a debug build, and the report warns so (`GIONG-E5077`). `--against <ref>` builds that commit too and alternates the two builds round by round; `--max-regression` fails only when the change is slower in every round of at least three. Every round goes to `.giong/bench/<time>.csv`. The load generator shares the machine with the service: numbers to publish come from two machines.

## giong image

```sh
giong image [--tag name:tag] [--add static,migrations] [--load] [--push ghcr.io/owner/name:tag] [--sandbox | --no-sandbox]
```

An OCI image of the service without Docker or a Dockerfile: one layer with the release binary at `/app`, CA certificates and a nonroot user, no shell, and `LISTEN=0.0.0.0:<port>` set as the Dockerfile from `giong new` sets it (for a SQLite project, the file in a `/data` volume, as there too); static with musl when that target is installed (`rustup target add x86_64-unknown-linux-musl`), else with this machine's glibc libraries. The same source gives the same digest. `--load` hands it to Docker or Podman, `--push` to skopeo, crane, Docker or Podman.

## giong serve and giong gateway

```sh
giong serve <model> [--engine llama.cpp|ollama|mlx|vllm|sglang] [--port 4000]
giong gateway [--config gateway.json] [--listen 127.0.0.1:4000]
```

OpenAI's API (`/v1/chat/completions`, `/v1/completions`, `/v1/models`) and Anthropic's (`/v1/messages`) in front of local model engines, from [giong-gateway](../giong-gateway/README.md). `giong serve` runs one model on 127.0.0.1: a `.gguf` file (llama.cpp's `llama-server`), a Hugging Face id (MLX's `mlx_lm.server` on macOS, else `llama-server -hf`, else `vllm serve`; a GGUF repository or an MLX one goes to its engine) or an Ollama name such as `qwen3:8b` (the Ollama server already running, else `ollama serve`). The engine starts on the first request and stops with the gateway; an engine that is not installed is `GIONG-E4414`, with the command that installs it. `giong gateway` serves the models of a configuration file. Both run the `giong-gateway` command with the same words, so it needs `cargo install giong-gateway` (`GIONG-E5099` without it); neither is a `giong mcp` tool, as both serve until stopped.

## Error codes

The command reports `GIONG-E5000` to `GIONG-E5099`; each has a page in [docs/errors](https://github.com/giong-run/Giong/blob/main/docs/errors/README.md) and in `giong explain`. Its findings can also carry the runtime's own codes, such as `GIONG-E0001` when io_uring is blocked.

## License

MIT or Apache-2.0, at your option.
