### Changed

- **giong-cli**: `giong dev` in a linked git worktree takes the next free port when the one in
  `.env` or `.env.example` is in use, and says which and by whom. The files name the same port in
  every worktree, so the second one was refused with `GIONG-E5014`: several branches, or several
  coding agents, can be started and served at once now without `--listen`, and `giong doctor` does
  not warn about that port there. An address from `--listen` or the environment, and a project
  that is not a worktree, are as before.

### Fixed

- **giong-cli**: where the service binds its port by itself (on Windows, or with a giong older
  than 1.5), `giong dev` says `ready` for its own service only. Another `giong dev`'s service
  that was first at the port was taken for it. The port is in use then (`GIONG-E5014`), and so
  is one that Windows refuses with `os error 10013`.
