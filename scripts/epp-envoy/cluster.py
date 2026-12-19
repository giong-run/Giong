#!/usr/bin/env python3
"""Changes in a real Kubernetes API, seen through Envoy and the picker.

    cluster.py [STEP...]

Run by scripts/epp-kube.sh, which says in the environment where things
are: EPP_FRONT (Envoy's listener), EPP_POD_PORT, EPP_KUBECTL and KUBECONFIG,
EPP_ETCDCTL and EPP_ETCD (etcd's client address), EPP_STATE (the folder
with api.sh, which starts the API server, api.pid, log/picker.log and
account/token, the file the picker reads its token from).

Each step changes the cluster and sends requests with prompts of their own
until the pods that answer are the ones expected, within a time limit. The
steps, in the order they run without arguments:

  ready      a pod that is not ready gets nothing; ready again, it serves
  labels     a pod whose labels leave the pool's selector, and come back
  deleting   a pod being deleted (held by a finalizer), gone, made anew
             without an address, then ready with one
  pool       the pool's selector changes, and changes back
  nopool     the pool is deleted (503, GIONG-E4420) and made anew
  rights     the picker's role binding is deleted and made anew
  restart    the API server stops: the pods read last serve; it starts
             again: a change made afterwards is seen, and the picker,
             whose pool is older than the server's start, asks it next
             to nothing in 20 s (apiserver_request_total)
  token      the service account is made anew, so the API refuses the old
             token: the pods read last serve; a new token in the picker's
             file: it follows again
  expired    while the picker is stopped (SIGSTOP), etcd is compacted past
             the version it watches from: it lists anew (410)
  silent     the API server is stopped where it stands (SIGSTOP): the
             picker notices the silence within 90 s, keeps the pods read
             last, and follows again once the server runs

Prints one line per check and exits 1 if any failed. Standard library only.
"""

import json
import os
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

FRONT = int(os.environ["EPP_FRONT"])
POD_PORT = int(os.environ["EPP_POD_PORT"])
KUBECTL = [os.environ["EPP_KUBECTL"]]
ETCDCTL = [os.environ["EPP_ETCDCTL"], "--endpoints", os.environ["EPP_ETCD"]]
STATE = os.environ["EPP_STATE"]
PICKER_LOG = os.path.join(STATE, "log", "picker.log")
# A change the picker is told of by a watch arrives well within this.
SOON = 15

failed = []


def run(*command, stdin=None):
    return subprocess.run(list(command), input=stdin, capture_output=True, text=True)


def k(*args, stdin=None, namespace=True):
    command = KUBECTL + (["-n", "models"] if namespace else []) + list(args)
    done = run(*command, stdin=stdin)
    if done.returncode != 0:
        raise SystemExit(f"kubectl {' '.join(args)}: {done.stderr}")
    return done.stdout


