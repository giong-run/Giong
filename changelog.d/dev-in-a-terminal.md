### Changed

- **giong-cli**: `giong dev` in a terminal is written for a person. Its lines have colours, a
  request that giong-web logs is one short row instead of a JSON object, with the cause under a
  `5xx`, and a build of more than a second shows what cargo does on one line. A pipe, a file,
  `--json` and `.giong/dev.log` get what they always got; so does a terminal with `NO_COLOR` set or
  `TERM=dumb`, but for the keys.
- **giong-cli**: keys while `giong dev` runs in a terminal, each followed by Enter: `r` starts the
  service again without a build, `o` opens it in the browser, `c` clears the screen, `q` stops and
  `h` lists them. In the background (Ctrl-Z and `bg`, or `&`) the terminal is the shell's.
- **giong-cli**: `giong dev restart` starts the service again without a build and returns as
  `giong dev wait` does. It took `giong dev stop` and a new start, which refused requests meanwhile.

### Fixed

- **giong-cli**: `giong dev --background --ui` prints the address of the dashboard, `dashboard` in
  the JSON. The address, with the token that opens the page, was only in `.giong/runner.log`.
