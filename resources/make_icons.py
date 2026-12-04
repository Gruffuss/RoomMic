"""Draws the app mark (five rounded bars on a rounded tile) as the three tray icons.
Run from the repo root: python resources/make_icons.py (needs Pillow)."""
from PIL import Image, ImageDraw

SIZES = [16, 20, 24, 32, 40, 48, 64, 256]
TILES = {"app.ico": "#0F7B6C", "idle.ico": "#7C8592", "echo-off.ico": "#C2410C"}
BARS = [(4, 4), (8, 10), (12, 16), (16, 10), (20, 4)]  # x, height on a 24-unit grid


def draw(size, color):
    s = 8  # supersampling for the tile's round corners
    n = size * s
    tile = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    ImageDraw.Draw(tile).rounded_rectangle([0, 0, n - 1, n - 1], radius=n * 0.25, fill=color)
    im = tile.resize((size, size), Image.LANCZOS)
    if size >= 48:
        # Large: smooth rounded bars, supersampled.
        big = Image.new("RGBA", (n, n), (0, 0, 0, 0))
        d = ImageDraw.Draw(big)
        u, off = n / 24 * 0.8, n * 0.1
        w = u * 2.4
        for x, h in BARS:
            cx, top, bot = off + x * u, off + (12 - h / 2) * u, off + (12 + h / 2) * u
            d.rounded_rectangle([cx - w / 2, top - w / 2, cx + w / 2, bot + w / 2], radius=w / 2, fill="white")
        im.alpha_composite(big.resize((size, size), Image.LANCZOS))
        return im
    # Small: bars snapped to whole pixels so they stay apart at 16 px.
    bw = max(1, round(size / 16))
    span = 9 * bw  # five bars, four gaps of the same width
    x0 = (size - span) // 2
    tall = size - 2 * max(3, round(size * 0.22))
    d = ImageDraw.Draw(im)
    for i, (_, h) in enumerate(BARS):
        bh = max(bw, round(tall * h / 16 / bw) * bw) if size > 16 else {4: 2, 10: 6, 16: 10}[h]
        top = (size - bh) // 2
        x = x0 + i * 2 * bw
        d.rectangle([x, top, x + bw - 1, top + bh - 1], fill="white")
    return im


for name, color in TILES.items():
    big = draw(256, color)
    big.save(f"resources/{name}", sizes=[(n, n) for n in SIZES], append_images=[draw(n, color) for n in SIZES])
