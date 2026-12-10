### Changed

- **giong-cli**: `giong dev` takes `LISTEN` from `.env.example` when neither `--listen`,
  the environment nor `.env` has it (not with `--once`), as in a project fresh from
  `giong new`, which has no `.env`. It then hands the socket down to each build, so a save
  no longer closes the port while the old build stops: on such a project, 0 failed
  requests over 20 saves under 16 looping clients instead of 2,055 refused, and the save
  to the new code's first response went from 1013 ms to 608 ms (median of 21;
  `bench/results/dev-loop`). `giong dev status` shows the address. A value there that is
  not an IP address and port is left aside with a note.
