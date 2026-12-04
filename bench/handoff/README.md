# Rolling deploys with live connection hand-over

`run.sh` builds the bench and runs every scenario on io_uring and epoll; results go to
`../results/handoff/` (`*.jsonl`: the clients' view, one line per run; `stats-*.txt`: each
server generation's hand-over counters). Design and numbers:
`docs/design/connection-handoff.md`.

- `server`: one generation of the service (giong-http, HTTPS or HTTP), on the listening
  socket the supervisor passes (systemd's `LISTEN_FDS` protocol), with
  `Server::handoff_path` when `HANDOFF_PATH` is set.
- `deploy`: the supervisor and the load. It binds the listening socket once, starts a
  generation, runs `--clients` keep-alive clients at `--rate` requests/s in total, and
  every `--interval` seconds starts the next generation, waits until it has bound the
  hand-over path, and sends the old one SIGTERM. `--handoff` turns the hand-over on;
  without it the old process closes its connections as at any graceful shutdown
  (listener-only hand-over). `--plain` for HTTP.
