### Fixed

- **giong-cli**: `giong dev` watches the packages outside the project that the service is built
  from by path (path dependencies and `[patch]` entries with a path). A save there was not seen,
  and `giong dev wait` said that the files as they are now serve while the old code answered.
- **giong-cli**: in a workspace, `giong dev`, `giong test`, `giong env`, `giong db`,
  `giong doctor` and `giong bench` read the member's own `.env` and `.env.example` besides the
  root's, and the member's values win. `giong dev` read only the root's, so a `LISTEN` or a
  database of the member did not count.
- **giong-cli**: `giong routes`, `giong top`, `giong record` and `giong openapi` find the running
  service from the directory of a workspace member, where they said that none runs (`GIONG-E5057`,
  `GIONG-E5065`).
- **giong-cli**: `giong dev --background` that asks for another binary, `--release`, address or
  number of workers than the one that runs is an error (`GIONG-E5022`) with the commands to run. It
  said that giong dev already runs and exited with 0, while the other service answered.
- **giong-cli**: a `LISTEN` changed in `.env` moves the service that `giong dev` runs. It
  restarted on the old address and called that the new files.
- **giong-cli**: `giong dev` builds incrementally when `CI` is set, as the shell of a coding agent
  may have it. Cargo 1.99 and later turn that off, so every save compiled the whole crate.
  `giong test` does the same where `giong dev` runs or ran, so that each takes what the other
  compiled.
- **giong-cli**: on Linux and macOS no `.giong` directory of another user, in `/tmp` for example, is
  taken for the project's when a command looks for the running `giong dev` above the directory it is
  said in. When that user left a `Cargo.toml` beside it, so that cargo takes the directory for a part
  of that project, `giong dev` and its words fail with `GIONG-E5001`. In a project that several users
  share they work in its root, unless everyone may write there.
