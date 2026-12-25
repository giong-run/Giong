### Fixed

- **giong-cli**: `giong dev` watches every file the build read, wherever it is: what `include_str!`
  or a build script's `rerun-if-changed` names outside the project, code behind a symbolic link, a
  `.env` that is one, and a file that git ignores but the binary has in it, such as a front end's
  `dist`. A save there was not seen, and `giong dev wait` said that the files as they are now serve.
- **giong-cli**: `giong dev` no longer builds without end when a build script writes code into
  `src/`, or starts the service again without end when it writes a file in the project as it starts.
- **giong-cli**: `giong dev` skips what every `.gitignore` of the repository names, not only the one
  at the top of the project: each file a front end's dev server wrote restarted the service. It also
  skips Vim's other swap files, Emacs' auto-save files, Kate's swap files and `.DS_Store`.
- **giong-cli**: on Linux, a save in a directory put in the place of one that was moved away is seen
  at once, not up to 2 s later, and does not end the use of file events.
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
