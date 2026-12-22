# What burn-in finds: 25 tests that were flaky here

`scripts/burn-in.py` run on 25 of the 46 tests that Workflow v2 had to list as flaky, twice:
in the commit that added the test (before anybody knew), and on `main` at 6149c809, after
their fixes. 2026-12-22, a virtual machine with 4 CPUs and Linux io_uring, debug builds, 1.5
minutes a test, 60 seconds for a hang. `burn-in.json` has the counts and the output of each
failure.

In the commits that added them, `ports` ran only on the four tests whose issue names a port
race (it was written during this measurement); on `main`, on all 25.

| Issue | Test | when it was added | on `main`, fixed |
|---|---|---|---|
| #926 | `a_worker_that_keeps_up_refuses_nothing` | paused | held |
| #1011 | `a_client_that_leaves_a_parked_connection_meanwhile_is_let_go` | held | ports |
| #959 | `a_connection_answered_elsewhere_is_not_idle` | held | ports |
| #1008 | `http2_stays_with_the_connections_own_worker` | held | ports |
| #933 | `idle_tls_connections_go_on_in_the_next_process_without_a_handshake` | paused | held |
| #933 | `a_request_that_arrives_during_the_hand_over_is_answered_by_one_process` | paused | held |
| #933 | `an_upgraded_websocket_closes_with_going_away_and_is_not_handed_over` | held | held |
| #952 | `an_answer_of_thousands_of_records` | held | held |
| #952 | `compression_pointer_loops` | held | held |
| #1042 | `a_connect_under_way_to_a_port_that_closes_is_refused` | ports | held |
| #1084 | `a_read_that_waited_is_served_before_those_just_submitted` | held | held |
| #936 | `at_the_connection_limit_a_new_connection_keeps_its_place_until_its_first_request` | held | held |
| #940 | `zero_initial_window_then_a_half_close_http2crash` | held | held |
| #997 | `an_unread_socket_does_not_pin_the_buffer_pool` | held | held |
| #971 | `a_cancelled_write_poisons_the_connection_instead_of_corrupting_it` | held | held |
| #971 | `shutdown_after_a_cancelled_write_still_closes_the_connection` | held | held |
| #979 | `a_panic_after_the_closure_does_not_cost_the_lane_a_thread` | held | held |
| #975 | `a_loop_is_reported_as_computing` | paused, crowded, together, calm | held |
| #593 | `compute_weight_shares_the_lane` | paused, crowded, together, calm | held |
| #597 | `it_listens_on_loopback_or_a_unix_socket_only` | held | held |
| #982 | `an_exclusive_group_runs_one_engine_at_a_time` | ports | held |
| #1002 | `an_engine_that_exits_while_starting_is_e4412` | crowded, ports | held |
| #861 | `a_start_after_a_failed_one_counts_as_a_restart` | held | held |
| #949 | `the_next_start_starts_the_database_that_stop_stopped` | ports | held |
| #964 | `a_change_that_fails_stops_the_old_build_and_says_why` | held | held |

**When they were added: 9 of 25 failed.** Six failed as their issue reports it (#926,
both of #933, #593, #1042, #949), three at another assertion or by running into a time limit
(#975, #982, #1002).

**On `main`: 22 of 25 held**, all 9 of those that had failed among them, so a fix is
seen as one. The three that failed did so under `ports` only and for one reason that is
real: the harness of `giong-http/tests/rescue.rs` takes a free port, closes it, and has two
workers bind it again. That is why a failure under `ports` counts for new tests only.

What it missed: 16 of 25. Thirteen of those were first seen where it does not run: Windows
(#597, #861, #964), macOS (#936, #979), Linux arm64 with or without ThreadSanitizer (#940,
#952, #971, #997) and old kernels (#1011, #1084). The other three (#959, #1008, one of #933)
it could have met and did not.

## Two mistakes made on the way

- **`paused` first used SIGSTOP.** Linux ends a socket read that has a timeout with `EINTR`
  when its process continues, which no pause of a machine does. Three of the first six
  "finds" were that. It was seen because the test of #926 failed on `main` too, after its
  fix. Now the test runs at the lowest priority on one CPU, which another process takes in
  bursts, and the failures of #926 and #933 are the ones their issues quote.
- **The first round shared one target directory between worktrees**, and cargo ran a test
  binary built from another commit. Its results were thrown away.
