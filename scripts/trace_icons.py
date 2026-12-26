#!/usr/bin/env python3
"""Isolate the icons from the iPad PS Remote Play reference screenshots and
trace them into monochrome SVGs for the desktop app.

Usage:
    python3 scripts/trace_icons.py --screenshots /path/to/ipad-shots \
        --out crates/kairo-gpui/assets/icons

The reference screenshots are the six images the user captured (numbered
01..06 in the order shown: searching, choose console, last console, controller
help, stream 1, stream 2).

Tracing is done locally with Potrace (`pip install pillow numpy potracer`).
If `QUIVERAI_API_KEY` is set to a *production* key (`sk_live_...`) the script
can instead ask QuiverAI to vectorize each crop; sandbox/test keys
(`sk_test_...`) return a deterministic placeholder marked
`data-quiverai-sandbox="true"` and are rejected.

Dependencies: pillow, numpy, potracer (or vtracer) for the local path.
"""
import argparse
import base64
import json
import os
import sys
import urllib.request

try:
    import numpy as np
    import potrace
    from PIL import Image
except ImportError as e:  # pragma: no cover - documentation helper
    print(f"missing dependency: {e}. Install with: pip install pillow numpy potracer", file=sys.stderr)
    sys.exit(1)

# (asset name, screenshot number, crop box in the 1568x1090 screenshot,
#  background luminance, foreground luminance, trace size, potrace turdsize)
ICONS = [
    ("gamepad-outline", 3, (735, 470, 835, 570), 10, 235, 512, 4),
    ("gamepad-top", 3, (1432, 58, 1475, 92), 10, 180, 256, 3),
    ("gear-outline", 3, (1505, 55, 1546, 96), 10, 180, 256, 2),
    ("console-ps5", 2, (660, 548, 712, 610), 42, 245, 512, 3),
    ("console-ps4", 2, (853, 558, 914, 600), 42, 245, 512, 3),
    ("chevron-left", 2, (12, 55, 40, 97), 10, 235, 256, 2),
    ("tablet", 1, (653, 551, 694, 604), 10, 235, 256, 2),
    ("remote-play-left", 5, (616, 995, 664, 1048), 0, 180, 512, 2),
    ("remote-play-right", 5, (906, 995, 954, 1048), 0, 180, 512, 2),
    ("mic-mute", 5, (1416, 998, 1464, 1048), 0, 170, 256, 2),
    ("close", 5, (1506, 998, 1550, 1048), 0, 180, 256, 2),
    ("ps-badge", 5, (760, 998, 810, 1048), 0, 180, 512, 2),
]


