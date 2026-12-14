"""Draws the DriveDoctor icon: a chunky early-2000s USB thumb drive (blue plastic body,
cream label, keyring hole, activity LED, silver USB-A plug). Pixel art on a 16x16 and a
32x32 grid, scaled up nearest-neighbour for the larger sizes so it stays crisp and retro.

    python resources/make_icon.py      -> resources/drivedoctor.ico (+ preview png)
"""
import io, os, struct
from PIL import Image

K = (27, 31, 42, 255)      # outline
B = (63, 111, 181, 255)    # body
b = (120, 160, 226, 255)   # body highlight
d = (38, 70, 128, 255)     # body shadow
S = (201, 204, 210, 255)   # plug metal
W = (240, 242, 246, 255)   # metal highlight
s = (135, 140, 150, 255)   # metal shade
L = (242, 230, 196, 255)   # label
l = (160, 148, 112, 255)   # label lines
R = (200, 75, 58, 255)     # label stripe
G = (90, 220, 110, 255)    # LED
T = (0, 0, 0, 0)

def grid(n):
    return [[T] * n for _ in range(n)]

def rect(g, x0, y0, x1, y1, c):
    for y in range(y0, y1 + 1):
        for x in range(x0, x1 + 1):
            g[y][x] = c

def box(g, x0, y0, x1, y1, fill, round_corners=True):
    rect(g, x0, y0, x1, y1, K)
    rect(g, x0 + 1, y0 + 1, x1 - 1, y1 - 1, fill)
    if round_corners:
        for x, y in ((x0, y0), (x1, y0), (x0, y1), (x1, y1)):
            g[y][x] = T

def icon32():
    g = grid(32)
    # plug (drawn first so the body overlaps its left edge)
    box(g, 21, 11, 30, 20, S, round_corners=False)
    rect(g, 22, 12, 29, 12, W)
    rect(g, 22, 19, 29, 19, s)
    rect(g, 24, 14, 25, 16, K)
    rect(g, 27, 14, 28, 16, K)
    # body
    box(g, 1, 8, 22, 23, B)
    rect(g, 2, 9, 21, 9, b)
    rect(g, 2, 9, 2, 21, b)
    rect(g, 2, 22, 21, 22, d)
    rect(g, 21, 10, 21, 22, d)
    # keyring hole
    rect(g, 4, 14, 6, 17, K)
    rect(g, 5, 15, 5, 16, T)
    # label
    box(g, 8, 11, 19, 20, L, round_corners=False)
    rect(g, 9, 12, 18, 13, R)
    rect(g, 10, 15, 17, 15, l)
    rect(g, 10, 17, 15, 17, l)
    # activity LED
    rect(g, 19, 21, 20, 21, G)
    return g

def icon16():
    g = grid(16)
    box(g, 10, 5, 15, 10, S, round_corners=False)
    rect(g, 11, 6, 14, 6, W)
    rect(g, 11, 9, 14, 9, s)
    g[7][12] = K
    g[7][14] = K
    box(g, 0, 3, 11, 12, B)
    rect(g, 1, 4, 10, 4, b)
    rect(g, 1, 11, 10, 11, d)
    g[7][2] = K
    g[8][2] = K
    box(g, 4, 5, 9, 10, L, round_corners=False)
    rect(g, 5, 6, 8, 6, R)
    rect(g, 5, 8, 8, 8, l)
    g[11][10] = G
    return g

def to_image(g):
    n = len(g)
    im = Image.new("RGBA", (n, n))
    im.putdata([px for row in g for px in row])
    return im

def main():
    here = os.path.dirname(os.path.abspath(__file__))
    small, big = to_image(icon16()), to_image(icon32())
    frames = [small, big,
              small.resize((48, 48), Image.NEAREST),
              big.resize((64, 64), Image.NEAREST),
              big.resize((128, 128), Image.NEAREST),
              big.resize((256, 256), Image.NEAREST)]
    blobs = []
    for im in frames:
        buf = io.BytesIO()
        im.save(buf, format="PNG", optimize=True)
        blobs.append(buf.getvalue())
    out = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    for im, data in zip(frames, blobs):
        w = im.width % 256
        out += struct.pack("<BBBBHHII", w, w, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    out += b"".join(blobs)
    with open(os.path.join(here, "drivedoctor.ico"), "wb") as f:
        f.write(out)
    frames[-1].save(os.path.join(here, "icon-preview.png"))

if __name__ == "__main__":
    main()
