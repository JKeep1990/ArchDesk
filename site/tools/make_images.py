#!/usr/bin/env python3
"""Build the landing page screenshots (site/assets/img/{ru,en}/*.webp) from app UI snapshots.

The snapshots come from:  ArchDesk.exe --ui-snapshot all dark <dir>   (150 % scale, per language).

Usage:
  python tools/make_images.py --ru <dir with *-dark-ru@150.png> --en <dir with *-dark-en@150.png>

Needs Pillow. After writing the images it checks that the width/height attributes in index.html
match each output and exits with 1 if they don't.
"""
from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

try:
    from PIL import Image
except ImportError:
    sys.exit("make_images: Pillow is required (pip install Pillow)")

SITE = Path(__file__).resolve().parent.parent
OUT = SITE / "assets" / "img"
HTML = SITE / "index.html"
WEBP = dict(quality=86, method=6)

# output name -> (snapshot name, crop box (left, top, right, bottom) in snapshot pixels, or None)
PLAN = {
    "main": ("main", None),
    "connect": ("main", (0, 72, 444, 620)),  # left column: your ID + temporary password
    "consent": ("consent", None),
    "session": ("session-chat", None),
    "files": ("files", None),
    "calls": ("call-four", None),
    "address-book": ("main-badges", (444, 600, 1364, 956)),  # address book with the key badges
    "unattended": ("settings-security", None),
}


def build(lang: str, src_dir: Path) -> dict[str, tuple[int, int]]:
    dst = OUT / lang
    dst.mkdir(parents=True, exist_ok=True)
    sizes = {}
    for out, (snap, box) in PLAN.items():
        src = src_dir / f"{snap}-dark-{lang}@150.png"
        if not src.is_file():
            sys.exit(f"make_images: missing snapshot {src}")
        with Image.open(src) as im:
            im = im.convert("RGB")
            if box:
                im = im.crop(box)
            path = dst / f"{out}.webp"
            im.save(path, "WEBP", **WEBP)
            sizes[out] = im.size
            print(f"{lang} {out:13} {im.size[0]}x{im.size[1]}  {path.stat().st_size:>7} B  <- {src.name}")
    return sizes


def check_html(sizes: dict[str, tuple[int, int]]) -> list[str]:
    html = HTML.read_text(encoding="utf-8")
    problems = []
    for tag in re.findall(r"<img\b[^>]*>", html, flags=re.S):
        m = re.search(r'data-src-ru="assets/img/ru/([\w-]+)\.webp"', tag)
        if not m or m.group(1) not in sizes:
            continue
        w = re.search(r'\bwidth="(\d+)"', tag)
        h = re.search(r'\bheight="(\d+)"', tag)
        want = sizes[m.group(1)]
        got = (int(w.group(1)), int(h.group(1))) if w and h else None
        if got != want:
            problems.append(f"index.html <img> {m.group(1)}: width/height {got} but image is {want}")
    return problems


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ru", required=True, type=Path, help="folder with *-dark-ru@150.png")
    ap.add_argument("--en", required=True, type=Path, help="folder with *-dark-en@150.png")
    args = ap.parse_args()

    ru = build("ru", args.ru)
    en = build("en", args.en)
    problems = [f"{k}: ru {ru[k]} != en {en[k]}" for k in PLAN if ru[k] != en[k]]
    problems += check_html(ru)
    if problems:
        print("make_images: problems:")
        for p in problems:
            print("  - " + p)
        return 1
    print("make_images: OK, index.html width/height match")
    return 0


if __name__ == "__main__":
    sys.exit(main())
