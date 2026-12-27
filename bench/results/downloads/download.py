#!/usr/bin/env python3
"""MB/s and server CPU of large downloads, one server CPU (2), h2load on the others.

usage: download.py DIR PROTOCOLS BODIES CONNECTIONS ROUNDS SECONDS SERVERS [CHUNK]

DIR holds cert.pem, key.pem, file.bin (16 MiB), and the binaries `new` and `base`
(bench/giong-http built from this change and from the commit before it) and `axum` (./axum).
Protocols: h1, h1s (HTTPS), h2 (HTTPS), h2c. Bodies: static, file, owned (1 MiB), stream (pieces of
CHUNK bytes from a producer). Servers: new, base, new-epoll, base-epoll, axum. The order of the
servers rotates each round. Prints CSV: protocol,body,connections,server,round,mb_per_s,us_per_mb.
"""
import os, re, subprocess, sys, time

D = os.path.abspath(sys.argv[1])
protocols, bodies, conns = (a.split(',') for a in sys.argv[2:5])
rounds, secs = int(sys.argv[5]), int(sys.argv[6])
names = sys.argv[7].split(',')
chunk = sys.argv[8] if len(sys.argv) > 8 else '16384'
SIZE = 16 << 20
PATHS = {
    'file': f'/file?n={SIZE}',
    'static': f'/static?size={SIZE}',
    'owned': '/owned?n=1048576',
    'stream': f'/stream?size={SIZE}&chunk={chunk}',
}


def start(name, port, tls):
    env = dict(os.environ)
    if tls:
        env.update(TLS_CERT=f'{D}/cert.pem', TLS_KEY=f'{D}/key.pem')
    if name == 'axum':
        env.update(TOKIO_WORKER_THREADS='1', FILE=f'{D}/file.bin', ADDR=f'127.0.0.1:{port}')
    else:
        env.update(GIONG_WORKERS='1', BENCH_PORTS=f'{port}-{port}')
        if name.endswith('-epoll'):
            env['GIONG_DRIVER'] = 'epoll'
    cmd = ['taskset', '-c', '2', f"{D}/{name.split('-')[0]}"]
    return subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def cpu_ms(pid):
    fields = open(f'/proc/{pid}/stat').read().rsplit(')', 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1000 // os.sysconf('SC_CLK_TCK')


def load(url, http1, c):
    cmd = ['taskset', '-c', '0,1,3', 'h2load', '-D', str(secs), '-c', c, '-t', str(min(int(c), 3)),
           '-m', '1', '-w', '24', '-W', '27'] + (['--h1'] if http1 else []) + [url]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    return int(re.search(r'traffic: .*?\((\d+)\) total', out)[1]) / secs / 1e6


servers, port = {}, 4300
for name in names:
    for tls in (False, True):
        servers[name, tls] = (start(name, port, tls), port)
        port += 1
time.sleep(1)
print('protocol,body,connections,server,round,mb_per_s,us_per_mb')
try:
    for r in range(rounds):
        for proto in protocols:
            for body in bodies:
                for c in conns:
                    for k in range(len(names)):
                        name = names[(k + r) % len(names)]
                        tls = proto in ('h1s', 'h2')
                        server, port = servers[name, tls]
                        path = PATHS[body]
                        if name == 'axum':
                            path = path.replace('/owned', '/bytes')
                        url = f"http{'s' * tls}://127.0.0.1:{port}{path}"
                        before = cpu_ms(server.pid)
                        speed = load(url, proto in ('h1', 'h1s'), c)
                        cost = 1000 * (cpu_ms(server.pid) - before) / secs / speed
                        label = body + (chunk if body == 'stream' else '')
                        print(proto, label, c, name, r, f'{speed:.0f}', f'{cost:.0f}', sep=',', flush=True)
finally:
    for server, _ in servers.values():
        server.kill()
        server.wait()
