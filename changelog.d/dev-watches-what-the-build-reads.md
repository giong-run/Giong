### Fixed

- **giong-cli**: `giong dev` watches every file the build read, wherever it is: what `include_str!`
  or a build script's `rerun-if-changed` names outside the project, code behind a symbolic link, a
  `.env` that is one, and a file that git ignores but the binary has in it, such as a front end's
  `dist`. A save there was not seen, and `giong dev wait` said that the files as they are now serve.
- **giong-cli**: `giong dev` no longer builds without end when a build script writes code into
  `src/` or makes a front end that differs each time, or starts the service again without end when
  it writes a file in the project as it starts or ends, files with a new name each time included.
  After four builds or starts in a row for such a file, up to eight when the service writes it only
  as it ends or right after its start, it is left out when it is written then, and only then.
  `own_files` in `giong dev status --json` names it. For a file that the service writes later than
  that, and is started again for each time, a note says to list it in `.gitignore`. A file that the
  build reads, a `Cargo.toml`, a `Cargo.lock` and a `.env` are left out only when a build script
  writes them.
- **giong-cli**: `giong dev` sees the saves in a project whose own `.gitignore` ignores all of it
  (`*`), as one has it that is to stay out of every repository. It saw none. What else that file
  names is left out as before.
- **giong-cli**: a `.env` that is replaced by a link while `giong dev` runs is read at once, and a
  save of the file behind it is seen.
- **giong-cli**: `giong dev` skips what every `.gitignore` of the repository names, not only the one
  at the top of the project: each file a front end's dev server wrote restarted the service. It also
  skips Vim's other swap files, Emacs' auto-save files, Kate's swap files and `.DS_Store`.
- **giong-cli**: on Linux, a save in a directory put in the place of one that was moved away is seen
  at once, not up to 2 s later, and does not end the use of file events.
- **giong-cli**: on macOS, a save in the last milliseconds of a build is noticed also when cargo has
  written `Cargo.lock` just then. The build without it was started, and then the next one.
- **giong-cli**: a save made while the first build of `giong dev` still ran was built together with
  the `Cargo.lock` that build wrote, and so was not given up when another save followed.
- **giong-cli**: a variable of `.env` with a comment and no value (`KEY= # to fill in`) is empty. The
  comment was its value.
- **giong-cli**: the page of `GIONG-E5020` named a flag that `giong dev` does not have.

### Changed

- **giong-cli**: `giong dev` waits, for 2 s at most, while git writes the files. A rebase of ten
  commits is one build instead of up to seven.
- **giong-cli**: `giong dev` looks only at the file a save was told of, not at every file of its
  package: in a project of 20,000 files a save starts its build after 30 ms instead of 200.
