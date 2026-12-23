#!/usr/bin/env python3
"""The results of ../gateway-jobs.sh, from the runs' logs.

jobs_summary.py RUNS OUT MODELS WAYS

Writes OUT/raw.txt (the line each run printed), OUT/answers.csv (one line an
answer, no text) and OUT/summary.md. The costs are worked out here again from
the logs, and must be those the runs printed.
"""

import json
import pathlib
import sys

runs, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
models = [line.split() for line in sys.argv[3].splitlines() if line.strip()]
ways = sys.argv[4].split()

raw, answers, table = [], ["model,way,record,attempt,lane,input,cache_write,cache_read,output,usd,accepted"], []
for model, *prices in models:
    price_in, price_out, price_read = map(float, prices)
    for way in ways:
        name = f"{model}-{way}"
        line = (runs / f"{name}.line").read_text().strip()
        raw.append(line)
        said = dict(field.split("=", 1) for field in line.split())
        price_write = price_in * (2 if way == "batch-cache" else 1.25)
        rows, open_answer = [], {}
        for text in (runs / name / "jobs.jsonl").read_text().splitlines():
            e = json.loads(text)
            if e.get("event") == "answered":
                t = e["tokens"]
                usd = (
                    t["input"] * price_in
                    + t["cache_write"] * price_write
                    + t["cache_read"] * price_read
                    + t["output"] * price_out
                ) / 1e6
                if e["lane"] == "batch":
                    usd /= 2
                row = [model, way, e["id"], e["attempt"], e["lane"], t["input"], t["cache_write"], t["cache_read"], t["output"], usd, ""]
                rows.append(row)
                open_answer[e["id"]] = row
            elif e.get("event") in ("accepted", "rejected"):
                open_answer[e["id"]][-1] = "yes" if e["event"] == "accepted" else "no"
        answers += [",".join(f"{v:.8f}" if isinstance(v, float) else str(v) for v in row) for row in rows]
        usd = sum(row[9] for row in rows)
        assert abs(usd - float(said["usd"])) < 1e-5, f"{name}: {usd} here, {said['usd']} from the run"
        first = sum(row[3] == 1 and row[10] == "yes" for row in rows)
        prompt = sum(row[5] + row[6] + row[7] for row in rows)
        read = sum(row[7] for row in rows)
        minutes = (int((runs / f"{name}.ended").read_text()) - int((runs / f"{name}.started").read_text())) / 60
        accepted = int(said["accepted"])
        table.append((model, way, said["records"], first, accepted, len(rows), 100 * read / max(prompt, 1), usd, usd / accepted if accepted else None, minutes))

(out / "raw.txt").write_text("\n".join(raw) + "\n")
(out / "answers.csv").write_text("\n".join(answers) + "\n")
lines = [
    "| Model | Way | Records | Accepted at once | Accepted in the end | Answers paid for | Prompt read from the cache | USD in all | USD per 1,000 accepted | Against realtime | Minutes |",
    "|---|---|---|---|---|---|---|---|---|---|---|",
]
base = {row[0]: row[8] for row in table if row[1] == "realtime"}
for model, way, n, first, accepted, paid, hit, usd, per, minutes in table:
    ratio = f"{per / base[model]:.2f}x" if per and base.get(model) else "-"
    each = f"{per * 1000:.3f}" if per else "-"
    lines.append(f"| {model} | {way} | {n} | {first} | {accepted} | {paid} | {hit:.0f}% | {usd:.4f} | {each} | {ratio} | {minutes:.1f} |")
(out / "summary.md").write_text("\n".join(lines) + "\n")
