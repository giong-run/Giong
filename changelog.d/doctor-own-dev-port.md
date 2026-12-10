### Fixed

- **giong-cli**: `giong doctor` no longer warns (`GIONG-E5014`) that the port in `.env` is in
  use when the project's own `giong dev` serves there. When another process holds it, the fix
  names that process (and its project when it is another `giong dev`), as `giong dev` does,
  rather than suggesting `ss -ltnp`.
