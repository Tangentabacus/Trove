#!/usr/bin/env python3
"""Draws the icons that say how syncing goes. Run it after changing something here (needs Pillow).

  <state>.ico        Trove's icon with a sign in the corner, for next to the clock
  <state>-sign.ico   the sign alone, which goes over Trove's button in the taskbar
"""
from math import cos, radians, sin
from pathlib import Path
from PIL import Image, ImageDraw

SIZES = [16, 20, 24, 32, 40, 48, 64, 256]
HERE = Path(__file__).parent
FINE = 16  # drawn this much larger, then made smaller


def sign(state, n):
    """A round sign of n pixels, with a thin white edge so that it stands out on any background."""
    s = n * FINE
    i = Image.new("RGBA", (s, s))
    d = ImageDraw.Draw(i)
    at = lambda *p: [(x * s, y * s) for x, y in p]
    colour, ink = {
        "ok": ("#1f9d4d", "white"), "syncing": ("#1a73e8", "white"),
        "attention": ("#ffc21a", "#2b2100"), "paused": ("#6b7280", "white"),
    }[state]
    edge = max(0.04, 0.7 / n)
    d.ellipse(at((0, 0), (1, 1)), fill="white")
    d.ellipse(at((edge, edge), (1 - edge, 1 - edge)), fill=colour)
    thick = max(0.11, 1.25 / n)
    w = round(thick * s)
    if state == "ok":
        line = at((0.27, 0.53), (0.43, 0.69), (0.74, 0.35))
        d.line(line, fill=ink, width=w, joint="curve")
        for x, y in line:
            d.ellipse((x - w / 2, y - w / 2, x + w / 2, y + w / 2), fill=ink)
    elif state == "attention":
        d.rounded_rectangle(at((0.5 - thick * 0.6, 0.2), (0.5 + thick * 0.6, 0.6)), w * 0.4, fill=ink)
        d.ellipse(at((0.5 - thick * 0.65, 0.81 - thick * 1.3), (0.5 + thick * 0.65, 0.81)), fill=ink)
    elif state == "paused":
        for x in (0.38, 0.62):
            d.rectangle(at((x - thick * 0.55, 0.29), (x + thick * 0.55, 0.71)), fill=ink)
    else:
        # Two arrows that chase each other.
        r = 0.26
        for turn in (0, 180):
            d.arc(at((0.5 - r - thick / 2,) * 2, (0.5 + r + thick / 2,) * 2), turn + 200, turn + 318, fill=ink, width=w)
            a = radians(turn + 318)
            x, y = 0.5 + r * cos(a), 0.5 + r * sin(a)
            tip, side = 0.2, 0.17
            d.polygon(at((x - tip * sin(a), y + tip * cos(a)), (x + side * cos(a), y + side * sin(a)),
                         (x - side * cos(a), y - side * sin(a))), fill=ink)
    return i.resize((n, n), Image.LANCZOS)


def save(name, pictures):
    pictures[-1].save(HERE / f"{name}.ico", append_images=pictures[:-1], sizes=[p.size for p in pictures])


trove = Image.open(HERE / "trove.ico")
for state in ("ok", "syncing", "attention", "paused"):
    whole = []
    for n in SIZES:
        i = trove.ico.getimage((n, n)).convert("RGBA")
        if state == "paused":
            grey = i.convert("LA").convert("RGBA")
            grey.putalpha(i.getchannel("A"))
            i = grey
        # On a small icon the sign needs more of the room to be told apart.
        b = sign(state, round(n * (0.69 if n <= 24 else 0.6)))
        i.alpha_composite(b, (n - b.width, n - b.height))
        whole.append(i)
    save(state, whole)
    save(f"{state}-sign", [sign(state, n) for n in SIZES[:6]])
