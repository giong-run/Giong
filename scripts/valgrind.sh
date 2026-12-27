#!/usr/bin/env bash
# Runs the single-threaded test suites under valgrind memcheck, one test per
# process, and fails if any test fails or valgrind reports an error or a
# definite leak.
#
#   scripts/valgrind.sh [suite ...]
#
# A suite is a file in tests/ of the giong crate, or CRATE:SUITE for another
# crate in the workspace. Default: executor time net cancel fs udp unix task
# giong-compat:compat giong-compat:memory
#
# Not covered, because valgrind (3.22) treats io_uring_enter as non-blocking
# and so stalls programs with more than one thread waiting in it:
#   * tests/multi.rs and tests/spin.rs
#   * net::interoperates_with_blocking_std_clients,
#     net::a_reader_that_keeps_up_gets_a_bulk_transfer_without_copies, and
#     works_with_the_standard_library_on_the_other_side in tests/udp.rs and
#     tests/unix.rs: a std socket on its own thread is the other side
#   * udp::every_worker_can_bind_the_same_port and
#     udp_shared_port::workers_of_a_shared_port_answer_senders_at_once, which
#     run three workers
#   * net::readers_that_stop_reading_hold_a_bounded_amount_of_memory: its
#     128 peers are std sockets on threads of their own
#   * net::max_send_delay_sends_during_a_turn_of_cpu_heavy_tasks: a std thread
#     reads what an io_uring worker sends (on epoll the test does nothing)
#   * task::a_read_waiting_at_the_deadline_is_cancelled_by_the_kernel and
#     task::a_child_woken_from_another_thread_runs: a std thread is the peer
#   * the tests in tests/dns.rs that ask the fake DNS server, which answers
#     from its own thread (they time out under valgrind); the unit tests in
#     src/net/dns.rs cover the parsing and the query ids
#   * fs::a_read_into_a_buffer_of_more_than_two_gibibytes_reads_what_is_there:
#     memcheck keeps a shadow of the 3 GiB, and runs out of memory
#
# Run on the epoll driver (GIONG_DRIVER=epoll), for the same reason: a std
# socket on its own thread is the other side, and on io_uring it never runs
# while the test waits (the reply is "lost", the reset client never connects):
#   * udp::a_reply_to_a_send_after_a_cancelled_read_from_is_not_lost and
#     udp::a_reply_to_a_batched_send_after_a_cancelled_read_from_is_not_lost
#   * net::connections_reset_before_they_are_accepted_do_not_end_the_accept_loop
#   * net::a_write_to_a_peer_that_stopped_reading_waits_for_it,
#     net::recv_into_follows_recv_and_keeps_the_order and
#     unix::the_end_of_the_stream_is_seen_after_data_that_was_waiting: a std
#     thread writes or reads the other end
#   * net::a_new_reader_gets_its_data_while_stopped_readers_hold_the_heap and
#     net::readers_that_stopped_get_their_data_once_they_read_again_from_a_small_pool:
#     std threads write to the readers
#   * net::large_receives::large_receives_in_a_row_leave_other_tasks_their_turns:
#     a std thread writes to the reader
#   * udp::a_shared_port_keeps_each_sender_on_one_socket and its _with_read_from
#     twin, which run four workers with a std client on the main thread
#   * fs::a_named_pipe_is_read_and_written_whole and
#     fs::a_reader_waiting_on_a_named_pipe_gets_late_bytes_and_the_end: a std
#     thread holds the other end of the pipe
#
# Run with --fair-sched=yes: valgrind runs one thread at a time, and by default
# a thread that gives up its lock often takes it straight back, so a task that
# keeps yielding starves a std thread on the other side for as long as the test
# waits (io_completes_while_another_task_keeps_yielding, the batched udp reply
# above). With the fair lock each of them takes a few seconds.
#
# Note that valgrind cannot see the kernel writing into memory, so a clean run
# does not by itself prove cancellation safety; tests/cancel.rs covers that.
set -uo pipefail
cd "$(dirname "$0")/.."

command -v valgrind >/dev/null || { echo "valgrind is not installed" >&2; exit 2; }

