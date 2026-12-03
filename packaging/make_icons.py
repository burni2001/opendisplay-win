"""Draw the OpenDisplay tray icons (assets/*.ico): the "multiple displays"
glyph of the Windows settings (a back monitor as an outline, a front monitor
with a gap around it) whose front screen colour shows the state. Pure Python
(zlib + struct), no image libraries.
  waiting.ico  grey front screen   - waiting for a device
  active.ico   blue front screen   - streaming (second screen)
  warning.ico  amber front screen  - mirroring / problem
  app.ico      the exe/app icon: glyph U+EBC6 on a white tile with the blue
               Windows 11 logo under the monitor frames"""
import math, struct, sys, zlib, os

SIZES = [16, 20, 24, 32, 40, 48, 64, 256]
OUTLINE = (232, 234, 237)
SCREENS = {"waiting": (154, 160, 166), "active": (47, 140, 255), "warning": (242, 165, 22)}

# Normalised geometry (0..1), measured from the glyph U+E212 of Segoe Fluent
# Icons: a monitor behind (outline, stand line at the bottom left) and a small
# screen in front at the bottom right with a home bar. Corner radius, and the
# gap cut out of the back monitor around the front one.
BACK = (0.06, 0.04, 0.85, 0.65)
FRONT = (0.40, 0.43, 0.98, 0.96)
STAND = (0.0, 0.69, 0.33, 0.75)        # capsule
BAR = (0.66, 0.75, 0.79, 0.81)         # capsule inside the front screen (big sizes only)
RADIUS = 0.08
GAP = 0.055

def rrect(px, py, x0, y0, x1, y1, r):
    """Inside test for a rounded rectangle."""
    if px < x0 or px > x1 or py < y0 or py > y1:
        return False
    cx = min(max(px, x0 + r), x1 - r)
    cy = min(max(py, y0 + r), y1 - r)
    return (px - cx) ** 2 + (py - cy) ** 2 <= r * r

def render(n, screen):
    ss = 4
    out = bytearray()
    o = max(1.4, n * 0.07)        # outline width in pixels
    r = RADIUS * n
    g = GAP * n
    bx0, by0, bx1, by1 = (v * n for v in BACK)
    fx0, fy0, fx1, fy1 = (v * n for v in FRONT)
    stand = tuple(v * n for v in STAND)
    bar = tuple(v * n for v in BAR)
    for y in range(n):
        out.append(0)  # PNG filter byte
        for x in range(n):
            acc = [0, 0, 0, 0]
            for j in range(ss):
                for i in range(ss):
                    px, py = x + (i + 0.5) / ss, y + (j + 0.5) / ss
                    if rrect(px, py, fx0, fy0, fx1, fy1, r):
                        if not rrect(px, py, fx0 + o, fy0 + o, fx1 - o, fy1 - o, max(r - o, 0)):
                            c = OUTLINE
                        elif n >= 32 and rrect(px, py, *bar, (bar[3] - bar[1]) / 2):
                            c = OUTLINE
                        else:
                            c = screen
                    elif rrect(px, py, *stand, (stand[3] - stand[1]) / 2):
                        c = OUTLINE
                    elif rrect(px, py, fx0 - g, fy0 - g, fx1 + g, fy1 + g, r + g):
                        continue  # the gap around the front monitor
                    elif rrect(px, py, bx0, by0, bx1, by1, r) and not rrect(
                        px, py, bx0 + o, by0 + o, bx1 - o, by1 - o, max(r - o, 0)
                    ):
                        c = OUTLINE
                    else:
                        continue
                    acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 255
            k = ss * ss
            a = acc[3] // k
            if a:
                cov = acc[3] / 255
                out += bytes([int(acc[0] / cov), int(acc[1] / cov), int(acc[2] / cov), a])
            else:
                out += b"\0\0\0\0"
    return bytes(out)

# App icon: glyph U+EBC6 of Segoe Fluent Icons in black on a white tile, with
# the blue Windows 11 logo under both monitor frames. Geometry in the 256 px
# units of app-icon.svg (keep the two in sync); the glyph is cut off by the tile.
TILE = (255, 255, 255)
INK = (17, 17, 17)
LOGO_BLUE = (0, 120, 212)
SW = 17.07                      # stroke width
HALF = SW / 2
R = 17.1                        # corner radius of the monitor frames (centre line)
FX0, FX1, FY0, FY1 = -20.0, 147.9, 67.55, 196.0     # front monitor centre line
BX, BY = 68.05, 24.8                                  # back monitor: left edge x, top edge y

