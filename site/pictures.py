#!/usr/bin/env python3
"""Draws the pictures of the iron horse that the site and README.md use.

    python3 site/pictures.py             every picture
    python3 site/pictures.py horse       only those whose name starts with "horse"

The horse is the one of the home page: site/public/horse.js, drawn here frame by frame in a
headless Chromium. The stills stand in where the live one does not run: readers who ask for
reduced motion, browsers without WebGL 2 or JavaScript, link previews and GitHub. Run it
after a change to horse.js, and look at the result. Needs Chromium (set CHROMIUM to its path
if it is not on the PATH) and Pillow; the site build needs neither.
"""

import json
import math
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site" / "public"
LIT = [1.0] * 9
FONTS = "".join(
    f"@font-face{{font-family:{name};font-weight:{weight};font-stretch:100% 118%;src:url({(SITE / 'fonts' / file).as_uri()})}}"
    for name, weight, file in (("Archivo", "600 750", "archivo-latin.woff2"), ("Text", "400", "be-vietnam-pro-latin-400.woff2")))

# Stills on the page's black: (width, height, camera and state over the hero's own). The first uses the
# hero's camera untouched, so that the live horse takes its place without a jump.
STILLS = {
    "horse": (1200, 1000, {}),
    "horse-cold": (1200, 1000, {"heat": [0.0] * 9, "sparks": 1}),
    "horse-head": (1200, 700, {"yaw": -0.55, "pitch": 0.13, "far": 1.86, "x": 0.34, "y": -0.44}),
    "horse-eye": (1500, 900, {"yaw": -0.42, "pitch": 0.02, "far": 1.32, "x": 0.12, "y": -0.22}),
}
BANNER = (1280, 400)
FRAMES, SECONDS = 72, 6.0


def page(width, height, css, body, frames, stage):
    """A page that draws `frames` of the horse one under another, each `width` by `height`,
    with `body` over every one."""
    x, y, w, h = stage
    return f'''<!doctype html><meta charset="utf-8"><style>{FONTS}
*{{margin:0;box-sizing:border-box}} body{{width:{width}px;color:#f1f2f4;font-family:Text}}
.f{{position:relative;width:{width}px;height:{height}px;overflow:hidden}} .f canvas{{position:absolute;left:{x}px;top:{y}px;width:{w}px;height:{h}px}}
.text{{position:absolute}} h1{{font-family:Archivo;font-weight:720;font-stretch:118%;letter-spacing:-.035em;line-height:.95}} {css}</style><body>
<script src="{(SITE / "horse.js").as_uri()}"></script><script>
var frames = {json.dumps(frames)}, gl = document.createElement("canvas");
gl.width = {w} * devicePixelRatio; gl.height = {h} * devicePixelRatio;
giongHorse.renderer(gl, {{ anyway: true, keep: true, sparks: frames[0].sparks || 700 }}, function (draw) {{
  frames.forEach(function (f) {{
    var box = document.createElement("div"), copy = document.createElement("canvas");
    box.className = "f"; box.innerHTML = {json.dumps(body)};
    copy.width = gl.width; copy.height = gl.height;
    draw(Object.assign({{ time: 3, rise: 9, flash: 0 }}, giongHorse.camera, f, {{ heat: new Float32Array(f.heat || {LIT}) }}));
    copy.getContext("2d").drawImage(gl, 0, 0);
    box.prepend(copy); document.body.append(box);
  }});
}});
</script>'''


def shoot(html, width, height, scale, out):
    browser = os.environ.get("CHROMIUM") or next(
        filter(None, map(shutil.which, ("chromium", "chromium-browser", "google-chrome", "chrome"))), None)
    if not browser:
        sys.exit("site/pictures.py: no Chromium found. Set CHROMIUM to the path of one.")
    src = out.with_suffix(".html")
    src.write_text(html, encoding="utf-8")
    subprocess.run([browser, "--headless", "--no-sandbox", "--hide-scrollbars", "--allow-file-access-from-files",
                    "--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader", "--ignore-gpu-blocklist",
                    "--default-background-color=00000000", "--virtual-time-budget=20000",
                    f"--force-device-scale-factor={scale}", f"--window-size={width},{height}",
                    f"--screenshot={out}", src.as_uri()], check=True, stderr=subprocess.DEVNULL)
    from PIL import Image
    if len(Image.open(out).convert("RGB").quantize(64).getcolors()) < 20:
        sys.exit(f"site/pictures.py: {out.name} came out empty. This Chromium drew nothing: does it have WebGL 2?")