SUITES=("$@")
[ ${#SUITES[@]} -eq 0 ] && SUITES=(executor time net cancel fs udp unix splice task
  giong-compat:compat giong-compat:memory)
SKIP="interoperates_with_blocking_std_clients"
SKIP+=" works_with_the_standard_library_on_the_other_side"
SKIP+=" every_worker_can_bind_the_same_port"
SKIP+=" a_reader_that_keeps_up_gets_a_bulk_transfer_without_copies"
SKIP+=" a_read_waiting_at_the_deadline_is_cancelled_by_the_kernel"
SKIP+=" a_child_woken_from_another_thread_runs"
SKIP+=" workers_of_a_shared_port_answer_senders_at_once"
SKIP+=" readers_that_stop_reading_hold_a_bounded_amount_of_memory"
SKIP+=" max_send_delay_sends_during_a_turn_of_cpu_heavy_tasks"
SKIP+=" a_read_into_a_buffer_of_more_than_two_gibibytes_reads_what_is_there"
EPOLL="a_reply_to_a_send_after_a_cancelled_read_from_is_not_lost"
EPOLL+=" a_reply_to_a_batched_send_after_a_cancelled_read_from_is_not_lost"
EPOLL+=" connections_reset_before_they_are_accepted_do_not_end_the_accept_loop"
EPOLL+=" a_write_to_a_peer_that_stopped_reading_waits_for_it"
EPOLL+=" recv_into_follows_recv_and_keeps_the_order"
EPOLL+=" a_new_reader_gets_its_data_while_stopped_readers_hold_the_heap"
EPOLL+=" readers_that_stopped_get_their_data_once_they_read_again_from_a_small_pool"
EPOLL+=" large_receives::large_receives_in_a_row_leave_other_tasks_their_turns"
EPOLL+=" the_end_of_the_stream_is_seen_after_data_that_was_waiting"
EPOLL+=" a_shared_port_keeps_each_sender_on_one_socket"
EPOLL+=" a_shared_port_keeps_each_sender_on_one_socket_with_read_from"
EPOLL+=" a_named_pipe_is_read_and_written_whole"
EPOLL+=" a_reader_waiting_on_a_named_pipe_gets_late_bytes_and_the_end"
# A thread outside the runtime wakes the task while the worker waits in the
# kernel: io_uring_enter stalls there (see above), epoll_wait does not.
EPOLL+=" wakers_dropped_on_other_threads_free_their_tasks"
TIMEOUT=${TIMEOUT:-300}

total=0
failed=0
for suite in "${SUITES[@]}"; do
  case "$suite" in
    *:*) pkg=(-p "${suite%%:*}"); name=${suite#*:} ;;
    *) pkg=(); name=$suite ;;
  esac
  bin=$(cargo test --no-run "${pkg[@]}" --test "$name" 2>&1 | sed -n 's/.*Executable.*(\(.*\))/\1/p')
  if [ -z "$bin" ]; then
    echo "could not build test suite '$suite'" >&2
    exit 2
  fi
  for t in $("$bin" --list 2>/dev/null | sed -n 's/: test$//p'); do
    case " $SKIP " in *" $t "*) continue ;; esac
    driver=()
    case " $EPOLL " in *" $t "*) driver=(env GIONG_DRIVER=epoll) ;; esac
    log=$(mktemp)
    timeout -s KILL "$TIMEOUT" "${driver[@]}" valgrind -q --fair-sched=yes \
      --undef-value-errors=no --leak-check=full --show-leak-kinds=definite \
      "$bin" --exact "$t" --test-threads=1 >"$log" 2>&1
    rc=$?
    errors=$(grep -c '^==[0-9]*== [A-Z]' "$log")
    total=$((total + 1))
    if [ "$rc" -ne 0 ] || [ "$errors" -ne 0 ]; then
      failed=$((failed + 1))
      echo "FAIL $suite::$t (exit $rc, $errors valgrind error lines)"
      grep -E '^==[0-9]*==|panicked' "$log" | head -20
    else
      echo "ok   $suite::$t"
    fi
    rm -f "$log"
  done
done

echo "valgrind: $total tests, $failed failed"
[ "$failed" -eq 0 ]
