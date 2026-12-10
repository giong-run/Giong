# Inline epoll checks and the timer turn check

Instruction counts: scripts/instr.py measure --rounds 1 on main ef4b8f7 and on the change, 4-vCPU cloud VM, Linux 6.18, rustc 1.97.0 (instr-raw.md).

Wall clock and CPU per operation: bench-instr run <case> pinned to one core, 5 interleaved rounds, medians (wall.txt; columns driver,round,case,build,wall_ns,cpu_ns,user_ns). The in-process loopback cases are dominated by the kernel's TCP and UDP work (about 75% of CPU), so the instruction savings show as -0.2% to -1.5% wall on epoll; user CPU from getrusage is tick-sampled and noisy.
