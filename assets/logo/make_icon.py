"""Builds app.ico (16-256 px), app-256.png and the Mac's app.icns from the terminal logo."""
import sys
from PIL import Image, ImageDraw
# One blue that shows on both a light taskbar and a dark desktop; no background.
LINE, CLEAR = (59, 130, 246, 255), (0, 0, 0, 0)
# size: (frame left, space above, space below, frame stroke, glyph stroke) in px, snapped for sharp small sizes
SPEC = {16: (1, 1, 2, 1, 1.5), 20: (2, 2, 3, 1, 1.7), 24: (2, 3, 3, 2, 2), 32: (3, 4, 4, 2, 2.4),
        40: (4, 5, 6, 3, 3), 48: (5, 7, 7, 3, 3.4), 64: (7, 9, 9, 4, 4.4), 128: (14, 18, 18, 8, 8.5),
        256: (28, 36, 36, 14, 15)}

def render(n):
    s = 2048 // n if n > 64 else 32
    im = Image.new("RGBA", (n * s, n * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    left, top, below, w, g = SPEC[n]
    def box(l, t, r, b, rad, fill):
        d.rounded_rectangle((l * s, t * s, r * s - 1, b * s - 1), rad * s, fill=fill)
    r = n * .07
    box(left, top, n - left, n - below, r, LINE)
    box(left + w, top + w, n - left - w, n - below - w, max(r - w, 0), CLEAR)
    # logo.svg coordinates mapped from its frame (13..243, 23..233) to this one
    X = lambda x: (left + (x - 13) * (n - 2 * left) / 230) * s
    Y = lambda y: (top + (y - 23) * (n - top - below) / 210) * s
    for line in ([(64, 92), (101, 128), (64, 164)], [(123, 177), (192, 177)]):
        p = [(X(x), Y(y)) for x, y in line]
        d.line(p, fill=LINE, width=round(g * s))
        for x, y in p:
            h = g * s / 2
            d.ellipse((x - h, y - h, x + h, y + h), fill=LINE)
    return im.resize((n, n), Image.Resampling.BOX)

ims = {n: render(n) for n in SPEC}
ims[256].save("app-256.png")
ims[256].save("app.ico", sizes=[(n, n) for n in SPEC], append_images=[ims[n] for n in SPEC if n != 256])
for n in (512, 1024):
    SPEC[n] = tuple(v * n // 256 for v in SPEC[256])
    ims[n] = render(n)
ims[1024].save("app.icns", append_images=[ims[n] for n in (32, 64, 128, 256, 512)])
if len(sys.argv) > 1:
    ico = Image.open("app.ico"); print(sorted(ico.info["sizes"]))
    p = Image.new("RGBA", (1100, 640), "#f3f3f3"); p.paste("#202020", (0, 320, 1100, 640))
    for y in (10, 330):
        x = 10
        for n in [n for n in SPEC if n <= 256]:
            i = ico.ico.getimage((n, n)).convert("RGBA")
            assert i.tobytes() == ims[n].tobytes(), n
            p.alpha_composite(i, (x, y)); x += n + 12
        x = 10
        for n in (16, 24, 32):
            i = ims[n].resize((n * 5, n * 5), 0); p.alpha_composite(i, (x, y + 140)); x += n * 5 + 12
    p.save(sys.argv[1])
