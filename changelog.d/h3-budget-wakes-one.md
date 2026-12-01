### Fixed

- **giong-http**: over HTTP/3, bytes leaving a connection whose budget for unsent answers is
  full wake one waiting handler at a time, and each one that gets through wakes the next,
  instead of waking every waiting handler each time; 40 waiting handlers were woken in vain
  703 times before and about 75 now. The docs of `Server::max_concurrent_streams` and
  `docs/BEST_PRACTICES.md` say that a handler waiting on the budget keeps a taken pool
  connection or a lock it holds
  ([#282](https://github.com/giong-run/Giong/issues/282)).
