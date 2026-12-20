"""The client of bench/gateway-cloud-cache.sh: sends the same requests to a
provider through two models of one giong-gateway, one with cache_hints off
(`plain`) and one with it on (`hints`), and prints what the provider's
`usage` says was read from and written to its prompt cache.

    cloud_cache.py run ADDR PROVIDER MODEL_PLAIN MODEL_HINTS LABEL
    cloud_cache.py summary RAW

PROVIDER is anthropic (/v1/messages) or openai (/v1/chat/completions).
Settings come from the environment (see the script). `run` prints one
key=value line per request; `summary` turns such lines into a table.

Every (run, arm, workload) starts its system prompt with a text of its own,
so no arm reads what another wrote and no run reads an earlier run's cache.
Each line also carries `stop`, why the answer ended: a request the model
refused is no measurement and is counted with the errors.

Workloads
  shared        REQUESTS requests, one every INTERVAL seconds, that share
                the tools and a system prompt of PREFIX_WORDS words and
                differ in the user's question.
  shared_fast   (openai) the same at FAST_RATE requests a minute, above the
                15 a minute per prefix and key that OpenAI's guide names.
  conversation  CONVERSATIONS conversations of TURNS turns; a turn sends
                every turn before it and TURN_WORDS new words, one every
                INTERVAL seconds. The assistant's turns are fixed text, so
                both arms send the same bytes.
  once          (anthropic) ONCE requests whose whole prompt is their own
                and is never sent again: the gateway marks only what it
                has seen repeat, so these must cost the same in both arms.
"""
import http.client
import json
import os
import random
import sys
import threading
import time

VOCAB = ("the of and to in is that for it as with on be at by this from or an are not have "
         "one can all more if when which their has will each about how up out them then she "
         "many some so these would other into two could time than first been its who now "
         "people my made over did down only way find use may water long little very after "
         "words called just where most know get through back much before go good new write "
         "our me man too any day same right look think also around another came come work "
         "three must because does part even place well such here take why help put different "
         "away again off went old number great tell men say small every found still between "
         "name should home big give air line set own under read last never us left end along "
         "while might next sound below saw something thought both few those always show large "
         "often together asked house world going want school important until form food keep "
         "children feet land side without boy once animal life enough took four head above "
         "kind began almost live page got earth need far hand high year mother light country "
         "father let night picture being study second soon story since white ever paper hard "
         "near sentence better best across during today however sure knew try told young sun "
         "thing whole hear example heard several change answer room sea against top turned "
         "learn point city play toward five himself usually money seen car morning").split()


def env(name, default):
    return type(default)(os.environ.get(name, default))


def words(rng, n):
    return " ".join(rng.choice(VOCAB) for _ in range(n))


SUBJECTS = ("The build server", "A reviewer", "The engineer on call", "Every new service",
            "The release manager", "A failing test", "The staging cluster", "Each pull request",
            "A database migration", "A customer report", "The nightly job", "The design document",
            "An incident review", "The deploy script", "A configuration change", "The support team",
            "The monitoring dashboard", "A background worker", "The team lead", "A new colleague")
PREDICATES = ("is checked before the next release goes out",
              "is described in plain words in the weekly notes",
              "is looked at by two people who did not write it",
              "waits until the tests on the main branch have passed",
              "gets a short entry in the project log on the same day",
              "is discussed at the planning meeting on Monday morning",
              "is rolled back first and studied afterwards",
              "has an owner whose name stands at the top of the page",
              "is measured for a week before anyone changes it",
              "is written down with the date and the reason",
              "is tried on a copy of the data before it touches the real one",
              "stays switched off until the documentation is ready",
              "is explained to the people who answer the customers",
              "is kept as small as the task allows",
              "is announced in the team channel an hour ahead",
              "gets a test that fails without the change",
              "is compared with last month's numbers",
              "is handed over with a list of what is still open",
              "is read once more the next morning with fresh eyes",
              "follows the checklist that hangs beside the door",
              "is paused when the error rate climbs above the usual level",
              "is named so that a stranger can guess what it does",
              "is cleaned up as soon as the work behind it is finished",
              "starts with the simplest version that could work",
              "is reported to the customer in the words the customer used")
