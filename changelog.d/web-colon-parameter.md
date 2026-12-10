### Changed

- **giong-web**: a route pattern with a segment that is `:` followed by a parameter name,
  such as `/hello/:name`, now panics where the route is added with `GIONG-E1201`:
  "segment `:name` is plain text here; a parameter is written `{name}` (`/hello/{name}`)".
  Other routers (Express, axum before 0.8) write a parameter that way, and agents carry
  the habit over, but giong-web read the segment as plain text: the route was added
  without complaint and answered only a request for the literal path `/hello/:name`, so
  `/hello/ana` got a `404` with no hint why. A `:` anywhere else in a segment stays plain
  text (`/a:b`, `/:`, `/:1`, `/::name`), and the router's documentation now says exactly
  which spelling is refused. A service that really serves a literal `:name` segment can
  no longer route it with plain text; a parameter (`/hello/{name}`) that checks the value
  does the same.
