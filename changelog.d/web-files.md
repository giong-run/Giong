### Added

- **giong-web**: `files::Dir` serves a directory of static files, and `files::send` answers with
  one file. Broken downloads go on and videos can be sought in (`Range`, `If-Range`), a browser's
  copy that still holds is not sent again (`ETag`, `Last-Modified`, `304`), and a single-page
  application's addresses get its `index.html` (`Dir::fallback`). `..`, symbolic links and names
  that start with a `.` are never served.
- Error codes `GIONG-E1222` (no such file), `GIONG-E1223` (range past the end) and `GIONG-E1224`
  (the file has changed).
