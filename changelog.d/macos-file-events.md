### Changed

- **giong-cli**: on macOS `giong dev` is told of a save by the system (FSEvents), as it is on
  Linux, and starts the build then. It looked at every file each 250 ms and waited for them to
  settle after that. What a build writes under `target`, and all else
  `giong dev` skips, costs no look at the files. The `watching` event says `"watch": "events"`
  there now, and `GIONG_DEV_WATCH=poll` still asks for polling.
- **giong-cli**: where `giong dev` polls (Windows, network file systems, `GIONG_DEV_WATCH=poll`)
  it looks as often as a look is cheap: every 50 ms in a small project, up to every 250 ms, as
  before, in a large one.
- **giong-cli**: when two changes in a row raise no file event, `giong dev` says so and polls from
  then on. Each save waited for the look at every file it makes every 2 s. (On macOS a file held
  open, such as a long download, does not count: the system tells of it when it is closed.)
- **giong-cli**: where the system tells of saves, `giong dev` still looks at every file from time to
  time in case it missed one: every 2 s, as before, and only every 5 s in a project so large that a
  look takes 50 ms.

### Fixed

- **giong-cli**: a file saved in nested directories made a moment before is built at once. A
  directory made in one that `giong dev` did not watch yet was found only by the look every 2 s.
