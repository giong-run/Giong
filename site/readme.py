#!/usr/bin/env python3
"""The parts of README.md that are made from the site's own numbers and drawings.

    python3 site/readme.py          write the results chart (assets/readme-results-*.svg)
                                    and the same results as a table in README.md, from
                                    SCOREBOARD in content.py
    python3 site/readme.py --cards  also draw the pictures that need a browser: README.md's
                                    banner and the social preview (needs Chromium; set
                                    CHROMIUM to its path if it is not on the PATH)

build.py fails while the chart or the table differs from content.py, so a number measured
again cannot change on the site and stay old in the README. Python 3.8+, nothing installed.
"""

import html
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import art      # noqa: E402
import content as C  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site" / "public"
BEGIN = "<!-- results: written by site/readme.py from site/content.py -->"
END = "<!-- /results -->"
FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif"
# GitHub's own text, muted text and rule colours, so that the chart sits on its page.
THEMES = {
    "light": dict(fg="#1f2328", muted="#59636e", rule="#d1d9e0", rival="#afb8c1"),
    "dark": dict(fg="#f0f6fc", muted="#9198a1", rule="#3d444d", rival="#545d68"),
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
        for i, (v, label, who, fill) in enumerate(((g, gl, ours, "#ff6a2b"), (o, ol, theirs, t["rival"]))):
            w, by = max(3, 242 * v / top), y + 11 + 19 * i
            rows.append(f'<path d="M372 {by}h{w:.0f}v16h{-w:.0f}z" fill="{fill}"/>'
                        f'<text x="{380 + w:.0f}" y="{by + 13}" font-size="12.5" fill="{t["muted"]}">'
                        f'<tspan font-weight="600" fill="{t["fg"]}">{e(label)}</tspan> {e(plain(who))}</text>')
        y += step
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 {y}" width="800" height="{y}" '
            f'font-family="{FONT}">{"".join(rows)}</svg>\n')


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


# ---------------------------------------------------------------- pictures
def card(width, height, body, css):
    """A page of one picture, in the site's colours and fonts."""
    faces = "".join(
        f"@font-face{{font-family:'Be Vietnam Pro';font-weight:{w};src:url({(SITE / 'fonts').as_uri()}/be-vietnam-pro-latin-{w}.woff2)}}"
        for w in (400, 600, 800))
    return f'''<!doctype html><meta charset="utf-8"><style>{faces}
*{{margin:0;box-sizing:border-box}} body{{width:{width}px;height:{height}px;overflow:hidden;position:relative;
background:#ff6a2b;color:#0a0c10;font-family:'Be Vietnam Pro';font-weight:600}}
.grove{{position:absolute;inset:0;width:100%;height:100%}} .far{{fill:#f75f1f}} .near{{fill:#ea5210}}
.steed{{position:absolute;bottom:0}} .h{{fill:#0a0c10}} .m{{fill:#fff}}
.text{{position:absolute}} h1{{font-weight:800;letter-spacing:-.045em;line-height:1.02}} p{{line-height:1.45}}
{css}</style>{art.grove()}{art.steed()}<div class="text">{body}</div>'''


CARDS = {
    "readme-banner.png": (1280, 420, 2, card(
        1280, 420, "<h1>giong</h1><p>The Rust runtime built for the agent era</p>",
        ".steed{right:36px;height:384px} .text{left:64px;top:96px} h1{font-size:148px} p{font-size:29px;margin-top:22px}")),
    "social-preview.png": (1280, 640, 1, card(
        1280, 640, "<h1>The Rust runtime<br>built for the<br>agent era</h1><p>giong.run</p>",
        ".steed{right:-10px;height:560px} .text{left:64px;top:72px} h1{font-size:86px} p{font-size:32px;margin-top:36px}")),
}


def draw_cards():
    browser = os.environ.get("CHROMIUM") or next(
        filter(None, map(shutil.which, ("chromium", "chromium-browser", "google-chrome", "chrome"))), None)
    if not browser:
        sys.exit("site/readme.py: no Chromium found. Set CHROMIUM to the path of one.")
    with tempfile.TemporaryDirectory() as tmp:
        for name, (w, h, scale, page) in CARDS.items():
            src, out = Path(tmp) / "card.html", ROOT / "assets" / name
            src.write_text(page, encoding="utf-8")
            subprocess.run([browser, "--headless", "--no-sandbox", "--hide-scrollbars", "--allow-file-access-from-files",
                            f"--force-device-scale-factor={scale}", f"--window-size={w},{h}",
                            f"--screenshot={out}", src.as_uri()], check=True, stderr=subprocess.DEVNULL)
            print("drew", out.relative_to(ROOT))
    shutil.copy(ROOT / "assets" / "social-preview.png", SITE / "assets" / "social-preview.png")


if __name__ == "__main__":
    for path, text in outputs().items():
        path.write_text(text, encoding="utf-8")
        print("wrote", path.relative_to(ROOT))
    if "--cards" in sys.argv[1:]:
        draw_cards()
