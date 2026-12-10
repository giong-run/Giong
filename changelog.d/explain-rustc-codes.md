### Fixed

- **giong-cli**: `giong explain E0425`, a Rust compiler code that giong itself prints (`[E0425]`
  in `giong check`), answers with `rustc --explain E0425` instead of "GIONG-E0425 has no page".
  A giong page of the same number still wins, with a line on how to get the compiler's. The fix
  for a code from a newer release says `giong upgrade --self` rather than
  `cargo install giong-cli`.