def turn(t):
    """The state `t` (0 to 1) of the way through the banner, which ends where it began: the horse
    looks from side to side once, and its mane fills and empties twice."""
    angle, t = 2 * math.pi * t, 2 * t % 1
    heat, sent = [], 0.70
    for i in range(9):
        queued = 0.06 + 0.055 * i
        if t < queued:
            h = 0.12
        elif t < sent:
            h = 0.12 + 0.88 * (1 - math.exp(-(t - queued) * 60))
        else:
            h = 0.12 + 1.38 * math.exp(-(t - sent) * 22)
        heat.append(round(h, 3))
    return {"heat": heat, "flash": round(math.exp(-(t - sent) * 26), 3) if t >= sent else 0, "time": 3 + 1.5 * math.sin(angle),
            "yaw": -0.06 + 0.42 * math.cos(angle), "pitch": 0.05 + 0.02 * math.sin(angle)}


def main(only):
    from PIL import Image

    def wanted(name):
        return name.startswith(only)

    def say(path):
        print(f"drew {path.relative_to(ROOT)}, {path.stat().st_size // 1024} KiB")
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for name, (w, h, state) in STILLS.items():
            if wanted(name):
                shot, out = tmp / f"{name}.png", SITE / "assets" / f"{name}.webp"
                shoot(page(w, h, "body{background:#07080a}", "", [state], (0, 0, w, h)), w, h, 1, shot)
                Image.open(shot).convert("RGB").save(out, quality=88, method=6)
                say(out)
        ground = "body{background:#07080a} .f{background:radial-gradient(620px 420px at 74% 50%,#160d0a,#07080a)} "
        if wanted("social-preview"):
            shoot(page(1280, 640, ground + ".text{left:64px;top:70px} h1{font-size:79px} p{font-size:30px;margin-top:40px;color:#aeb4bf}",
                       '<div class="text"><h1>The Rust<br>runtime built<br>for the<br>agent era</h1><p>giong.run</p></div>',
                       [{}], (556, -16, 790, 658)), 1280, 640, 1, tmp / "social.png")
            for folder in (ROOT / "assets", SITE / "assets"):
                Image.open(tmp / "social.png").convert("RGB").save(folder / "social-preview.png", optimize=True)
                say(folder / "social-preview.png")
        if wanted("readme-banner"):
            w, h = BANNER
            css = ground + ".text{left:60px;top:92px} h1{font-size:150px} p{font-size:29px;margin-top:26px;color:#c9ced6}"
            text = '<div class="text"><h1>giong</h1><p>The Rust runtime built for the agent era</p></div>'
            stage = (712, -6, 552, 460)
            shoot(page(w, h, css, text, [{}], stage), w, h, 2, tmp / "still.png")
            Image.open(tmp / "still.png").convert("RGB").save(ROOT / "assets" / "readme-banner.webp", quality=86, method=6)
            say(ROOT / "assets" / "readme-banner.webp")
            frames = []
            for part in range(0, FRAMES, 9):       # a few at a time: a page has a limit on height
                states = [turn(i / FRAMES) for i in range(part, min(part + 9, FRAMES))]
                strip = tmp / f"strip{part}.png"
                shoot(page(w, h, css, text, states, stage), w, h * len(states), 1, strip)
                sheet = Image.open(strip).convert("RGB")
                frames += [sheet.crop((0, h * i, w, h * (i + 1))) for i in range(len(states))]
            out = ROOT / "assets" / "readme-banner-live.webp"
            frames[0].save(out, save_all=True, append_images=frames[1:], duration=round(1000 * SECONDS / FRAMES),
                           loop=0, quality=72, method=6)
            say(out)


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "")
