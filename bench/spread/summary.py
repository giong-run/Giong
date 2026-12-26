"""The table of bench/spread.sh: summary.py <directory of its files>."""

import csv
import glob
import os
import re
import sys
from statistics import median

# The seconds of a run: normal load, right after the slow spell, the end.
BEFORE, AFTER, END = (5, 15), (30, 40), (40, 55)
# The first one after it.
SLOW_UNTIL = 25


def show(values):
    middle = f"{median(values):.0f}"
    if len(values) == 1:
        return middle
    return f"{middle} ({min(values):.0f}-{max(values):.0f})"


def main():
    runs = {}
    for path in glob.glob(os.path.join(sys.argv[1], "*-r*.workers.csv")):
        name, case, driver, spread = re.match(
            r"(.*/(\w+)-(\w+)-(on|off)-r\d+)\.workers\.csv$", path
        ).groups()
        with open(name + ".csv") as file:
            seconds = [
                {k: float(v) for k, v in row.items()} for row in csv.DictReader(file)
            ]
        with open(path) as file:
            workers = [
                [[int(n) for n in part.split()] for part in line.split(",")]
                for line in file
            ]

        def ms(key, span):
            return median(second[key] for second in seconds[span[0] : span[1]])

        normal = ms("p50_ms", BEFORE)
        slow = [
            i for i, second in enumerate(seconds) if second["p50_ms"] > 2.5 * normal
        ]
        # Seconds until p50 is below 2.5 times the normal one, and stays so.
        back = max(0, max(slow, default=0) + 1 - SLOW_UNTIL)
        end = [line[0] for line in workers[END[0] : END[1]]]
        answered = [sum(worker) for worker in zip(*end)]
        runs.setdefault((case, driver, spread), []).append(
            {
                "before": normal,
                "back": str(back) if back < len(seconds) - SLOW_UNTIL else "no",
                "after": ms("p50_ms", AFTER),
                "end": ms("p50_ms", END),
                "p99": ms("p99_ms", END),
                "share": 100 * max(answered) / max(1, sum(answered)),
                "closed": sum(workers[-1][1]),
                "broken": sum(second["broken"] for second in seconds),
                "failed": sum(second["failed"] for second in seconds[END[0] :]),
            }
        )
    print(
        "| case | driver | spreading | rounds | p50 before, ms |"
        " s until back, each round | p50 5-15 s after | p50 15-30 s after | p99 then | busiest worker's share then, % |"
        " connections closed | attempts broken | requests failed 15-30 s after |"
    )
    print("|" + "---|" * 13)
    order = {"db": 0, "cpu": 1, "even": 2}
    for key in sorted(runs, key=lambda k: (order[k[0]], k[1] != "io_uring", k[2] == "on")):
        rounds = runs[key]
        fields = "after end p99 share closed broken failed".split()
        cells = [show([one["before"] for one in rounds])]
        back = sorted((one["back"] for one in rounds), key=lambda s: (len(s), s))
        cells.append(", ".join(back))
        cells += [show([one[field] for one in rounds]) for field in fields]
        print(f"| {' | '.join(key)} | {len(rounds)} | {' | '.join(cells)} |")


main()