REASONS = ("because small mistakes there are expensive to undo",
           "so that the next person can follow what happened",
           "unless the team has agreed on an exception in writing",
           "and the result goes into the handbook",
           "since nobody remembers the details three months later",
           "which saves a long search when something breaks at night",
           "even when the deadline is close",
           "so that a quiet weekend stays quiet",
           "because the people who depend on it cannot see inside",
           "and whoever disagrees says so before the work begins",
           "since a clear note is cheaper than a second meeting",
           "which keeps the surprises small",
           "so that the same question is not asked twice",
           "because trust is built from many small kept promises",
           "and the oldest open item is looked at first",
           "since a tidy workspace makes the next change easier")


def prose(rng, n):
    """Ordinary English of at least `n` words: sentences of a team's handbook.
    Random words of VOCAB read like a cipher text to Anthropic's safety
    classifier, which refuses them (stop_reason "refusal"); a refused request
    writes its prompt to the cache and nothing ever reads it."""
    out, count = [], 0
    while count < n:
        sentence = f"{rng.choice(SUBJECTS)} {rng.choice(PREDICATES)}, {rng.choice(REASONS)}."
        out.append(sentence)
        count += len(sentence.split())
    return " ".join(out)


def tools(provider):
    out = []
    for name, what in (("read_file", "Reads a file of the workspace and returns its lines."),
                       ("search", "Searches the workspace for a pattern and returns the matches."),
                       ("run", "Runs a command in the workspace and returns what it printed.")):
        schema = {"type": "object",
                  "properties": {"arg": {"type": "string", "description": "the path, pattern or command"}},
                  "required": ["arg"]}
        if provider == "anthropic":
            out.append({"name": name, "description": what, "input_schema": schema})
        else:
            out.append({"type": "function",
                        "function": {"name": name, "description": what, "parameters": schema}})
    return out


def body(provider, model, system, turns):
    """`turns` is a list of (role, text)."""
    messages = [{"role": role, "content": text} for role, text in turns]
    with_tools = {"tools": tools(provider)} if TOOLS else {}
    if provider == "anthropic":
        return {"model": model, "max_tokens": MAX_TOKENS, "system": system, **with_tools,
                "messages": messages}
    out = {"model": model, "max_completion_tokens": MAX_TOKENS, **with_tools,
           "messages": [{"role": "system", "content": system}] + messages}
    if REASONING_EFFORT:
        out["reasoning_effort"] = REASONING_EFFORT
    return out


def usage(provider, answer):
    """(tokens computed at full price, read from the cache, written to it, output)."""
    u = answer.get("usage") or {}
    if provider == "anthropic":
        return (u.get("input_tokens", 0), u.get("cache_read_input_tokens", 0),
                u.get("cache_creation_input_tokens", 0), u.get("output_tokens", 0))
    # OpenAI counts what it read from and wrote to the cache inside
    # prompt_tokens; cache_write_tokens is reported by the models from
    # GPT-5.6 on.
    details = u.get("prompt_tokens_details") or {}
    read = details.get("cached_tokens", 0)
    written = details.get("cache_write_tokens", 0)
    return (u.get("prompt_tokens", 0) - read - written, read, written,
            u.get("completion_tokens", 0))


def stop_reason(provider, answer):
    """Why the answer ended, in the provider's word, or `-`."""
    if provider == "anthropic":
        reason = answer.get("stop_reason")
    else:
        choices = answer.get("choices") or [{}]
        reason = choices[0].get("finish_reason")
    return str(reason or "-").replace(" ", "_")


LOCK = threading.Lock()


def send(addr, provider, request, tag):
    host, port = addr.split(":")
    path = "/v1/messages" if provider == "anthropic" else "/v1/chat/completions"
    data = json.dumps(request).encode()
    start = time.perf_counter()
    status, code, parts, stop = 0, "", (0, 0, 0, 0), "-"
    try:
        conn = http.client.HTTPConnection(host, int(port), timeout=600)
        conn.request("POST", path, data, {"content-type": "application/json"})
        resp = conn.getresponse()
        text = resp.read()
        status = resp.status
        code = resp.getheader("giong-error") or ""
        if status == 200:
            answer = json.loads(text)
            parts = usage(provider, answer)
            stop = stop_reason(provider, answer)
            if stop == "refusal":
                sys.stderr.write(f"{tag} refused by the model: {text[:300]!r}\n")
        else:
            # A provider's refusal says why (a rate limit, a model's name): the
            # first line of it goes to stderr, never a header.
            sys.stderr.write(f"{tag} status={status} {text[:300]!r}\n")
        conn.close()
    except (OSError, ValueError, http.client.HTTPException) as e:
        sys.stderr.write(f"{tag} failed: {e}\n")
    ms = (time.perf_counter() - start) * 1000
    with LOCK:
        print(f"{tag} status={status} error={code or '-'} ms={ms:.0f} input={parts[0]} "
              f"cache_read={parts[1]} cache_write={parts[2]} output={parts[3]} stop={stop}",
              flush=True)


