# io_uring completions handled in place; queued receives left for the next enter

- `instr-raw.txt`: scripts/instr.py measure --rounds 1 on main ef4b8f7 (base), the first
  change (C1, completions in place) and both (C2), 4-vCPU cloud VM, Linux 6.18, rustc 1.97.0.
- `syscalls-and-cpu.txt`: io_uring_enter and sendto per operation (strace -c, 10,000
  operations) and CPU time per operation from the same runs.
- `wall.txt`: bench-instr run <case> pinned to one core, 5 interleaved rounds on a quiet
  VM, medians (columns driver,round,case,build,wall_ns,cpu_ns,user_ns; c1 = first change,
  c2 = both). The in-process loopback cases spend about 75% of their CPU in the kernel, so
  the instruction savings show small in wall time; the saved system call shows on the
  database clients: redis-get -2.0%, postgres-query -3.1% wall.
