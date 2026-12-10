### Fixed

- **giong-cli**: the README and `giong help` no longer say that `giong mcp` serves every
  command as a tool. `test` is deliberately not one (it runs the project's own code), nor are
  `new`, `ai`, `dashboard`, `help` and `version`; the README now says which commands are tools
  and which only with `--allow-writes`.
