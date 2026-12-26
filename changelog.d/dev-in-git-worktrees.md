### Fixed

- **giong-cli**: `giong dev status`, `wait`, `logs` and `stop` said in a git worktree inside the
  project, such as the `.claude/worktrees/<name>` a coding agent makes, are about that worktree.
  With nothing running there they answered for the main checkout, so `stop` stopped the wrong
  service. A save in such a worktree no longer rebuilds the main checkout's service either; a
  submodule is still watched.
- **giong-cli**: `giong dev` stops the service and leaves three seconds after its project's
  directory was deleted or moved. It kept running, and the service kept its port, with no
  `giong dev stop` that could name it.
- **giong-cli**: when `giong dev` of another project holds the port, `GIONG-E5014` suggests
  another port for this one first, no longer `giong dev stop --all`, which stops services someone
  else started. `giong ai init` and the skill tell agents the same: one `giong dev` per checkout.
  New projects keep `.claude/worktrees/` out of git.
