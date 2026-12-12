#!/usr/bin/env bash
# trace.sh <name> <binary> <port> [env...]: server on CPU 3, 64 conns from CPUs 0-2.
# Records 1 s of kernel events on CPU 3 (syscalls, io_uring submits/completions/task work,
# sched switches) via tracefs and counts them per request.
set -u
name=$1 bin=$2 port=$3; shift 3
W=${BENCH:?the bench/ directory that holds the builds}; T=/sys/kernel/tracing
echo 0 > $T/tracing_on; echo > $T/trace; echo 262144 > $T/per_cpu/cpu3/buffer_size_kb
for e in raw_syscalls/sys_enter io_uring/io_uring_submit_req io_uring/io_uring_complete io_uring/io_uring_task_add io_uring/io_uring_poll_arm io_uring/io_uring_queue_async_work io_uring/io_uring_local_work_run sched/sched_switch sched/sched_waking; do echo 1 > $T/events/$e/enable; done
echo 8 > $T/tracing_cpumask
env "$@" taskset -c 3 $bin >/dev/null 2>&1 & srv=$!
for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
taskset -c 0-2 $W/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads 3 --conns 64 --duration 7 --warmup 2 > /tmp/lg-$name.json 2>/dev/null & lg=$!
sleep 4
c0=$(awk '{print $14+$15}' /proc/$srv/stat); t0=$(date +%s.%N)
echo 1 > $T/tracing_on; sleep 1; echo 0 > $T/tracing_on
t1=$(date +%s.%N); c1=$(awk '{print $14+$15}' /proc/$srv/stat)
cat $T/per_cpu/cpu3/trace > /tmp/tr-$name.txt; grep -i overrun $T/per_cpu/cpu3/stats
wait $lg; kill $srv; wait $srv 2>/dev/null
echo > $T/trace; echo 0 > $T/events/enable; echo f > $T/tracing_cpumask
python3 - $name <<'PY2'
import sys,re,collections
n=sys.argv[1]; c=collections.Counter(); batch=[]; cur=0; sends=0
for line in open(f"/tmp/tr-{n}.txt"):
    m=re.match(r"\s*(\S+)-\d+\s+\[\d+\]\s+\S+\s+([\d.]+):\s+(\w+):\s*(.*)",line)
    if not m: continue
    comm,ts,ev,rest=m.groups()
    if ev=="sys_enter":
        nr=re.search(r"NR (\d+)",rest).group(1); c["syscall "+nr]+=1
        if nr=="426": batch.append(cur); cur=0
    elif ev=="io_uring_submit_req":
        op=re.search(r"opcode (\w+)",rest).group(1); c["submit "+op]+=1
        if op=="SEND": sends+=1; cur+=1
    elif ev=="sched_waking":
        c["waking "+re.search(r"comm=(\S+)",rest).group(1)]+=1
    elif ev=="sched_switch":
        c["switch from "+re.search(r"prev_comm=(\S+)",rest).group(1)+" state "+re.search(r"prev_state=(\S+)",rest).group(1)]+=1
    else: c[ev]+=1
print(f"{n}: {sends} responses in 1 s window")
for k,v in sorted(c.items(),key=lambda x:-x[1]):
    if v/sends>=0.003: print(f"  {k:50} {v/sends:7.3f}/response")
b=[x for x in batch if x]; b.sort()
if b: print(f"  sends per io_uring_enter: mean {sum(b)/len(b):.1f} p10 {b[len(b)//10]} p50 {b[len(b)//2]} p90 {b[len(b)*9//10]}; enters with 0 sends {len(batch)-len(b)}")
PY2
