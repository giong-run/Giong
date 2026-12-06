### Changed

- **giong-mcp** and **giong-cli** read and write JSON with giong-json instead of serde_json.
  giong-mcp's own dependencies go from 9 crates to 5 (serde_json, serde_core, itoa, memchr
  and zmij leave; giong-json joins) and giong-cli's from 11 to 3. The JSON they read is now
  read as strictly as giong-json reads it: a JSON-RPC request to giong-mcp, or a file
  giong-cli reads such as `.mcp.json`, that repeats a key is refused with a parse error
  where serde_json kept the last value. Objects keep their keys in the order written.
