### Fixed

- **giong-cli**: `giong mcp`'s `explain` tool also takes its code as `{"code": "GIONG-E5009"}`,
  the way agents pass it, besides `{"words": ["GIONG-E5009"]}`. An option a tool does not
  have, such as `dev` with `{"args": ["logs"]}`, is refused with the parameters the tool takes.
