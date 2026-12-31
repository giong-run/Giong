### Added

- **giong-grpc** (`unstable-grants` of giong): a call that a capability grant refuses fails with the
  status `INTERNAL`, whose `error_code()` is `GIONG-E0053`, and not with `UNAVAILABLE`, which asks for
  another try. `giong::grant::is_refusal` finds the refusal in the `Status`.
- **giong-durable** (`unstable-grants` of giong): `giong::grant::is_refusal` finds the refusal of a
  grant in the error of a journal. What a step or a workflow failed with is kept as text, and is no
  refusal for it, the first time as after a crash.
- **giong** (`unstable-grants`): `GrantBuilder` is `Debug`: its label and its rules, and of a secret the
  name.

### Changed

- **giong** (`unstable-grants`): on Windows `GrantBuilder::build` refuses `files` and `connect_unix`,
  until the tests that try to get around such a rule have passed there. Open the file outside the grant,
  and give the work the `File`.
- **giong-redis** (`unstable-grants` of giong): where grants alone keep a client from the sentinels, or
  from the primary they name, it says so at once. It asked again until the connect timeout was over.

### Fixed

- **giong-http**, **giong-postgres**: an error to which a hint or the place it came from was added could
  lose its source but for the text of it. It keeps the source itself, so `raw_os_error()` is there, and
  `giong::grant::is_refusal` finds a grant in it.
