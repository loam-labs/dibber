"""Generate Dibber's app icons from the master logo. Never edit the outputs by hand.

    python script/make-icons.py

Needs Pillow (pip install pillow). Reads crates/dibber-app/assets/icon/source.png
(the Loam Labs logo, transparent, any size) and writes next to it:

- icon.png      1024 px master, cropped to the artwork with a small margin
- dibber.ico    Windows, 16-256 px
- dibber.icns   macOS
- png/<n>.png   Linux hicolor sizes, 16-512 px
"""

from pathlib import Path

from PIL import Image

ICON_DIR = Path(__file__).resolve().parent.parent / "crates" / "dibber-app" / "assets" / "icon"
MARGIN = 0.04  # of the side, on each edge: enough air, still large in a taskbar
ICO_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
PNG_SIZES = [16, 24, 32, 48, 64, 128, 256, 512]


def master(src: Image.Image) -> Image.Image:
    """Crop to the visible artwork, center it on a square with a margin, 1024 px."""
    art = src.crop(src.getchannel("A").getbbox())
    side = round(max(art.size) / (1 - 2 * MARGIN))
    square = Image.new("RGBA", (side, side), (0, 0, 0, 0))
    square.paste(art, ((side - art.width) // 2, (side - art.height) // 2))
    return square.resize((1024, 1024), Image.LANCZOS)


def main() -> None:
    src = Image.open(ICON_DIR / "source.png").convert("RGBA")
    icon = master(src)
    icon.save(ICON_DIR / "icon.png", optimize=True)
    icon.save(ICON_DIR / "dibber.ico", sizes=[(n, n) for n in ICO_SIZES])
    icon.save(ICON_DIR / "dibber.icns")
    (ICON_DIR / "png").mkdir(exist_ok=True)
    for n in PNG_SIZES:
        icon.resize((n, n), Image.LANCZOS).save(ICON_DIR / "png" / f"{n}.png", optimize=True)
    print(f"wrote icons to {ICON_DIR}")


if __name__ == "__main__":
    main()