def _seg(px, py, x0, y0, x1, y1, round_cap=False):
    """Distance to a straight segment; butt caps (inf beyond the ends) unless round_cap."""
    dx, dy = x1 - x0, y1 - y0
    t = ((px - x0) * dx + (py - y0) * dy) / (dx * dx + dy * dy)
    if not round_cap and not 0 <= t <= 1:
        return 1e9
    t = min(max(t, 0), 1)
    return math.hypot(px - (x0 + t * dx), py - (y0 + t * dy))

def _arc(px, py, cx, cy, sx, sy):
    """Distance to a quarter circle (radius R) in the quadrant given by the signs sx, sy."""
    if (px - cx) * sx < 0 or (py - cy) * sy < 0:
        return 1e9
    return abs(math.hypot(px - cx, py - cy) - R)

def _ink(px, py):
    d = min(
        # back monitor: left edge, corner, top edge (runs off the tile)
        _seg(px, py, BX, FY0, BX, BY + R), _arc(px, py, BX + R, BY + R, -1, -1), _seg(px, py, BX + R, BY, 300, BY),
        # back monitor: bottom edge, right of the front monitor
        _seg(px, py, 148, 167.3, 245.1, 167.3),
        # front monitor: top, corners, right, bottom (left side runs off the tile)
        _seg(px, py, FX0, FY0, FX1 - R, FY0), _arc(px, py, FX1 - R, FY0 + R, 1, -1),
        _seg(px, py, FX1, FY0 + R, FX1, FY1 - R), _arc(px, py, FX1 - R, FY1 - R, 1, 1),
        _seg(px, py, FX1 - R, FY1, FX0, FY1),
        # stand line, round caps
        _seg(px, py, -20, 227.35, 168.05, 227.35, True),
    )
    return d <= HALF

def _logo(px, py):
    if 48.8 <= px <= 113.3 and 43.6 <= py <= 108.1:           # top left (cut by the back monitor)
        return not (px < 76.6 and py < 59)
    if 121.4 <= px <= 185.6 and 43.6 <= py <= 108.1:          # top right
        return True
    if 48.8 <= px <= 113.3 and 116.2 <= py <= 180.6:          # bottom left
        return True
    if 121.4 <= px <= 185.6 and 116.2 <= py <= 158.8:         # bottom right, above the back monitor's edge
        return True
    return 121.4 <= px <= 148 and 158.8 <= py <= 180.6        # bottom right, inside the front monitor

def render_app(n):
    ss = 4
    out = bytearray()
    for y in range(n):
        out.append(0)
        for x in range(n):
            acc = [0, 0, 0, 0]
            for j in range(ss):
                for i in range(ss):
                    px, py = (x + (i + 0.5) / ss) / n * 256, (y + (j + 0.5) / ss) / n * 256
                    if not rrect(px, py, 7.68, 7.68, 248.32, 248.32, 51.98):
                        continue
                    c = INK if _ink(px, py) else LOGO_BLUE if _logo(px, py) else TILE
                    acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 255
            k = ss * ss
            a = acc[3] // k
            if a:
                cov = acc[3] / 255
                out += bytes([int(acc[0] / cov), int(acc[1] / cov), int(acc[2] / cov), a])
            else:
                out += b"\0\0\0\0"
    return bytes(out)

def png(n, rgba):
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(rgba, 9)) + chunk(b"IEND", b"")

def ico(images):
    head = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries, data = b"", b""
    for n, blob in images:
        entries += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(blob), offset + len(data))
        data += blob
    return head + entries + data

if __name__ == "__main__":
    outdir = sys.argv[1]
    os.makedirs(outdir, exist_ok=True)
    for name, screen in SCREENS.items():
        imgs = [(n, png(n, render(n, screen))) for n in SIZES]
        open(os.path.join(outdir, name + ".ico"), "wb").write(ico(imgs))
        if len(sys.argv) > 2:  # 32 px PNGs for the README's state table
            open(os.path.join(sys.argv[2], f"state-{name}.png"), "wb").write(imgs[3][1])
    open(os.path.join(outdir, "app.ico"), "wb").write(ico([(n, png(n, render_app(n))) for n in SIZES]))
    print("icons written to", outdir)