def isolate_mask(img, box, bg, fg, target):
    """Return a square grayscale mask (white = icon) scaled to `target`."""
    crop = img.crop(box).convert("L")
    w, h = crop.size
    px = crop.load()
    mask = Image.new("L", (w, h), 0)
    out = mask.load()
    for y in range(h):
        for x in range(w):
            a = (px[x, y] - bg) / float(fg - bg)
            out[x, y] = int(max(0.0, min(1.0, a)) * 255)
    bbox = mask.getbbox()
    if bbox:
        m = 4
        mask = mask.crop((max(0, bbox[0] - m), max(0, bbox[1] - m), min(w, bbox[2] + m), min(h, bbox[3] + m)))
    w, h = mask.size
    scale = target / max(w, h)
    nw, nh = max(1, int(w * scale)), max(1, int(h * scale))
    mask = mask.resize((nw, nh), Image.LANCZOS)
    canvas = Image.new("L", (target, target), 0)
    canvas.paste(mask, ((target - nw) // 2, (target - nh) // 2))
    return canvas


def ps_glyph_mask(img, box, target=512):
    """Extract the dark PS glyph from the light badge circle."""
    crop = img.crop(box).convert("L")
    w, h = crop.size
    px = crop.load()
    out_img = Image.new("L", (w, h), 0)
    out = out_img.load()
    cx, cy = (w - 1) / 2.0, (h - 1) / 2.0
    r = min(w, h) * 0.24
    for y in range(h):
        for x in range(w):
            if (x - cx) ** 2 + (y - cy) ** 2 <= r * r:
                a = (150 - px[x, y]) / 140.0
                out[x, y] = int(max(0.0, min(1.0, a)) * 255)
    bbox = out_img.getbbox()
    if bbox:
        out_img = out_img.crop(bbox)
    w, h = out_img.size
    scale = target / max(w, h)
    out_img = out_img.resize((int(w * scale), int(h * scale)), Image.LANCZOS)
    canvas = Image.new("L", (target, target), 0)
    canvas.paste(out_img, ((target - out_img.size[0]) // 2, (target - out_img.size[1]) // 2))
    return canvas


def trace_mask(mask, size, turdsize):
    arr = np.array(mask.resize((size, size), Image.LANCZOS)) > 128
    bm = potrace.Bitmap(~arr)  # potracer inverts internally
    path = bm.trace(turdsize=turdsize, alphamax=1.0, opticurve=True, opttolerance=0.2)
    parts = []
    for curve in path:
        s = curve.start_point
        parts.append(f"M{s.x:.2f} {s.y:.2f}")
        for seg in curve:
            if seg.is_corner:
                c, e = seg.c, seg.end_point
                parts.append(f"L{c.x:.2f} {c.y:.2f}L{e.x:.2f} {e.y:.2f}")
            else:
                c1, c2, e = seg.c1, seg.c2, seg.end_point
                parts.append(f"C{c1.x:.2f} {c1.y:.2f} {c2.x:.2f} {c2.y:.2f} {e.x:.2f} {e.y:.2f}")
        parts.append("Z")
    return "".join(parts)


def wrap_svg(d, size, extra=""):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="1em" height="1em" viewBox="0 0 {size} {size}"{extra}>'
        f'<path fill="currentColor" fill-rule="evenodd" d="{d}"/></svg>\n'
    )


def quiver_vectorize(png_path, key):
    """Ask QuiverAI to vectorize an image. Rejects sandbox/test output."""
    if not key.startswith("sk_live_"):
        raise RuntimeError("QuiverAI test/sandbox keys do not run inference; use a production key or local Potrace")
    data = base64.b64encode(open(png_path, "rb").read()).decode()
    body = json.dumps({"image": {"base64": data}, "model": "arrow-2.5", "stream": False}).encode()
    req = urllib.request.Request(
        "https://api.quiver.ai/v1/svgs/vectorizations",
        data=body,
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=120) as r:
        env = r.headers.get("x-quiverai-environment", "")
        payload = json.loads(r.read())
    svg = payload["data"][0]["svg"]
    if env == "test" or "data-quiverai-sandbox" in svg:
        raise RuntimeError("QuiverAI returned a sandbox placeholder")
    return svg


def trace_controller_illustration(img, out_dir):
    """Two-tone trace of the DualSense illustration (dim lines + white callouts)."""
    crop = img.crop((672, 224, 898, 380)).convert("L")
    w, h = crop.size
    scale = 768 / max(w, h)
    crop = crop.resize((int(w * scale), int(h * scale)), Image.LANCZOS)
    a = np.array(crop)

    def trace_bool(mask):
        bm = potrace.Bitmap(~mask)
        path = bm.trace(turdsize=2, alphamax=1.0, opticurve=True, opttolerance=0.25)
        parts = []
        for curve in path:
            s = curve.start_point
            parts.append(f"M{s.x:.2f} {s.y:.2f}")
            for seg in curve:
                if seg.is_corner:
                    c, e = seg.c, seg.end_point
                    parts.append(f"L{c.x:.2f} {c.y:.2f}L{e.x:.2f} {e.y:.2f}")
                else:
                    c1, c2, e = seg.c1, seg.c2, seg.end_point
                    parts.append(f"C{c1.x:.2f} {c1.y:.2f} {c2.x:.2f} {c2.y:.2f} {e.x:.2f} {e.y:.2f}")
            parts.append("Z")
        return "".join(parts)

    dim = trace_bool(a > 42)
    bright = trace_bool(a > 165)
    ys, xs = np.where(a > 42)
    x0, y0, x1, y1 = int(xs.min()) - 12, int(ys.min()) - 12, int(xs.max()) + 13, int(ys.max()) + 13
    svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="1em" height="1em" viewBox="{x0} {y0} {x1 - x0} {y1 - y0}">'
        f'<path fill="currentColor" fill-opacity="0.32" fill-rule="evenodd" d="{dim}"/>'
        f'<path fill="currentColor" fill-opacity="0.95" fill-rule="evenodd" d="{bright}"/></svg>\n'
    )
    with open(os.path.join(out_dir, "controller-illustration.svg"), "w") as f:
        f.write(svg)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--screenshots", required=True, help="directory containing 01.jpg .. 06.jpg")
    ap.add_argument("--out", default="crates/kairo-gpui/assets/icons")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    shots = {i: Image.open(os.path.join(args.screenshots, f"{i:02d}.jpg")) for i in range(1, 7)}
    quiver_key = os.environ.get("QUIVERAI_API_KEY", "")

    for name, shot, box, bg, fg, size, turd in ICONS:
        mask = isolate_mask(shots[shot], box, bg, fg, size)
        if quiver_key:
            tmp = f"/tmp/{name}.png"
            mask.convert("RGB").save(tmp)
            try:
                svg = quiver_vectorize(tmp, quiver_key)
                open(os.path.join(args.out, f"{name}.svg"), "w").write(svg)
                print(f"{name}: traced via QuiverAI")
                continue
            except Exception as e:
                print(f"{name}: QuiverAI unavailable ({e}); using local Potrace")
        d = trace_mask(mask, size, turd)
        open(os.path.join(args.out, f"{name}.svg"), "w").write(wrap_svg(d, size))
        print(f"{name}: traced locally ({len(d)} bytes of path data)")

    # PS glyph extracted from the badge (dark glyph on the light circle).
    glyph = ps_glyph_mask(shots[5], (760, 998, 810, 1048))
    open(os.path.join(args.out, "ps-logo.svg"), "w").write(wrap_svg(trace_mask(glyph, 512, 2), 512))
    print("ps-logo: traced locally")
    trace_controller_illustration(shots[4], args.out)
    print("controller-illustration: two-tone local trace")


if __name__ == "__main__":
    main()
