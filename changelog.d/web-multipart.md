### Added

- **giong-web**: `Req::multipart` and `Req::multipart_with` read a `multipart/form-data`
  body (RFC 7578: file uploads, forms) one part at a time, and each part's data as it
  arrives: on a route of a router with `stream_bodies` the upload comes off the connection as
  the handler asks for it, so a large file is never held in memory whole. `Field` gives the
  name, the file name (only its last component, so it cannot name another directory), the
  content type and any header, and the data by `chunk`, `bytes` or `text`. Every size is
  bounded (`MultipartLimits`: 1,000 parts, 1 MiB per field, 8 KiB of headers per part by
  default; files by the route's body limit). New codes `GIONG-E1214` (malformed form, `400`)
  and `GIONG-E1215` (over a limit, `413`). A new fuzz target, `multipart`, checks that reading
  a body whole and in pieces gives the same parts.
  It parses a 100 MiB upload at 4,059 MB/s, 2.36 times multer's 1,720 MB/s (the parser axum
  uses), measured in `bench/results/web-multipart`.
