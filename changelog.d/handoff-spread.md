### Fixed

- **giong-http**: connections handed over on a deploy (`Server::handoff_path`, feature
  `unstable-handoff`) are spread evenly over the workers of the new process. All of them used to
  end on one worker after a deploy or two and stay there, whatever the number of workers. Past
  `Server::max_connections` on that worker, connections went unanswered and the old process
  waited for its time limit, although the other workers had room.
