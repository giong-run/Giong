### Fixed

- **giong-cli**: the MySQL `worker` project that `giong new --template worker --db mysql`
  writes claims a job without holding back other jobs. The claim sorted the queue's due
  jobs (`ORDER BY id`, not the order of the `jobs_due` index), so it locked every one of
  them, and at MySQL's default REPEATABLE READ it also locked the gap next to them: the
  first job of the next queue, or the end of the table where new jobs go. Other workers then
  found nothing to do while jobs were due, and claims ended in deadlocks (`ERROR 1213`). The
  claim now reads in index order (the job due longest first) on connections set to READ
  COMMITTED (`queue_config`), and locks only the job it takes; `run_next` runs a claim or
  an outcome update again when MySQL still reports a deadlock or a lock wait timeout. With
  four copies of the project's tests running at once against one server, 0 of 600 runs
  failed, against about 45% before. A project written before this keeps the old claim: to
  fix it, change `ORDER BY id` to `ORDER BY run_after, id` in `run_next`'s `SELECT` in
  `src/lib.rs`, and give its pool READ COMMITTED with
  `.session_variable("transaction_isolation", "'READ-COMMITTED'")` on the `Config` in
  `src/main.rs` ([#963](https://github.com/giong-run/Giong/issues/963)).
