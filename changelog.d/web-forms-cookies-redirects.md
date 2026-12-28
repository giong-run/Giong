### Added

- **giong-web**: `Req::form::<T>()` (feature `serde`) reads what an HTML form sends
  (`application/x-www-form-urlencoded`) into a struct, as strictly as `Req::query`: a field that is
  read appears once, and a mistake is a `400` or `422` that names it. A checkbox is a `bool`.
- **giong-http, giong-web**: cookies. `Request::cookie` and `Req::cookie` read one,
  `Response::cookie(SetCookie::new(name, value))` sets one, which unless told otherwise scripts
  cannot read, other sites cannot use and only HTTPS carries (`HttpOnly`, `SameSite=Lax`,
  `Secure`). A value that would start an attribute of its own is refused, and so is a cookie that
  browsers would drop without a word.
- **giong-http, giong-web**: `Response::redirect(303, "/orders/7")`. What no URL can hold is
  percent-encoded, so no location can start a header of its own.
- **giong-web**: `Req::query` and `Req::form` also read `Vec<(String, String)>`: every key with its
  value, in order, for keys that repeat on purpose.
