### Fixed

- **giong**: `cargo doc` no longer reports broken links on macOS and Windows. Six links
  to items that only Linux has (`UnixStream::send_with_fds` and `recv_with_fds`,
  `process::Child`) and one to `signal::listen`, which Windows does not have, now point to
  the item where it exists and to its page on docs.rs elsewhere
  ([#906](https://github.com/giong-run/Giong/pull/906)).
