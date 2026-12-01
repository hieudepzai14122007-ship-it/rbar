# Draws rbar.ico (PNG frames) - a dark tile with the bar's rail and two islands, accent dot on the rail.
import io, struct
from PIL import Image, ImageDraw

S = 1024
def draw():
    im = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    d.rounded_rectangle((24, 24, S - 24, S - 24), radius=220, fill=(0x1c, 0x1c, 0x1c, 255), outline=(0x3a, 0x3a, 0x3a, 255), width=24)
    d.rounded_rectangle((120, 190, S - 120, 290), radius=50, fill=(0x4c, 0xc2, 0xff, 255))      # rail (accent)
    d.rounded_rectangle((120, 330, 470, 700), radius=130, fill=(0xe6, 0xe6, 0xe6, 255))         # left island
    d.rounded_rectangle((S - 470, 330, S - 120, 700), radius=130, fill=(0xe6, 0xe6, 0xe6, 255)) # right island
    d.rounded_rectangle((300, 790, 724, 880), radius=45, fill=(0x4c, 0xc2, 0xff, 255))          # workspace pill
    return im

sizes = [16, 24, 32, 48, 64, 256]
base = draw()
frames = []
for s in sizes:
    b = io.BytesIO(); base.resize((s, s), Image.LANCZOS).save(b, "PNG"); frames.append((s, b.getvalue()))
out = struct.pack("<HHH", 0, 1, len(frames)); off = 6 + 16 * len(frames)
for s, png in frames:
    out += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(png), off); off += len(png)
out += b"".join(p for _, p in frames)
open("rbar.ico", "wb").write(out)
base.resize((256, 256), Image.LANCZOS).save("rbar-preview.png")
