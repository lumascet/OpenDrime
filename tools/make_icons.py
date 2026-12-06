"""Generate the Drime OD app + tray icons from Drime's own mark.

Takes the mark from the installed Drime desktop app (assets/icons/1024x1024.png), removes the
fourth (bottom-right) piece and redraws it as an outline: on Drime, not on this PC yet. The app
icon puts the mark on a dark tile; tray icons are mono with a state glyph in the fourth slot.

    python tools/make_icons.py [out_dir] [drime_icon_png]
"""
import os
import sys
from pathlib import Path
from PIL import Image, ImageDraw, ImageChops

OUT = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[1] / "crates" / "app" / "icons")
SRC = Path(sys.argv[2] if len(sys.argv) > 2 else os.path.expandvars(r"%LOCALAPPDATA%\Programs\Drime\resources\assets\icons\1024x1024.png"))
OUT.mkdir(parents=True, exist_ok=True)

S = 1024
GREEN = (88, 226, 110, 255)
INK = (11, 42, 35, 255)
BLUE = (90, 169, 255, 255)
AMBER = (245, 184, 61, 255)
RED = (255, 90, 110, 255)
GREY = (138, 147, 143, 255)

src = Image.open(SRC).convert("RGBA").resize((S, S), Image.LANCZOS)
alpha = src.getchannel("A")
# the fourth piece occupies the bottom-right quadrant (x, y >= ~535 of 1024)
Q0 = int(S * 0.525)
quad = Image.new("L", (S, S), 0)
ImageDraw.Draw(quad).rectangle([Q0, Q0, S, S], fill=255)
three = ImageChops.subtract(alpha, quad)          # first three pieces
fourth = ImageChops.multiply(alpha, quad)         # the fourth piece, solid
bbox = fourth.getbbox()                           # its extent


def outline_of(mask, width):
    """Mask of the border of `mask`, `width` px thick, drawn inside it."""
    from PIL import ImageFilter, ImageOps
    pad = width * 2 + 8  # the piece touches the canvas edge; erode on a padded copy
    big = ImageOps.expand(mask, border=pad, fill=0)
    eroded = big.filter(ImageFilter.MinFilter(width * 2 + 1)).crop((pad, pad, pad + mask.width, pad + mask.height))
    return ImageChops.subtract(mask, eroded)


def mark(color, slot="outline", slot_color=None):
    """The mark in one colour; `slot` decides what fills the fourth position."""
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    img.paste(Image.new("RGBA", (S, S), color), (0, 0), three)
    sc = slot_color or color
    x0, y0, x1, y1 = bbox
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2 + 20
    w = x1 - x0
    d = ImageDraw.Draw(img)
    if slot == "solid":
        img.paste(Image.new("RGBA", (S, S), sc), (0, 0), fourth)
    elif slot in ("outline", "arrow"):
        img.paste(Image.new("RGBA", (S, S), sc), (0, 0), outline_of(fourth, 26))
        if slot == "arrow":
            lw = 52
            d.line([cx, cy - w * 0.26, cx, cy + w * 0.18], fill=sc, width=lw)
            d.line([cx - w * 0.19, cy - 0.01 * w, cx, cy + w * 0.2, cx + w * 0.19, cy - 0.01 * w], fill=sc, width=lw, joint="curve")
    elif slot == "dashed":
        ring = outline_of(fourth, 30)
        dash = Image.new("L", (S, S), 0)
        dd = ImageDraw.Draw(dash)
        for i in range(0, S, 90):
            dd.rectangle([i, 0, i + 52, S], fill=255)
        img.paste(Image.new("RGBA", (S, S), sc), (0, 0), ImageChops.multiply(ring, dash))
    elif slot == "sync":
        r = w * 0.36
        d.arc([cx - r, cy - r, cx + r, cy + r], 200, 340, fill=sc, width=70)
        d.arc([cx - r, cy - r, cx + r, cy + r], 20, 160, fill=sc, width=70)
        d.polygon([(cx + r + 50, cy - 40), (cx + r - 50, cy - 40), (cx + r, cy + 40)], fill=sc)
        d.polygon([(cx - r - 50, cy + 40), (cx - r + 50, cy + 40), (cx - r, cy - 40)], fill=sc)
    elif slot == "pause":
        bw, bh = w * 0.2, w * 0.72
        for ox in (-0.2, 0.2):
            d.rounded_rectangle([cx + ox * w - bw / 2, cy - bh / 2, cx + ox * w + bw / 2, cy + bh / 2], radius=bw / 2, fill=sc)
    elif slot == "error":
        r = w * 0.48
        d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=sc)
        d.line([cx, cy - r * 0.55, cx, cy + r * 0.12], fill=(28, 31, 30, 255), width=78)
        d.ellipse([cx - 42, cy + r * 0.38 - 42, cx + 42, cy + r * 0.38 + 42], fill=(28, 31, 30, 255))
    return img


def app_icon():
    tile = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    m = Image.new("L", (S, S), 0)
    ImageDraw.Draw(m).rounded_rectangle([24, 24, S - 24, S - 24], radius=230, fill=255)
    tile.paste(Image.new("RGBA", (S, S), INK), (0, 0), m)
    mk = mark(GREEN, "arrow").resize((600, 600), Image.LANCZOS)
    tile.alpha_composite(mk, ((S - 600) // 2, (S - 600) // 2))
    return tile


icon = app_icon()
icon.resize((512, 512), Image.LANCZOS).save(OUT / "icon.png")
for s in (32, 128):
    icon.resize((s, s), Image.LANCZOS).save(OUT / f"{s}x{s}.png")
icon.resize((256, 256), Image.LANCZOS).save(OUT / "128x128@2x.png")
icon.save(OUT / "icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])

MONO = (238, 243, 241, 255)
trays = {
    "ok": mark(MONO, "solid"),
    "sync": mark(MONO, "sync", BLUE),
    "pause": mark(MONO, "pause", AMBER),
    "error": mark(MONO, "error", RED),
    "offline": mark(GREY, "dashed"),
}
for name, im in trays.items():
    im.resize((64, 64), Image.LANCZOS).save(OUT / f"tray-{name}.png")
# brand mark for the UI (green, outline slot) as a transparent PNG
mark(GREEN, "arrow").resize((256, 256), Image.LANCZOS).save(OUT.parent / "ui" / "mark.png")
print("icons written to", OUT)
