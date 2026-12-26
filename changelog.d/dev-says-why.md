### Fixed

- **giong-cli**: `giong dev status`, `giong dev wait` and the MCP server hold the cause of what went
  wrong, so that nobody needs a second command for it. A failed build comes with the compiler's
  text of its first errors in `failure.detail`, and with the place of each in the new
  `failure.errors`; it was only the place and the title. A failed start with a code of Gióng's own,
  such as a migration that was changed after it ran (`GIONG-E5043`), is reported with that code and
  its fix, not as `GIONG-E5017`. A service that is killed, or that ends on an error, is no longer
  said to have ended on a panic that it caught long before.
- **giong-cli**: `recent_errors` of `giong dev status` has the requests that were answered with a
  `5xx`, with the cause from the service's log, the method, the path, the route and the status. It
  had the panics only, so a query with a misspelt column left nothing there.
- **giong-cli**: `recent_errors` keeps to the newest build. After a start that failed it listed the
  panics of the build before, which had nothing to do with it. A panic of `assert_eq!` in a handler
  is no longer listed twice, and `giong dev --once` prints the compiler's text once.
- **giong-cli**: the terminal of `giong dev` shows what cargo said when a build failed before the
  compiler ran, such as a build script that could not find `protoc`. It only said that the build
  had failed.
- **giong-cli**: `giong dev status`, `giong dev wait` and `giong dev --background` said now and then
  that the service had stopped (`GIONG-E5017`, without a reason) when it had just made room for the
  next build: they read `.giong/dev.json` first and looked at the processes it names a moment
  later. They read it again now, and give the reason when a service ended by itself in that moment.
- **giong-cli**: on Windows `giong dev`, `giong dev status`, `wait` and `stop` ask the system itself
  which process runs. They started `tasklist` for each such question, several times in one command,
  and took no answer for a service that has stopped.
