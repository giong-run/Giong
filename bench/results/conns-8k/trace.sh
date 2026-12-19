#!/usr/bin/env bash
# trace.sh <name> <binary> <port> <conns> <out-dir> [ENV=VALUE...]
#
# The lab's `conns` point (open loop at $RATE req/s, default 20,000, over <conns>
# connections; server on CPU 3, bench/lab/loadgen on CPUs 0-2) with $WINDOW seconds
# (default 4) of kernel events recorded through a tracefs instance of its own:
# tcp:tcp_probe on every CPU (when each request reaches the server's socket and when
# its answer reaches the client's), sched_switch and sched_waking, the server's system
# calls and io_uring's task-work runs. trace.py turns that into the latency the server
# itself is responsible for and what its CPU did meanwhile, so the result does not
# depend on what the neighbours do to the load generator. Needs root. DEEP=1 also records
# every interrupt, softirq and system call exit on the server's CPU, to show that a
# silence there has nothing in it. With $LOCK set,
# the recording (not the analysis) runs under `flock $LOCK`.
set -u
name=$1 bin=$2 port=$3 conns=$4 out=$5; shift 5
BIN=${BIN:?directory with lab-loadgen and the servers}
RATE=${RATE:-20000} WINDOW=${WINDOW:-4}
T=/sys/kernel/tracing/instances/conns8k
mkdir -p "$out"
if [ -n "${LOCK:-}" ]; then exec 9>>"$LOCK"; flock 9; fi
mkdir -p $T
echo 0 > $T/tracing_on; echo > $T/trace; echo global > $T/trace_clock
echo 131072 > $T/buffer_size_kb
ulimit -n "$(ulimit -Hn)"
env "$@" taskset -c 3 "$BIN/$bin" >/dev/null 2>&1 & srv=$!
for i in $(seq 100); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
echo 'data_len > 0' > $T/events/tcp/tcp_probe/filter
ls /proc/$srv/task > "$out/$name.tids"
echo "$(sed 's/^/common_pid == /' "$out/$name.tids" | paste -sd'|' | sed 's/|/ || /g')" > $T/events/raw_syscalls/sys_enter/filter
for e in tcp/tcp_probe sched/sched_switch sched/sched_waking raw_syscalls/sys_enter \
         io_uring/io_uring_local_work_run io_uring/io_uring_cqe_overflow; do echo 1 > $T/events/$e/enable; done
if [ -n "${DEEP:-}" ]; then
    echo "$(cat $T/events/raw_syscalls/sys_enter/filter)" > $T/events/raw_syscalls/sys_exit/filter
    echo 1 > $T/events/raw_syscalls/sys_exit/enable
    for e in irq/softirq_entry irq/softirq_exit irq/irq_handler_entry irq/irq_handler_exit \
             irq_vectors/local_timer_entry irq_vectors/local_timer_exit irq_vectors/reschedule_entry \
             irq_vectors/call_function_single_entry irq_vectors/call_function_entry irq_vectors/irq_work_entry; do
        echo 'cpu == 3' > $T/events/$e/filter; echo 1 > $T/events/$e/enable
    done
fi
taskset -c 0-2 "$BIN/lab-loadgen" --addr 127.0.0.1:$port --threads 3 --conns "$conns" --rate "$RATE" \
    --duration $((WINDOW + 3)) --warmup 4 > "$out/$name.loadgen.json" 2>/dev/null & lg=$!
sleep 5.5
steal0=$(awk '$1 == "cpu3" {print $9}' /proc/stat)
echo 1 > $T/tracing_on; sleep "$WINDOW"; echo 0 > $T/tracing_on
steal1=$(awk '$1 == "cpu3" {print $9}' /proc/stat)
echo $(( (steal1 - steal0) * 1000 / $(getconf CLK_TCK) )) > "$out/$name.steal_ms"
for c in 0 1 2 3; do grep -i -E 'overrun|dropped' $T/per_cpu/cpu$c/stats | tr '\n' ' '; done > "$out/$name.lost"
cat $T/trace > "/tmp/conns8k-$name.trace"
wait $lg; kill $srv; wait $srv 2>/dev/null
echo 0 > $T/events/enable; echo > $T/trace; rmdir $T
if [ -n "${LOCK:-}" ]; then flock -u 9; fi
TRACE_JSON="$out/$name.json" python3 "$(dirname "$0")/trace.py" "$name" "/tmp/conns8k-$name.trace" "$out/$name.tids" "$port" "${DUMP:-0}" "$(cat "$out/$name.steal_ms")" | tee "$out/$name.txt"
[ -n "${KEEP:-}" ] && mv "/tmp/conns8k-$name.trace" "$KEEP/$name.trace" || rm -f "/tmp/conns8k-$name.trace"
