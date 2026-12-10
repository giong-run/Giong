### Fixed

- **giong-cli**: a `giong db up` whose container never starts (a pull refused by Docker Hub's
  rate limit, a bad image) removes the volume it made for it. The next `giong db up` used to
  refuse that volume as data "whose password is no longer known (.giong/db.json was removed)"
  until `giong db down --volumes`. A pull refused with `429 Too Many Requests` now suggests the
  same official image from `mirror.gcr.io/library/`.
