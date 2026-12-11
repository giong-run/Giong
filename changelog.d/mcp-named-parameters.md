### Changed

- **giong-cli**: `giong mcp`'s tools take named parameters, so an agent no longer has to know
  the order of a command's words: `explain` takes a required `code`
  (`{"code": "GIONG-E5009"}`); `dev` an `action` (`status`, `logs`, `stop`, `wait`) and an
  integer `lines`; `db`, `env`, `record` and `cache` an `action` from their subcommands, with
  `name` for `db new`, `exchanges` for `record show` and `save`, and `dirs` for
  `cache share`. This changes the tools' input schemas. What each tool may do is unchanged:
  an action its policy refuses is refused as before. A call with arguments a tool does not
  take is refused with the parameters it takes, and its JSON-RPC error carries
  `data.code: "GIONG-E5000"` and the command's usage.

### Deprecated

- **giong-cli**: the `words` argument of `giong mcp`'s tools that now have named parameters.
  It is still accepted alone and does what it did; given together with the named parameters
  it is refused as a usage error (`GIONG-E5000`).
