#!/usr/bin/env python3
"""Genera resources/AppIcon.icns y docs/icon.png: una «E» de tres barras con el punto
de «en directo», en blanco sobre un cuadrado redondeado con degradado cálido.

Requiere Pillow e `iconutil` (macOS).  Uso: ./scripts/make-icon.py [preview.png]
"""
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 1024
SS = 4  # supersampling para suavizar los bordes redondeados

TOP = (255, 122, 61)  # naranja
BOTTOM = (214, 36, 110)  # magenta
INK = (255, 255, 255, 255)

# Barras de la «E» (x0, y0, x1, y1) y punto en directo (cx, cy, radio), en la rejilla de 1024.
BARS = [(300, 290, 724, 386), (300, 464, 560, 560), (300, 638, 724, 734)]
DOT = (676, 512, 56)


def draw() -> Image.Image:
    s = SIZE * SS
    # Cuerpo: rejilla de iconos de macOS (cuadrado de 824 con 100 de margen).
    mask = Image.new("L", (s, s), 0)
    ImageDraw.Draw(mask).rounded_rectangle((100 * SS, 100 * SS, 924 * SS - 1, 924 * SS - 1), radius=185 * SS, fill=255)
    fade = Image.linear_gradient("L").resize((s, s))
    body = Image.composite(Image.new("RGB", (s, s), BOTTOM), Image.new("RGB", (s, s), TOP), fade)
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    img.paste(body, (0, 0), mask)
    d = ImageDraw.Draw(img)
    for x0, y0, x1, y1 in BARS:
        d.rounded_rectangle((x0 * SS, y0 * SS, x1 * SS - 1, y1 * SS - 1), radius=(y1 - y0) * SS // 2, fill=INK)
    cx, cy, r = DOT
    d.ellipse(((cx - r) * SS, (cy - r) * SS, (cx + r) * SS - 1, (cy + r) * SS - 1), fill=INK)
    return img.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    master = draw()
    if len(sys.argv) > 1:  # vista previa: ./scripts/make-icon.py preview.png
        master.save(sys.argv[1])
        return
    master.resize((256, 256), Image.LANCZOS).save(root / "docs" / "icon.png")
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "AppIcon.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                px = size * scale
                img = master if px == SIZE else master.resize((px, px), Image.LANCZOS)
                img.save(iconset / f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png")
        out = root / "resources" / "AppIcon.icns"
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(out)], check=True)
        print(f"Listo: {out}")


if __name__ == "__main__":
    main()
