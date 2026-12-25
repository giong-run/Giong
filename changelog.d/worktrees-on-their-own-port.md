### Changed

- **giong-cli**: `giong dev` in a linked git worktree takes the next free port when the one in
  `.env` or `.env.example` is in use, and says which and by whom. The files name the same port in
  every worktree, so the second one was refused with `GIONG-E5014`: several branches, or several
  coding agents, can be served at once now without `--listen`. An address from `--listen` or the
  environment, and a project that is not a worktree, are as before.
