### Security

- **giong** (`unstable-grants`): a command under a capability grant cannot set a variable to a new
  value. It could set `LD_PRELOAD`, `BASH_ENV`, `GIT_SSH_COMMAND` or the like, and a rule for one
  program was one for every program. It may leave variables out.
- **giong** (`unstable-grants`): `GrantBuilder::files` refuses `/`, `/proc`, `/sys`, `/dev` (but
  `/dev/shm`) and a directory on a file system of the kernel, or with one mounted in it (proc, sysfs,
  cgroups, the devices), whose files give the memory and the environment of the process, the disks and
  the settings of the machine; `GrantBuilder::run` a program, and `connect_unix` a socket, that the same
  grant lets the work replace.
- **giong** (`unstable-grants`): `GrantBuilder::run` refuses a path that leads through `/proc`, `/sys` or
  `/dev`, links followed. A rule for `/proc/self/fd/7` was one for every program that the work could
  open. Name the program itself: for the one that is running, what `std::env::current_exe()` gives.
- **giong** (`unstable-grants`): no path under a grant goes through a symbolic link, the path of a rule
  neither. `files` and `connect_unix` followed the links that were there when the grant was built,
  which work under another grant could have left. The error says where the link leads.
- **giong** (`unstable-grants`): `grant::check` says `Ok` for a path only where the system goes to the
  granted file: the path is absolute, without `..`, and no part of it is a symbolic link, and the
  directory is still the one that the grant was built for. It compared the path as text. To change the
  granted directory itself is refused, so a caller that removes `root.join(name)` does not lose `root`
  by an empty name.
- **giong** (`unstable-grants`): two grants in force with a rule for one path allow nothing there when
  another directory took its place after the first of them was built. The work went on in the directory
  of one of them, which the other had never held.
- **giong** (`unstable-grants`): a refusal is one line in which every character can be seen, and of a
  long target or of many rules it has the start. A path or a host name with a line break or an escape
  character in it, which somebody sent, wrote lines of its own to the log and the terminal. A name with
  a space in it is in double quotes, so that it does not read as the advice of the refusal.
- **giong** (`unstable-grants`): a file is not created with the set-user-ID or set-group-ID bit under
  a grant.

### Added

- **giong** (`unstable-grants`): a refusal, `grant::Decision` (`rule`) and giong-mcp's `grants` tool
  have the rule that is missing, as a line that `GrantBuilder::rules` takes.

### Changed

- **giong** (`unstable-grants`): `GrantBuilder::run` takes the absolute path of a program that exists.
  A name was looked up in `PATH` when the program was started; the error has the path it leads to.
- **giong** (`unstable-grants`): a grant with a rule that says something else than it gives does not
  build: a read-only directory, a socket or a program beneath a read-write directory, and a file in the
  place of a directory. The error names all such lines and what to write instead.
- **giong** (`unstable-grants`): the lines that an audit grant writes to stderr are
  `{"giong":"grant-audit","grant":"..","rule":"..","for":".."}`, one for each rule that is missing, with
  the first effect that needed it, or `"rule":null` with `"why"` where there is none. They had the
  effect and its target alone. A path through a symbolic link beneath a granted directory has a line
  now. A connect to an address that the work looked up has none, as the rule for the name gives it.
  After 1024 lines one more says that there are others.
- **giong** (`unstable-grants`): `Access` has no order (`PartialOrd`, `Ord`).
