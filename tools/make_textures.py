#!/usr/bin/env python3
"""Draw the Blue Dial theme's surface textures: brushed metal for the faceplate
and wood grain for the case. Both are see-through overlays laid over the
theme's own gradients, narrow because they are stretched sideways to fit.

    python3 tools/make_textures.py        (writes ui/textures/*.png)
"""
import math, random, struct, zlib

W, H = 256, 600


def png(path, rows):
    """rows: lists of (grey, alpha) pairs."""
    raw = b"".join(b"\0" + bytes(v for pixel in row for v in pixel) for row in rows)
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    with open(path, "wb") as out:
        out.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", len(rows[0]), len(rows), 8, 4, 0, 0, 0))
                  + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def pixel(v, light, dark, strength):
    """v from -1 (dark scratch) to 1 (bright scratch)."""
    v = max(-1.0, min(1.0, v))
    return (light if v > 0 else dark, round(abs(v) * strength * 255))


def brushed(seed=2270):
    rng = random.Random(seed)
    rows = []
    for _ in range(H):
        # Each row has its own shade, as each pass of the brush does...
        base = rng.gauss(0, 0.42)
        row = [base] * W
        # ...and a few scratches that start and stop along it.
        for _ in range(rng.randint(2, 5)):
            start, length, depth = rng.randrange(W), rng.randint(8, 120), rng.gauss(0, 0.5)
            for x in range(start, start + length):
                edge = min(x - start, start + length - 1 - x, 6) / 6
                row[x % W] += depth * edge
        rows.append([pixel(v, 255, 40, 0.20) for v in row])
    return rows


def wood(seed=2245):
    rng = random.Random(seed)
    # The grain's shade across the plank, smooth over a few pixels.
    noise = [rng.gauss(0, 1) for _ in range(H + 40)]
    grain = [(noise[i - 1] + 2 * noise[i] + noise[i + 1 if i + 1 < len(noise) else i]) / 4 * 1.3 for i in range(len(noise))]
    rows = []
    for y in range(H):
        row = []
        for x in range(W):
            # The lines wander gently along the length.
            at = y + 20 + 3.0 * math.sin(2 * math.pi * x / W + y / 70) + 1.5 * math.sin(4 * math.pi * x / W + y / 23)
            low = int(at)
            v = grain[low] + (grain[low + 1] - grain[low]) * (at - low)
            row.append(pixel(v, 190, 20, 0.30))
        rows.append(row)
    return rows


png("ui/textures/brushed-metal.png", brushed())
png("ui/textures/wood-grain.png", wood())
