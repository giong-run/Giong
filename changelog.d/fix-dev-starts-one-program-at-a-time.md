### Fixed

- **giong-cli**: a browser that `giong dev` opens (the key `o`) in the moment it starts a build or
  the service no longer gets their pipes or the listening sockets, which it would hold open for as
  long as it runs ([#1371](https://github.com/giong-run/Giong/issues/1371)).
