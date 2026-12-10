### Changed

- **giong-cli**: on Linux `giong dev` learns of a save from the kernel (inotify) instead of
  looking at the files every 250 ms, and starts the build once the files have been quiet
  for 30 ms after every written file was closed or renamed into place (120 ms while one is
  still open for writing), so an editor's "save all" or a formatter's rewrite is still one
  build. From the save to the "changed" event went from a median of 307 ms to 32 ms, and
  from the save to the new build's first response on a `giong new` project from 1314 ms to
  965 ms (21 saves each, interleaved, on a loaded 4-vCPU machine;
  `bench/results/dev-loop`). Everything is still looked at every 2 s in case an event was
  missed. It keeps polling on macOS and Windows, on network file systems (NFS, SMB, 9p,
  FUSE), when the inotify watches are used up (a note names `fs.inotify.max_user_watches`),
  and with `GIONG_DEV_WATCH=poll`; the `watching` event says which (`watch`).

### Fixed

- **giong-cli**: files that changed again after `giong dev` had waited 2 s for a save to
  settle were built but left out of the change's list, so a change to `.env` followed by
  one to the code in that window could restart the old binary without building.
