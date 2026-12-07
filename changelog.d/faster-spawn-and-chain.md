### Changed

- **giong**: spawning and joining a task is cheaper, and a chain of tasks answering each
  other through `sync::oneshot` is faster than on Monoio. A spawn writes its task into the
  task table once, in place (it was built on the stack and copied, with loads wider than
  the stores that wrote it, which stalled every spawn), the result slot is a plain cell
  instead of two `RefCell`s (16 bytes less per task, so per idle connection), a
  `JoinHandle` finds that slot without a virtual call, and a finished task's last drop
  does no work. `sync::oneshot` takes its shared block from the worker's cache of task
  blocks instead of the allocator. `bench/core.sh` on a 4-vCPU VM: `spawn` 55 to 38 ns
  (Monoio 44), `chain` 89 to 63 ns per task (Monoio 72), `oneshot` 125 to 103 ns (Monoio
  156). Instructions per spawn 1,020 to 912 (`scripts/instr.py`). No API change.
