### Changed

- **giong**: a worker's run queue holds the addresses of its tasks' blocks instead of slot
  numbers of its task table, and the head of a task's block has what a poll reads: waking
  a task and polling it touch the task's block and nothing else. Before, every poll took
  the task out of its table slot and put it back, and with thousands of tasks the slot was
  a cache miss of its own. Against main on a 4-vCPU cloud VM, alternating runs: a yield
  between tasks 16.8 -> 12.7 ns (171 instructions instead of 199); 1,000 tasks woken in
  random order 28.8 -> 25.8 ns per wake-up and poll, 16,000 tasks 50.0 -> 43.4 (Tokio
  45.6 and 66.8), with no measurable difference at 128,000 and 1,000,000 tasks on that
  machine; callgrind's cache simulation counts 68 fewer instructions (338 -> 270) and 1.5
  fewer first-level cache misses per wake-up and poll of a cold task. A spawn takes 36
  instructions fewer (563 -> 527) and each task 8 bytes less (184 -> 176 heap bytes per
  idle task). Every `bench/instr` row is at main's count or below (channel -2.0% and
  -2.3%, redis-get -1.1%, tcp-echo -0.8% and -0.7%). No API change. Raw data in
  `bench/results/run-queue`.
