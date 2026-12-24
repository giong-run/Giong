#!/usr/bin/env python3
"""The parts of README.md that are made from the site's own numbers.

    python3 site/readme.py

It writes the results chart (assets/readme-results-*.svg) and the same results as a table in
README.md, from SCOREBOARD in content.py. The banner is drawn by pictures.py.

build.py fails while the chart or the table differs from content.py, so a number measured
again cannot change on the site and stay old in the README. Python 3.8+, nothing installed.
"""

import html
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import content as C  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
BEGIN = "<!-- results: written by site/readme.py from site/content.py -->"
END = "<!-- /results -->"
FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif"
# GitHub's own text, muted text and rule colours, so that the chart sits on its page.
THEMES = {
    "light": dict(fg="#1f2328", muted="#59636e", rule="#d1d9e0", rival="#afb8c1", heat=("#c23c06", "#ff6a2b", "#ff9a5c")),
    "dark": dict(fg="#f0f6fc", muted="#9198a1", rule="#3d444d", rival="#545d68", heat=("#7a1e05", "#ff6a2b", "#ffc58a")),
}


def plain(text):
    return text.replace("`", "")


def chart(theme):
    """Every row of SCOREBOARD: how many times, the job, and a bar for each side."""
    t, rows, y, step = THEMES[theme], [], 0, 58
    for r in C.SCOREBOARD["rows"]:
        job, ours, theirs, g, o, gl, ol, verdict, unit = r[:9]
        e, top = html.escape, max(g, o)
        if y:
            rows.append(f'<path d="M0 {y}H800" stroke="{t["rule"]}"/>')
        rows.append(f'<text x="0" y="{y + 38}" font-size="25" font-weight="800" fill="{t["fg"]}">{e(verdict)}</text>')
        rows.append(f'<text x="96" y="{y + 26}" font-size="15" font-weight="600" fill="{t["fg"]}">{e(plain(job))}</text>')
        rows.append(f'<text x="96" y="{y + 44}" font-size="12.5" fill="{t["muted"]}">{e(plain(unit))}</text>')
        for i, (v, label, who, fill) in enumerate(((g, gl, ours, "url(#heat)"), (o, ol, theirs, t["rival"]))):
            w, by = max(3, 242 * v / top), y + 11 + 19 * i
            rows.append(f'<path d="M372 {by}h{w:.0f}v16h{-w:.0f}z" fill="{fill}"/>'
                        f'<text x="{380 + w:.0f}" y="{by + 13}" font-size="12.5" fill="{t["muted"]}">'
                        f'<tspan font-weight="600" fill="{t["fg"]}">{e(label)}</tspan> {e(plain(who))}</text>')
        y += step
    stops = "".join(f'<stop offset="{at}" stop-color="{c}"/>' for at, c in zip((0, .62, 1), t["heat"]))
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 {y}" width="800" height="{y}" '
            f'font-family="{FONT}"><defs><linearGradient id="heat">{stops}</linearGradient></defs>{"".join(rows)}</svg>\n')


def table():
    rows = ["| | giong | the other | |", "|---|---|---|---|"]
    for job, ours, theirs, _, _, gl, ol, verdict, unit, src, *lower in C.SCOREBOARD["rows"]:
        name = "raw results" if src.endswith("README.md") else src
        rows.append(f"| **{job}**, {unit} | {gl} ({ours}) | {ol} ({theirs}) "
                    f"| **{verdict}**{' less' if lower else ''}, [{name}]({src}) |")
    return "\n".join(rows)


def with_table(readme):
    head, rest = readme.split(BEGIN, 1)
    return f"{head}{BEGIN}\n\n{table()}\n\n{END}{rest.split(END, 1)[1]}"


def outputs():
    """What this file writes: path to text."""
    files = {ROOT / "assets" / f"readme-results-{name}.svg": chart(name) for name in THEMES}
    readme = ROOT / "README.md"
    files[readme] = with_table(readme.read_text(encoding="utf-8"))
    return files


def stale():
    """The files that no longer say what content.py says."""
    return [p.relative_to(ROOT).as_posix() for p, text in outputs().items()
            if not p.is_file() or p.read_text(encoding="utf-8") != text]


if __name__ == "__main__":
    for path, text in outputs().items():
        path.write_text(text, encoding="utf-8")
        print("wrote", path.relative_to(ROOT))
