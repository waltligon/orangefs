#!/usr/bin/env python3
"""Generate the OrangeFS panel icons (icon.ico, multi-size).

An orange rounded square with the letters OFS drawn from simple shapes,
so the icon contains no third-party artwork or fonts.
Requires Pillow. Run from anywhere:  python3 make-icons.py
"""
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
S = 1024  # master canvas; smaller sizes are downsampled
ORANGE = (243, 112, 33, 255)
WHITE = (255, 255, 255, 255)
SIZES = [16, 24, 32, 48, 64, 128, 256]


def letters(d: ImageDraw.ImageDraw) -> None:
    t = 64                      # stroke
    top, bot = 372, 652         # cap height band
    h = bot - top
    # O: a rounded ring
    ox0, ox1 = 150, 410
    d.rounded_rectangle([ox0, top, ox1, bot], radius=110, fill=WHITE)
    d.rounded_rectangle([ox0 + t, top + t, ox1 - t, bot - t], radius=50, fill=ORANGE)
    # F: stem, top bar, middle bar
    fx = 452
    d.rectangle([fx, top, fx + t, bot], fill=WHITE)
    d.rectangle([fx, top, fx + 196, top + t], fill=WHITE)
    mid = top + h // 2 - t // 2
    d.rectangle([fx, mid, fx + 160, mid + t], fill=WHITE)
    # S: three bars joined by alternating side stems, with rounded corners
    sx0, sx1 = 682, 878
    r = 40
    d.rounded_rectangle([sx0, top, sx1, top + t], radius=r, fill=WHITE)
    d.rounded_rectangle([sx0, mid, sx1, mid + t], radius=r, fill=WHITE)
    d.rounded_rectangle([sx0, bot - t, sx1, bot], radius=r, fill=WHITE)
    d.rounded_rectangle([sx0, top, sx0 + t, mid + t], radius=r, fill=WHITE)
    d.rounded_rectangle([sx1 - t, mid, sx1, bot], radius=r, fill=WHITE)


def master() -> Image.Image:
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([32, 32, S - 32, S - 32], radius=200, fill=ORANGE)
    letters(d)
    return img


def main() -> None:
    m = master()
    imgs = [m.resize((n, n), Image.LANCZOS) for n in SIZES]
    imgs[-1].save(HERE / "icon.ico", format="ICO", sizes=[(n, n) for n in SIZES],
                  append_images=imgs[:-1])
    print("wrote", HERE / "icon.ico")


if __name__ == "__main__":
    main()
