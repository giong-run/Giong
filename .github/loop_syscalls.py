"""Reads `strace -f -tt` output of tests/hang.rs a_loop_is_reported_as_computing
(demo build, which writes LOOP START and LOOP END around its loop) and prints
the system calls the looping thread made between the two."""
import re, sys
lines = open(sys.argv[1]).read().splitlines()
worker = start = end = None
for i, l in enumerate(lines):
    if 'LOOP START' in l and worker is None:
        worker, start = l.split()[0], i
    elif worker and 'LOOP END' in l and l.startswith(worker + ' '):
        end = i
        break
calls = {}
for l in lines[start + 1:end]:
    if l.startswith(worker + ' '):
        m = re.match(r'\d+ +\S+ (?:<\.\.\. )?(\w+)', l)
        if m and m.group(1) not in ('resumed',):
            calls[m.group(1)] = calls.get(m.group(1), 0) + 1
t0 = lines[start].split()[1] if start is not None else '?'
t1 = lines[end].split()[1] if end is not None else '?'
print(f"loop {t0}..{t1} on thread {worker}: {calls or 'no system call'}")