def paced(count, interval, job):
    """Starts job(n) every `interval` seconds, each on a thread of its own, and
    waits for all: a slow answer does not delay the next request."""
    threads = []
    begin = time.perf_counter()
    for n in range(count):
        wait = begin + n * interval - time.perf_counter()
        if wait > 0:
            time.sleep(wait)
        t = threading.Thread(target=job, args=(n,))
        t.start()
        threads.append(t)
    for t in threads:
        t.join()


def run(addr, provider, models, label):
    run_id = f"{label}-{int(time.time())}"
    content = random.Random(SEED)
    mode = TEXT or ("prose" if provider == "anthropic" else "words")
    text = prose if mode == "prose" else words
    # In prose the user's turn asks for one word, so the answer is an answer.
    ask = "Reply with the single word noted. " if mode == "prose" else ""
    prefix = text(content, PREFIX_WORDS)
    questions = [ask + text(content, 30) for _ in range(max(REQUESTS, FAST_REQUESTS, ONCE))]
    steps = [[ask + text(content, TURN_WORDS) for _ in range(TURNS)]
             for _ in range(CONVERSATIONS)]
    once = [text(content, PREFIX_WORDS) for _ in range(ONCE)]
    workloads = ["shared", "conversation"]
    workloads += ["once"] if provider == "anthropic" else ["shared_fast"]
    workloads = [w for w in workloads if not ONLY or w in ONLY]
    for workload in workloads:
        # The arms take turns going first, so neither always meets the
        # provider at the same moment of the run.
        arms = ["plain", "hints"] if workloads.index(workload) % 2 == 0 else ["hints", "plain"]
        for arm in arms:
            model = models[arm]
            own = f"Run {run_id}, {arm}, {workload}. "
            tag = f"provider={provider} model={label} arm={arm} workload={workload} text={mode}"
            if workload in ("shared", "shared_fast"):
                count = REQUESTS if workload == "shared" else FAST_REQUESTS
                interval = INTERVAL if workload == "shared" else 60.0 / FAST_RATE
                system = own + prefix
                paced(count, interval, lambda n: send(
                    addr, provider, body(provider, model, system, [("user", questions[n])]),
                    f"{tag} n={n}"))
            elif workload == "once":
                paced(ONCE, INTERVAL, lambda n: send(
                    addr, provider,
                    body(provider, model, f"{own}Request {n}. {once[n]}", [("user", questions[n])]),
                    f"{tag} n={n}"))
            else:
                for c in range(CONVERSATIONS):
                    system = f"{own}Conversation {c}. {prefix}"
                    turns = []
                    for t in range(TURNS):
                        begin = time.perf_counter()
                        turns.append(("user", steps[c][t]))
                        send(addr, provider, body(provider, model, system, turns),
                             f"{tag} n={c}.{t}")
                        turns.append(("assistant", f"Noted, step {t} of conversation {c} is done."))
                        rest = INTERVAL - (time.perf_counter() - begin)
                        if rest > 0 and t + 1 < TURNS:
                            time.sleep(rest)


