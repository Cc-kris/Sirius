#!/usr/bin/env python3
"""Regenerate Sirius app icons + macOS tray template from the 1024 master.

Why this exists
---------------
`assets/sirius-icon-1024.png` has **transparent corners** (a "legacy style"
rounded square, ~4.8% of the canvas transparent). On macOS 26 Tahoe the system
treats an icon whose corners are transparent as a legacy icon and draws it on
top of a white/grey platter — that platter is the white border users see in the
Dock and Finder.

macOS 26 wants **full-bleed, fully opaque** artwork: it applies its own
squircle mask. So this script

  1. fills the transparent margin with the nearest artwork colour (so the
     corner radius disappears and the plate reaches every edge),
  2. regenerates the whole `core/icons/` set from that opaque master,
  3. rebuilds the macOS menu-bar template from the same art with the glyph
     pushed out to ~90% of the canvas.

Point 3 matters because `tray-icon` 0.23 hard-codes the status-item image
height at 18pt (`_platform_impl/macos/mod.rs:295`); Tauri does not expose
`ns_status_item`, so the only way to make the menu-bar icon look bigger is to
make the glyph fill more of the source image. The old asset only covered 59%
of its height, i.e. it rendered as a ~10.7pt glyph.

Usage:  python3 scripts/gen-sirius-icons.py [--dry-run]
Requires: Pillow, iconutil (macOS). No Node/Rust needed.
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
MASTER = ROOT / "assets" / "sirius-icon-1024.png"
MASTER_OUT = ROOT / "assets" / "sirius-icon-1024-fullbleed.png"
ICONS = ROOT / "core" / "icons"

# Apple's icon grid for the *renderer*; irrelevant once we ship full-bleed,
# kept here only to document why we do not inset.
MAC_SIZES = [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2),
             (256, 1), (256, 2), (512, 1), (512, 2)]


def flatten_master(src: Path) -> Image.Image:
    """Fill transparent pixels with the nearest opaque colour -> opaque square."""
    im = Image.open(src).convert("RGBA")
    a = np.asarray(im).astype(np.float32)
    alpha = a[:, :, 3]
    if (alpha >= 250).all():
        return Image.fromarray(a.astype(np.uint8), "RGBA")

    cur = a[:, :, :3].copy()
    filled = alpha >= 250
    for _ in range(400):
        if filled.all():
            break
        acc = np.zeros_like(cur)
        cnt = np.zeros(filled.shape, np.float32)
        for dy, dx in ((1, 0), (-1, 0), (0, 1), (0, -1)):
            acc += (np.roll(np.roll(cur, dy, 0), dx, 1)
                    * np.roll(np.roll(filled, dy, 0), dx, 1)[..., None])
            cnt += np.roll(np.roll(filled, dy, 0), dx, 1)
        todo = (~filled) & (cnt > 0)
        cur[todo] = acc[todo] / cnt[todo][:, None]
        filled |= todo

    out = np.clip(np.dstack([cur, np.full(filled.shape, 255.0)]), 0, 255)
    return Image.fromarray(out.astype(np.uint8), "RGBA")


def tray_template(master: Image.Image, px: int = 72, coverage: float = 0.90) -> Image.Image:
    """Black + alpha silhouette of the glowing mark, sized to `coverage` of the canvas."""
    rgb = np.asarray(master).astype(np.float32)[:, :, :3] / 255.0
    lum = 0.299 * rgb[:, :, 0] + 0.587 * rgb[:, :, 1] + 0.114 * rgb[:, :, 2]
    al = np.clip((lum - 45 / 255.0) / ((200 - 45) / 255.0), 0, 1) ** 0.9
    al[lum < 60 / 255.0] = 0.0

    ys, xs = np.where(al > 0.35)
    sub = Image.fromarray((al[ys.min():ys.max() + 1, xs.min():xs.max() + 1] * 255)
                          .astype(np.uint8), "L")

    # pad to a square so the glyph keeps its aspect, then bloom at full res
    side = max(sub.size)
    canvas = Image.new("L", (side, side), 0)
    canvas.paste(sub, ((side - sub.size[0]) // 2, (side - sub.size[1]) // 2))
    blur = np.asarray(canvas.filter(ImageFilter.GaussianBlur(max(1.0, side * 0.004))),
                      dtype=np.float32) / 255.0
    core = np.asarray(canvas, dtype=np.float32) / 255.0
    bloomed = 1 - (1 - core) * (1 - 0.55 * blur)

    glyph = Image.fromarray((np.clip(bloomed, 0, 1) * 255).astype(np.uint8), "L")
    # scale so the glyph spans `coverage` of the output canvas, centred
    target = max(1, int(round(px * coverage)))
    glyph = glyph.resize((target, target), Image.LANCZOS)
    box = Image.new("L", (px, px), 0)
    box.paste(glyph, ((px - target) // 2, (px - target) // 2))

    out = Image.new("RGBA", (px, px), (0, 0, 0, 0))
    out.putalpha(box)  # pure black RGB + glyph alpha => AppKit template mask
    return out


def windows_tray(master: Image.Image, px: int = 32) -> Image.Image:
    """Colour logo with the old transparent margin kept, for the Windows tray.

    The Windows asset is deliberately *not* flattened: it sits on the taskbar
    with its own transparent surround and nobody there draws a platter, so the
    full-bleed master would just paint a hard dark square.
    """
    src = Image.open(MASTER).convert("RGBA")
    return src.resize((px, px), Image.LANCZOS)


def resized(master: Image.Image, size: int) -> Image.Image:
    return master.resize((size, size), Image.LANCZOS)


def build_icns(master: Image.Image, dst: Path) -> None:
    iset = dst.with_suffix(".iconset")
    shutil.rmtree(iset, ignore_errors=True)
    iset.mkdir(parents=True)
    for s, scale in MAC_SIZES:
        name = f"icon_{s}x{s}{'@2x' if scale == 2 else ''}.png"
        resized(master, s * scale).save(iset / name)
    subprocess.run(["iconutil", "-c", "icns", str(iset), "-o", str(dst)], check=True)
    shutil.rmtree(iset, ignore_errors=True)


def build_ico(master: Image.Image, dst: Path) -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    master.save(dst, format="ICO", sizes=[(s, s) for s in sizes])


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    master = flatten_master(MASTER)
    tray = tray_template(master)
    win_tray = windows_tray(master)

    if args.dry_run:
        master.save("/tmp/sirius-fullbleed-preview.png")
        tray.save("/tmp/sirius-tray-preview.png")
        print("dry run: /tmp/sirius-fullbleed-preview.png /tmp/sirius-tray-preview.png")
        return 0

    master.save(MASTER_OUT)
    resized(master, 512).save(ICONS / "icon.png")
    for s in (32, 64, 128, 256):
        name = "128x128@2x.png" if s == 256 else f"{s}x{s}.png"
        resized(master, s).save(ICONS / name)
    for s in (30, 44, 71, 89, 107, 142, 150, 284, 310):
        resized(master, s).save(ICONS / f"Square{s}x{s}Logo.png")
    resized(master, 50).save(ICONS / "StoreLogo.png")
    build_icns(master, ICONS / "icon.icns")
    build_ico(master, ICONS / "icon.ico")
    tray.save(ICONS / "tray-template.png")
    win_tray.save(ICONS / "tray-windows.png")
    print(f"master -> {MASTER_OUT}")
    print(f"icons  -> {ICONS} (icns/ico/png set + tray-template.png, tray-windows.png)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
