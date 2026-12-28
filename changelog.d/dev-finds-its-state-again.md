### Fixed

- **giong-cli**: `giong dev` is found again when its `.giong` was deleted while it runs, as `git
  clean -fdx` does. `giong dev status` and `stop` said that nothing runs, and a second `giong dev`
  was refused the port by a service that nothing could name any more, or served a git worktree
  twice. The next command of the project now has the runner write `.giong` again, with the
  database container and the password that `giong db up` recorded there, so that `giong dev stop`
  stops the container and the next `giong dev` starts it. `giong dev status --all` lists the runner
  too. When `target` was deleted together with `.env`, `giong dev` builds instead of failing with
  `GIONG-E5017`, and `GIONG-E5019` names `giong dev restart` for a service whose giong-mcp socket
  was deleted.
- **giong-cli**: `giong dev stop` says so when the database container was removed by hand, and
  forgets it. It said that the container was stopped and its data kept.
- **giong-cli**: a member of a workspace that does not lie below its root (`package.workspace` in
  its `Cargo.toml`) finds the `giong dev` of the workspace. `giong routes`, `top` and `record` said
  that nothing runs, and `giong db` did not have the service started again.
