#!/usr/bin/env python3
"""Requests per second and server CPU of static files, one server CPU (2), wrk on the others.

usage: run.py BIN_DIR ROUNDS SECONDS

BIN_DIR holds static-giong and static-axum (`cargo build --release` in giong/ and axum/ here). The
files are made in a temporary directory and are in the page cache. The order of the servers rotates
each round. The 4 MiB file is asked for in 32 copies: on loopback, connections that all send the same
pages now and then halve each other's speed, whatever the server. Prints CSV: case,server,round,requests_per_s,us_cpu_per_request.
"""
import os, re, subprocess, sys, tempfile, time, urllib.request

bins, rounds, secs = os.path.abspath(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
SERVERS = ['giong', 'giong-epoll', 'axum']
SIZES = {'1k.css': 1 << 10, '16k.js': 16 << 10, '64k.js': 64 << 10, '256k.png': 256 << 10,
         '4m.mp4': 4 << 20}
CASES = [(name, name, []) for name in SIZES]
CASES += [('304', '16k.js', None), ('range 100k', '4m.mp4', ['Range: bytes=1000000-1099999'])]


def cpu_us(pid):
    fields = open(f'/proc/{pid}/stat').read().rsplit(')', 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1_000_000 // os.sysconf('SC_CLK_TCK')


with tempfile.TemporaryDirectory() as dir:
    for name, size in SIZES.items():
        data = os.urandom(size)
        for copy in [name] + [f'{n}{name}' for n in range(32)]:
            with open(f'{dir}/{copy}', 'wb') as f:
                f.write(data)
    with open(f'{dir}/copies.lua', 'w') as f:
        f.write('n = 0\nfunction request()\n  n = n + 11\n'
                '  return wrk.format("GET", "/" .. n % 32 .. "4m.mp4")\nend\n')
    servers = {}
    for port, name in enumerate(SERVERS, 4400):
        env = dict(os.environ, GIONG_DRIVER='epoll' if name.endswith('epoll') else 'io_uring')
        addr = f'127.0.0.1:{port}'
        cmd = ['taskset', '-c', '2', f"{bins}/static-{name.split('-')[0]}", addr, dir]
        servers[name] = (subprocess.Popen(cmd, env=env), addr)
    time.sleep(1)
    print('case,server,round,requests_per_s,us_cpu_per_request')
    try:
        for r in range(rounds):
            for case, file, headers in CASES:
                for k in range(len(SERVERS)):
                    name = SERVERS[(k + r) % len(SERVERS)]
                    server, addr = servers[name]
                    url = f'http://{addr}/{file}'
                    if headers is None:
                        date = urllib.request.urlopen(url).headers['Last-Modified']
                        asked = [f'If-Modified-Since: {date}']
                    else:
                        asked = headers
                    cmd = ['taskset', '-c', '0,1,3', 'wrk', '-t3', '-c32', f'-d{secs}s', url]
                    if case == '4m.mp4':
                        cmd += ['-s', f'{dir}/copies.lua']
                    for h in asked:
                        cmd += ['-H', h]
                    before = cpu_us(server.pid)
                    out = subprocess.run(cmd, capture_output=True, text=True, check=True).stdout
                    used = cpu_us(server.pid) - before
                    total = int(re.search(r'(\d+) requests in', out)[1])
                    assert 'Non-2xx' not in out and 'Socket errors' not in out, out
                    rate = float(re.search(r'Requests/sec: +([\d.]+)', out)[1])
                    print(case, name, r, f'{rate:.0f}', f'{used / total:.2f}', sep=',', flush=True)
    finally:
        for server, _ in servers.values():
            server.kill()
            server.wait()
