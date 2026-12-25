### Fixed

- **giong-cli**: `giong db` and `giong bench` count a relative SQLite path from the directory
  `giong dev` starts the service in, the root of the workspace. In a member, `giong db status` said
  that the file the running service had open is not made yet, `giong db reset` left it alone, and
  `giong bench` started the service on another, new file.
- **giong-cli**: a database that `giong db up` started in a member of a workspace is recorded at the
  root of the workspace, so `giong dev status` lists it, `giong dev stop` stops it and the next
  `giong dev` starts it again.
- **giong-cli**: the tools of `giong mcp` go on working after `giong upgrade --self` replaced the
  command, where on Linux every call failed until the agent's session was started again. A line that
  is not UTF-8 gets a JSON-RPC error instead of ending the server, and a `dir` that is not there is
  named.
- **giong-cli**: `giong routes`, `giong top` and `giong openapi` say that `giong dev` runs and why
  nothing serves after a build that failed, or that the service has a `GIONG_MCP` of its own, not
  that `giong dev` has to be started.
- **giong-cli**: a command from another tool gets the right hint. `giong list` was told
  `giong test`, `giong ci` `giong ai` and `giong docker` `giong doctor`; words such as `runserver`,
  `studio`, `makemigrations` and `audit` name the command, or the tool, that does it.
- **giong-cli**: `giong ai init` no longer calls files current that it could not write or read,
  `giong upgrade --dry-run` no longer says `Would nothing`, and `giong explain E0425` says when it
  is `rustc` that is missing.
- **giong-cli**: an empty `GIONG_LATEST` counts as not set, where `giong upgrade` refused to run.
- **giong-cli**: on Linux and macOS no `.giong` directory of another user, in `/tmp` for example, is
  taken for the project's when a command looks for the running `giong dev` above the directory it is
  said in. When that user left a `Cargo.toml` beside it, so that cargo takes the directory for a part
  of that project, `giong dev` and its words fail with `GIONG-E5001`. In a project that several users
  share they work in its root, unless everyone may write there. And `giong dev stop` stops only
  containers that `giong db up` named, whatever a cloned project's `.giong/processes.json` lists.
- **giong-cli**: in a project that several users share, the `giong dev` of another user counts as
  running. `giong dev status` called it stopped, `giong dev stop` deleted its state, and a second
  `giong dev` started beside it.
- **giong-cli**: `giong env` and `giong db` in a member of a workspace go on with the settings of the
  workspace while cargo cannot read it, for example because another member's Cargo.toml is half
  written.
