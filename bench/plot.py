"""Draw the README benchmark chart from the hyperfine results bench.sh writes.

    uv run bench/plot.py bench/data/hyperfine.json

Writes assets/benchmark-light.svg and assets/benchmark-dark.svg.
"""

import argparse
import json
import math
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
THEMES = {
    "light": {
        "accent": "#257de0",
        "bar": "#c2c2c2",
        "ink": "#191919",
        "muted": "#666666",
        "grid": "#e7e7e7",
    },
    "dark": {
        "accent": "#338ced",
        "bar": "#474747",
        "ink": "#efefef",
        "muted": "#9c9c9c",
        "grid": "#303030",
    },
}
LABELS = {"ast": "ast.parse"}
FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif"
LABEL_W, BAR_H, GAP, WIDTH, AXIS_H, RIGHT_PAD = 130, 22, 12, 640, 26, 60


def nice_step(top):
    mag = 10 ** math.floor(math.log10(top))
    steps = [m * mag / 10 for m in (1, 2, 5, 10, 20)]
    # Tightest axis end with 3 to 7 ticks; on a tie, fewer ticks.
    return min(
        (s for s in steps if 3 <= math.ceil(top / s) <= 7),
        key=lambda s: (math.ceil(top / s) * s, -s),
    )


def fmt(seconds):
    return f"{seconds:.2f}s" if seconds < 10 else f"{seconds:.1f}s"


def svg(rows, theme):
    c = THEMES[theme]
    plot_w = WIDTH - LABEL_W - RIGHT_PAD
    top = max(s for _, s in rows)
    step = nice_step(top)
    axis_max = math.ceil(top / step) * step
    height = len(rows) * (BAR_H + GAP) + AXIS_H
    plot_h = len(rows) * (BAR_H + GAP)
    x = lambda s: LABEL_W + s / axis_max * plot_w
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {height}" width="{WIDTH}" height="{height}" font-family="{FONT}" font-size="13">'
    ]
    tick = 0.0
    while tick <= axis_max + 1e-9:
        tx = x(tick)
        out.append(
            f'<line x1="{tx:.1f}" y1="0" x2="{tx:.1f}" y2="{plot_h}" stroke="{c["grid"]}" stroke-width="1"/>'
        )
        out.append(
            f'<text x="{tx:.1f}" y="{plot_h + 18}" fill="{c["muted"]}" text-anchor="middle">{tick:g}s</text>'
        )
        tick += step
    for i, (name, seconds) in enumerate(rows):
        y = i * (BAR_H + GAP) + GAP / 2
        hero = name == "unheld"
        # At least 3px so the fastest bar stays visible next to a 100x slower one.
        w = max(x(seconds) - LABEL_W, 3)
        weight = ' font-weight="600"' if hero else ""
        out.append(
            f'<text x="{LABEL_W - 12}" y="{y + BAR_H / 2 + 4.5:.1f}" fill="{c["ink"]}" text-anchor="end"{weight}>{LABELS.get(name, name)}</text>'
        )
        out.append(
            f'<rect x="{LABEL_W}" y="{y:.1f}" width="{w:.1f}" height="{BAR_H}" rx="4" fill="{c["accent"] if hero else c["bar"]}"/>'
        )
        out.append(
            f'<text x="{LABEL_W + w + 8:.1f}" y="{y + BAR_H / 2 + 4.5:.1f}" fill="{c["ink"] if hero else c["muted"]}"{weight}>{fmt(seconds)}</text>'
        )
    out.append("</svg>")
    return "\n".join(out) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("results", type=Path, help="hyperfine --export-json output")
    ap.add_argument("--out", type=Path, default=ROOT / "assets")
    args = ap.parse_args()
    rows = sorted(
        (
            (r["name"], r["summary"]["time_wall_clock"]["median"])
            for r in json.loads(args.results.read_text())["results"]
        ),
        key=lambda r: r[1],
    )
    args.out.mkdir(exist_ok=True)
    for theme in THEMES:
        (args.out / f"benchmark-{theme}.svg").write_text(svg(rows, theme))
    for name, seconds in rows:
        print(f"{LABELS.get(name, name):20} {fmt(seconds)}")


if __name__ == "__main__":
    main()
