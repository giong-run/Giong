#!/usr/bin/env python3
"""Per-operation instructions and atomic read-modify-writes of a bench-instr
case: callgrind with --dump-instr=yes, joined with objdump's lock/xchg/mfence
addresses. usage: rmw.py BINARY DRIVER CASE [CASE...]
(DETAIL=1 also lists the functions the RMWs are in.)"""
import os, re, subprocess, sys, tempfile, collections
ITER, WARM = 2000, 500
binary, driver, cases = sys.argv[1], sys.argv[2], sys.argv[3:]
# Atomic instruction addresses from the binary.
atom = {}
dis = subprocess.run(["objdump", "-d", "--no-show-raw-insn", "-M", "intel", binary],
                     capture_output=True, text=True).stdout
func = None
for line in dis.splitlines():
    m = re.match(r"^([0-9a-f]+) <(.*)>:", line)
    if m:
        func = m.group(2); continue
    m = re.match(r"^\s+([0-9a-f]+):\s+(.*)$", line)
    if not m: continue
    a, ins = int(m.group(1), 16), m.group(2)
    kind = None
    if ins.startswith("lock "): kind = "rmw"
    elif re.match(r"xchg\s+\w+ PTR", ins) or re.match(r"xchg\s+\w+,\w+ PTR", ins): kind = "rmw"
    elif ins.startswith("mfence"): kind = "fence"
    if kind: atom[a] = (kind, func)
syms = {}
for line in subprocess.run(["nm", binary], capture_output=True, text=True).stdout.splitlines():
    p = line.split()
    if len(p) == 3 and p[2] == "main": syms["main"] = int(p[0], 16)
for case in cases:
    tmp = tempfile.mkdtemp()
    env = {"GIONG_DRIVER": driver, **{k: v for k, v in os.environ.items() if k == "GIONG_LIFO"}}
    out = subprocess.run(["valgrind", "--tool=callgrind", "--dump-instr=yes", "--compress-pos=no",
                          "--compress-strings=no", f"--callgrind-out-file={tmp}/cg.%p",
                          "./" + os.path.basename(binary), "run", case, str(ITER), str(WARM)],
                         env=env, cwd=os.path.dirname(os.path.abspath(binary)), capture_output=True, text=True)
    if out.returncode:
        print(out.stderr[-2000:]); sys.exit(1)
    dump = [f for f in os.listdir(tmp) if re.fullmatch(r"cg\.\d+\.1", f)][0]
    text = open(os.path.join(tmp, dump)).read()
    total = int(re.search(r"^totals:\s+(\d+)", text, re.M).group(1))
    # Find the load bias: the address of fn=main ... no; use the minimum of positions
    # that match atomic addresses under bias candidates.
    counts = collections.Counter()
    pos = []
    cur_ob = None
    skip = False
    for line in text.splitlines():
        if line.startswith("ob="): cur_ob = line[3:]
        if line.startswith("calls="):
            skip = True; continue
        m = re.match(r"^(0x[0-9a-f]+)((?:\s+\d+)+)", line)
        if m:
            if skip:
                skip = False; continue
            if cur_ob and cur_ob.endswith(os.path.basename(binary)):
                pos.append((int(m.group(1), 16), int(m.group(2).split()[-1])))
    # bias: try 0 and the PIE base 0x108000
    best = None
    for bias in (0,):
        hit = sum(1 for a, _ in pos if (a - bias) in atom)
        if best is None or hit > best[1]: best = (bias, hit)
    bias = best[0]
    if os.environ.get("DETAIL"): print("bias", hex(bias), best[1])
    per = collections.Counter()
    for a, n in pos:
        k = atom.get(a - bias)
        if k:
            counts[k[0]] += n
            per[(k[0], k[1])] += n
    print(f"{case:18} {driver:8} instr/op={total/ITER:9.1f} rmw/op={counts['rmw']/ITER:6.2f} mfence/op={counts['fence']/ITER:5.2f}")
    if os.environ.get("DETAIL"):
        for (k, f), n in per.most_common(25):
            if n / ITER >= 0.05:
                print(f"    {n/ITER:6.2f} {k:5} {f[:150]}")
