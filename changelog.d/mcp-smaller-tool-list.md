### Changed

- **giong-cli**: `giong mcp`'s tool list is about 40% smaller: each tool's description is now
  the command's summary, what the tool may read and write and what it never does, and
  "Run `giong <command> --help` for details", without the usage paragraph; a flag's schema
  description leaves out its default. The raw `tools/list` line went from 26,300 to 15,617
  bytes read-only and from 32,317 to 19,316 with `--allow-writes`, the new named parameters
  included. The usage is not lost: a
  call with arguments a tool does not take is refused (-32602) with the command's usage in the
  error's `data.usage`.