def summary(raw):
    rows = []
    for line in open(raw):
        if line.startswith("provider="):
            rows.append(dict(kv.split("=", 1) for kv in line.split()))
    keys = []
    for r in rows:
        k = (r["provider"], r["model"], r["workload"])
        if k not in keys:
            keys.append(k)
    print("Tokens are sums over the requests that got an answer; a request the model refused "
          "(`stop_reason` \"refusal\") counts as an error. `price` is what the prompts cost "
          "in tokens at the full input price: tokens computed, plus those written to the cache "
          f"times {WRITE_PRICE} (Anthropic) or {OPENAI_WRITE_PRICE} (OpenAI), plus those read from it "
          f"times the provider's price for a read ({ANTHROPIC_READ_PRICE} Anthropic, "
          f"{OPENAI_READ_PRICE} OpenAI as set for this run).\n")
    print("| provider | model | workload | arm | answers | errors | prompt tokens | read from cache | "
          "written to cache | price | against plain | median ms |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|")
    for provider, model, workload in keys:
        base = None
        for arm in ("plain", "hints"):
            rs = [r for r in rows if (r["provider"], r["model"], r["workload"], r["arm"]) ==
                  (provider, model, workload, arm)]
            ok = [r for r in rs if r["status"] == "200" and r.get("stop") != "refusal"]
            if not rs:
                continue
            computed = sum(int(r["input"]) for r in ok)
            read = sum(int(r["cache_read"]) for r in ok)
            written = sum(int(r["cache_write"]) for r in ok)
            total = computed + read + written
            read_price = ANTHROPIC_READ_PRICE if provider == "anthropic" else OPENAI_READ_PRICE
            write_price = WRITE_PRICE if provider == "anthropic" else OPENAI_WRITE_PRICE
            price = computed + write_price * written + read_price * read
            if arm == "plain":
                base = price
            against = f"{price / base:.2f}x" if base else "-"
            ms = sorted(float(r["ms"]) for r in ok)
            median = f"{ms[len(ms) // 2]:.0f}" if ms else "-"
            share = f"{read} ({100 * read / total:.0f}%)" if total else "0"
            print(f"| {provider} | {model} | {workload} | {arm} | {len(ok)} | {len(rs) - len(ok)} | "
                  f"{total} | {share} | {written} | {price:.0f} | {against} | {median} |")
    refused = [r for r in rows if r["workload"] == "refused_key"]
    if refused:
        print("\nA key the provider does not know, through the gateway:\n")
        for r in refused:
            print(f"- {r['provider']}: status {r['status']}, `giong-error: {r['error']}`")


MAX_TOKENS = env("MAX_TOKENS", 32)
PREFIX_WORDS = env("PREFIX_WORDS", 6000)
REQUESTS = env("REQUESTS", 20)
INTERVAL = env("INTERVAL", 8.0)
FAST_REQUESTS = env("FAST_REQUESTS", 30)
FAST_RATE = env("FAST_RATE", 30.0)
CONVERSATIONS = env("CONVERSATIONS", 3)
TURNS = env("TURNS", 10)
TURN_WORDS = env("TURN_WORDS", 300)
ONCE = env("ONCE", 10)
SEED = env("SEED", 1)
ONLY = os.environ.get("ONLY", "").split()
# (openai) Sent as `reasoning_effort` when set. The models from GPT-5.6 on
# refuse function tools on /v1/chat/completions unless it is "none".
REASONING_EFFORT = os.environ.get("REASONING_EFFORT", "")
# 0 leaves the tools out of every request: the shared part of a prompt is
# then its system prompt alone. For a model that takes no function tools
# on /v1/chat/completions.
TOOLS = env("TOOLS", 1)
# What the prompts are made of: `prose` (sentences of a handbook) or `words`
# (random common words). Unset: prose for anthropic, whose classifier
# refuses the random words, and words for openai.
TEXT = os.environ.get("TEXT", "")
WRITE_PRICE = env("WRITE_PRICE", 1.25)
ANTHROPIC_READ_PRICE = env("ANTHROPIC_READ_PRICE", 0.1)
OPENAI_READ_PRICE = env("OPENAI_READ_PRICE", 0.1)
# OpenAI's guide: from GPT-5.6 on a cache write costs 1.25 times the input
# price (it replaces the input charge for those tokens); the models before
# it report no cache writes and charge none.
OPENAI_WRITE_PRICE = env("OPENAI_WRITE_PRICE", 1.25)

if __name__ == "__main__":
    if sys.argv[1] == "summary":
        summary(sys.argv[2])
    elif sys.argv[1] == "refused":
        addr, provider, model = sys.argv[2:5]
        send(addr, provider, body(provider, model, "hi", [("user", "hi")]),
             f"provider={provider} model=- arm=- workload=refused_key n=0")
    else:
        addr, provider, plain, hints, label = sys.argv[2:7]
        run(addr, provider, {"plain": plain, "hints": hints}, label)
