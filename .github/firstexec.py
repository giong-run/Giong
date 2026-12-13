#!/usr/bin/env python3
"""How long a freshly built binary takes from spawn to its first line, against a
second run of the same file. Read-only apart from a temp folder it removes.
Usage: python3 firstexec.py   (needs rustc in PATH)"""
import os, shutil, subprocess, sys, tempfile, time

d = tempfile.mkdtemp(prefix="firstexec-")
src = os.path.join(d, "m.rs")
exe = os.path.join(d, "m")
print("# rustc:", subprocess.check_output(["rustc", "--version"]).decode().strip())
for cmd in (["DevToolsSecurity", "-status"], ["spctl", "--status"], ["spctl", "developer-mode", "status"],
            ["csrutil", "status"]):
    try:
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        print("#", " ".join(cmd), "->", (out.stdout + out.stderr).strip().replace("\n", " | "))
    except Exception as e:  # not on this system
        print("#", " ".join(cmd), "-> not run:", e)

def run(label, path):
    t0 = time.monotonic()
    p = subprocess.Popen([path], stdout=subprocess.PIPE)
    t1 = time.monotonic()
    p.stdout.readline()
    t2 = time.monotonic()
    p.kill()
    p.wait()
    print("%-28s spawn returned after %7.1f ms, first line after %7.1f ms" % (label, (t1 - t0) * 1e3, (t2 - t0) * 1e3))
    sys.stdout.flush()

try:
    for i in range(6):
        with open(src, "w") as f:
            f.write('use std::net::TcpListener;\nfn main() {\n    let l = TcpListener::bind("127.0.0.1:0").unwrap();\n'
                    '    println!("bound %d {:?}", l.local_addr());\n'
                    '    std::thread::sleep(std::time::Duration::from_secs(5));\n}\n' % i)
        t = time.monotonic()
        subprocess.check_call(["rustc", "-o", exe, src])
        print("build %d: rustc took %.0f ms" % (i, (time.monotonic() - t) * 1e3))
        run("build %d, first run" % i, exe)
        run("build %d, second run" % i, exe)
        run("build %d, third run" % i, exe)
        if i >= 3:
            # A copy of the same bytes: a new file, as cargo writes one at each build.
            copy = exe + "-copy"
            shutil.copy2(exe, copy)
            run("build %d, copy, first run" % i, copy)
            run("build %d, copy, second run" % i, copy)
finally:
    shutil.rmtree(d, ignore_errors=True)