def ask():
    """One request with a prompt of its own: the pod that served, or the refusal."""
    body = json.dumps({"model": "qwen", "messages": [{"role": "user", "content": str(uuid.uuid4()) * 8}]})
    request = urllib.request.Request(
        f"http://127.0.0.1:{FRONT}/v1/chat/completions",
        data=body.encode(),
        headers={"content-type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=10) as answer:
            return json.loads(answer.read())["me"].split(":")[0]
    except urllib.error.HTTPError as e:
        return f"{e.code} {e.headers.get('giong-error', '')}".strip()
    except OSError as e:
        return f"no answer ({e})"


def serving(requests=24):
    got = {}
    for _ in range(requests):
        who = ask()
        got[who] = got.get(who, 0) + 1
    return got


def check(ok, what, detail=""):
    print(f"{'ok  ' if ok else 'FAIL'}  {what}{': ' if detail else ''}{detail}", flush=True)
    if not ok:
        failed.append(what)
    return ok


def until(what, want, within=SOON):
    began = time.time()
    while True:
        got = serving()
        if want(got) or time.time() - began > within:
            return check(want(got), what, f"after {time.time() - began:.1f} s {sorted(got.items())}")
        time.sleep(0.2)


def only(*last):
    want = {f"127.0.0.{n}" for n in last}
    return lambda got: set(got) == want


def status(name, ready=True, ip=None):
    new = {"phase": "Running", "conditions": [{"type": "Ready", "status": "True" if ready else "False"}]}
    if ip:
        new["podIP"] = ip
        new["podIPs"] = [{"ip": ip}]
    k("patch", "pod", name, "--subresource=status", "--type=merge", "-p", json.dumps({"status": new}))


def pod(name):
    k("apply", "-f", "-", stdin=json.dumps({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "models", "labels": {"app": "qwen"}},
        "spec": {"containers": [{"name": "engine", "image": "example.invalid/engine:1"}]},
    }))


def anew(kind, name):
    """Deletes an object and returns what makes it again."""
    made = json.loads(k("get", kind, name, "-o", "json"))
    for field in ("uid", "resourceVersion", "creationTimestamp", "generation", "managedFields"):
        made["metadata"].pop(field, None)
    made.pop("status", None)
    k("delete", kind, name)
    return json.dumps(made)


def said_since(at):
    with open(PICKER_LOG) as log:
        log.seek(at)
        return log.read()


def api_pid():
    with open(os.path.join(STATE, "api.pid")) as f:
        return int(f.read())


def api_stop():
    pid = api_pid()
    os.kill(pid, signal.SIGTERM)
    while os.path.exists(f"/proc/{pid}"):
        time.sleep(0.1)


def api_start():
    started = run(os.path.join(STATE, "api.sh"))
    if started.returncode != 0:
        raise SystemExit(f"the API server did not start again: {started.stderr}")


def picker_pid():
    """The picker: the process whose output is the picker's log."""
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            try:
                if os.readlink(f"/proc/{entry}/fd/1") == PICKER_LOG:
                    return int(entry)
            except OSError:
                pass
    raise SystemExit("the picker does not run")


def a_change_is_seen(what):
    status("qwen-2", ready=False)
    until(what, only(1, 3), within=45)
    status("qwen-2", ready=True)
    until("and back", only(1, 2, 3))


def ready():
    for n in (1, 2, 3):
        pod(f"qwen-{n}")
        status(f"qwen-{n}", ip=f"127.0.0.{n}")
    until("three ready pods serve", only(1, 2, 3), within=30)
    status("qwen-2", ready=False)
    until("a pod that is not ready gets nothing", only(1, 3))
    status("qwen-2", ready=True)
    until("ready again, it serves", only(1, 2, 3))


def labels():
    k("label", "pod", "qwen-1", "app=other", "--overwrite")
    until("a pod whose labels leave the selector gets nothing", only(2, 3))
    k("label", "pod", "qwen-1", "app=qwen", "--overwrite")
    until("with the labels back it serves", only(1, 2, 3))


def deleting():
    # No kubelet ends the pod: a finalizer keeps it there, marked.
    k("patch", "pod", "qwen-3", "--type=merge", "-p", '{"metadata":{"finalizers":["example.invalid/hold"]}}')
    k("delete", "pod", "qwen-3", "--wait=false")
    stamp = k("get", "pod", "qwen-3", "-o", "jsonpath={.metadata.deletionTimestamp}")
    check(bool(stamp), "a pod held by a finalizer is marked as being deleted", stamp)
    until("a pod being deleted gets nothing", only(1, 2))
    k("patch", "pod", "qwen-3", "--type=merge", "-p", '{"metadata":{"finalizers":null}}')
    time.sleep(1)
    check(k("get", "pod", "qwen-3", "--ignore-not-found") == "", "the pod is gone")
    until("gone, it gets nothing", only(1, 2))
    pod("qwen-3")
    time.sleep(1)
    until("made anew without an address, it gets nothing", only(1, 2))
    status("qwen-3", ip="127.0.0.3")
    until("ready, with its address, it serves", only(1, 2, 3))


def pool():
    k("label", "pod", "qwen-2", "tier=a", "--overwrite")
    k("patch", "inferencepool", "qwen", "--type=merge", "-p",
      '{"spec":{"selector":{"matchLabels":{"app":"qwen","tier":"a"}}}}')
    until("a pool whose selector changes selects other pods", only(2))
    k("patch", "inferencepool", "qwen", "--type=json", "-p",
      '[{"op":"remove","path":"/spec/selector/matchLabels/tier"}]')
    until("and back", only(1, 2, 3))


def nopool():
    made = anew("inferencepool", "qwen")
    until("a pool deleted: 503 with GIONG-E4420", lambda got: set(got) == {"503 GIONG-E4420"})
    k("apply", "-f", "-", stdin=made)
    until("made anew, another pool of the name, it serves", only(1, 2, 3))


def rights():
    made = anew("rolebinding", "giong-picker")
    # The API ends the picker's watches when it ends them: within a watch.
    until("without its role binding the picker has no pool", lambda got: set(got) == {"503 GIONG-E4420"}, within=70)
    k("apply", "-f", "-", stdin=made)
    until("with it back the picker serves", only(1, 2, 3), within=45)


def api_requests():
    """The requests for pools and for pods the API server has answered since it started."""
    asked = {"inferencepools": 0, "pods": 0}
    for line in k("get", "--raw", "/metrics", namespace=False).splitlines():
        if line.startswith("apiserver_request_total{"):
            for resource in asked:
                if f'resource="{resource}"' in line:
                    asked[resource] += int(float(line.rsplit(" ", 1)[1]))
    return asked


def restart():
    api_stop()
    time.sleep(3)
    got = serving()
    check(only(1, 2, 3)(got), "with the API server down the pods read last serve", str(sorted(got.items())))
    api_start()
    a_change_is_seen("the API server back, a change made after it is seen")
    # A server that has just started keeps no events as old as the pool,
    # and calls the pool's own version too old to watch from (410). The
    # picker then watches the pool from no version; asking again from the
    # same one would be refused again, some hundred times in this time.
    # Nothing else asks this API server for pools or pods meanwhile: a
    # watch is counted when it ends, and the picker's last 50 s.
    before = api_requests()
    time.sleep(20)
    after = api_requests()
    grew = {resource: after[resource] - before[resource] for resource in before}
    check(max(grew.values()) <= 10, "left alone for 20 s the picker asks the API server next to nothing", str(grew))
    a_change_is_seen("and a change is still seen")


def token():
    at = os.path.getsize(PICKER_LOG)
    # The account made anew: a token of the old one is worth nothing.
    k("delete", "serviceaccount", "giong-picker")
    k("create", "serviceaccount", "giong-picker")
    began = time.time()
    while " 401 " not in said_since(at) and time.time() - began < 90:
        time.sleep(0.5)
    said = said_since(at)
    check(" 401 " in said and "GIONG-E4421" in said, "the picker says the API refuses its token",
          f"after {time.time() - began:.1f} s {said[:150]!r}")
    got = serving()
    check(only(1, 2, 3)(got), "the pods read last serve meanwhile", str(sorted(got.items())))
    # A new token, put in place as the kubelet does: the file is replaced.
    new = os.path.join(STATE, "account", "token")
    with open(new + ".new", "w") as f:
        f.write(k("create", "token", "giong-picker", "--duration", "1h"))
    os.replace(new + ".new", new)
    a_change_is_seen("with a new token in its file the picker follows the pods again")


def expired():
    old = json.loads(k("get", "--raw", "/api/v1/namespaces/models/pods?limit=1", namespace=False))
    old = old["metadata"]["resourceVersion"]
    picker = picker_pid()
    os.kill(picker, signal.SIGSTOP)  # it keeps the version it watches from
    try:
        for n in range(40):
            k("label", "pod", "qwen-1", f"round={n}", "--overwrite")
        status("qwen-2", ready=False)
        revision = json.loads(run(*ETCDCTL, "endpoint", "status", "-w", "json").stdout)[0]["Status"]["header"]["revision"]
        compacted = run(*ETCDCTL, "compact", str(revision))
        if compacted.returncode != 0:
            raise SystemExit(f"etcdctl compact: {compacted.stderr}")
        # A new API server has no cache that still holds the old versions.
        api_stop()
        api_start()
        probe = run(*KUBECTL, "get", "--raw",
                    f"/api/v1/namespaces/models/pods?watch=1&resourceVersion={old}&timeoutSeconds=1")
        answer = probe.stdout + probe.stderr
        check("too old resource version" in answer, f"the API calls version {old} too old (compacted at {revision})",
              repr(answer[:120]))
    finally:
        os.kill(picker, signal.SIGCONT)
    until("the picker lists anew and has what changed meanwhile", only(1, 3), within=45)
    status("qwen-2", ready=True)
    until("and back", only(1, 2, 3))


def silent():
    at = os.path.getsize(PICKER_LOG)
    api = api_pid()
    os.kill(api, signal.SIGSTOP)  # its connections stay open and say nothing
    began = time.time()
    try:
        while not said_since(at) and time.time() - began < 90:
            time.sleep(1)
        said = said_since(at)
        check("GIONG-E4421" in said, "an API server that went silent is noticed",
              f"after {time.time() - began:.0f} s {said[:150]!r}")
        got = serving()
        check(only(1, 2, 3)(got), "the pods read last serve meanwhile", str(sorted(got.items())))
    finally:
        os.kill(api, signal.SIGCONT)
    a_change_is_seen("the API server running again, a change is seen")


STEPS = [ready, labels, deleting, pool, nopool, rights, restart, token, expired, silent]
names = sys.argv[1:] or [step.__name__ for step in STEPS]
for name in names:
    step = next((step for step in STEPS if step.__name__ == name), None)
    if step is None:
        raise SystemExit(f"no step {name!r}: {' '.join(s.__name__ for s in STEPS)}")
    print(f"== {name}", flush=True)
    step()
print(f"FAILED: {len(failed)} checks" if failed else f"all {len(names)} steps passed")
sys.exit(1 if failed else 0)
