#!/usr/bin/env python3
"""Generate WhaleRein brand SVG and PNG assets from pure circular-arc geometry.

Uses only the Python standard library so anyone can reproduce or update the
complete brand asset kit without external design or build dependencies.

Construction summary (1024x1024 canvas, base module u = 34 px):
  - Main loop:       C0_out (R = 6.0u), C0_in (R = 3.5u)
  - Dorsal sweep:    C1_top (R = 6.5u), C1_bot (R = 7.0u), parallel -45 deg tangents
  - Ventral sweep:   C2_out (R = 9.5u), C2_in (R = 9.5u), equal-radius crescent
  - Tip fillets:     F1, F2 (R = 0.25u = 8.5 px), tangent to both fluke tips
  - Overpass cutout: concentric to C2_in / C2_out with gap = 28 px (2.73%)
"""

from __future__ import annotations

import math
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SVG_DIR = ROOT / "svg"
PNG_DIR = ROOT / "png"
COPYRIGHT_COMMENT = "<!-- Copyright (c) 2026 haodong32. All rights reserved. See assets/brand/LICENSE. -->"


def pt(cx: float, cy: float, r: float, deg: float) -> tuple[float, float]:
    rad = math.radians(deg)
    return (cx + r * math.cos(rad), cy + r * math.sin(rad))


def circle_intersections(
    c1: tuple[float, float], r1: float, c2: tuple[float, float], r2: float
) -> list[tuple[float, float]]:
    x1, y1 = c1
    x2, y2 = c2
    d = math.hypot(x2 - x1, y2 - y1)
    if d > r1 + r2 or d < abs(r1 - r2) or d < 1e-9:
        return []
    a = (r1 * r1 - r2 * r2 + d * d) / (2.0 * d)
    h = math.sqrt(max(0.0, r1 * r1 - a * a))
    xm = x1 + a * (x2 - x1) / d
    ym = y1 + a * (y2 - y1) / d
    rx = -(y2 - y1) * (h / d)
    ry = (x2 - x1) * (h / d)
    return [(xm + rx, ym + ry), (xm - rx, ym - ry)]


def ang_deg(c: tuple[float, float], p: tuple[float, float]) -> float:
    return math.degrees(math.atan2(p[1] - c[1], p[0] - c[0]))


def clamp01(t: float) -> float:
    return 0.0 if t < 0.0 else (1.0 if t > 1.0 else t)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def write_png(path: Path, width: int, height: int, rows: list[bytes], rgba: bool = False) -> None:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    color_type = 6 if rgba else 2
    raw = b"".join(b"\x00" + row for row in rows)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, color_type, 0, 0, 0)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")
    path.write_bytes(png)


def build_geometry() -> dict:
    u = 34.0
    rf = 0.25 * u  # 8.5 px tangent fillet radius at both fluke tips
    gap = 28.0
    rotate_deg = -10.0

    o0_out = (365.0, 565.0)
    r0_out = 6.0 * u
    o0_in = (o0_out[0] + 0.35 * u, o0_out[1] - 0.10 * u)
    r0_in = 3.5 * u

    ang_t1_out = -45.0
    t1_out = pt(o0_out[0], o0_out[1], r0_out, ang_t1_out)
    r1_top = 6.5 * u
    o1_top = pt(o0_out[0], o0_out[1], r0_out + r1_top, ang_t1_out)

    ang_t1_in = -45.0
    t1_in = pt(o0_in[0], o0_in[1], r0_in, ang_t1_in)
    r1_bot = 7.0 * u
    o1_bot = pt(o0_in[0], o0_in[1], r0_in + r1_bot, ang_t1_in)

    p_tip1 = max(circle_intersections(o1_top, r1_top, o1_bot, r1_bot), key=lambda p: p[0])

    ang_t2_out = 96.0
    t2_out = pt(o0_out[0], o0_out[1], r0_out, ang_t2_out)
    r2_out = 9.5 * u
    o2_out = pt(o0_out[0], o0_out[1], r2_out - r0_out, ang_t2_out + 180.0)

    ang_t2_in = 76.0
    t2_in = pt(o0_in[0], o0_in[1], r0_in, ang_t2_in)
    r2_in = 9.5 * u
    o2_in = pt(o0_in[0], o0_in[1], r2_in - r0_in, ang_t2_in + 180.0)

    p_tip2 = max(circle_intersections(o2_out, r2_out, o2_in, r2_in), key=lambda p: p[0])

    rg_left = r2_in - gap
    rg_right = r2_out + gap

    def pick(inters: list[tuple[float, float]], x0: float, x1: float, y0: float, y1: float) -> tuple[float, float]:
        cands = [p for p in inters if x0 <= p[0] <= x1 and y0 <= p[1] <= y1]
        if not cands:
            raise ValueError(f"No intersection candidate in [{x0},{x1}]x[{y0},{y1}]")
        return cands[0]

    cut_l_top = pick(circle_intersections(o1_top, r1_top, o2_in, rg_left), 480, 800, 320, 660)
    cut_l_bot = pick(circle_intersections(o1_bot, r1_bot, o2_in, rg_left), 480, 800, 320, 660)
    cut_r_top = pick(circle_intersections(o1_top, r1_top, o2_out, rg_right), 500, 840, 280, 660)
    cut_r_bot = pick(circle_intersections(o1_bot, r1_bot, o2_out, rg_right), 500, 840, 280, 660)

    # Exact compass-and-straightedge tangent fillet circles (R = 0.25u = 8.5 px) at both fluke tips
    f1 = min(
        circle_intersections(o1_top, r1_top + rf, o1_bot, r1_bot - rf),
        key=lambda p: math.hypot(p[0] - p_tip1[0], p[1] - p_tip1[1]),
    )
    tf1_top = pt(o1_top[0], o1_top[1], r1_top, ang_deg(o1_top, f1))
    tf1_bot = pt(o1_bot[0], o1_bot[1], r1_bot, ang_deg(o1_bot, f1))

    f2 = min(
        circle_intersections(o2_out, r2_out - rf, o2_in, r2_in + rf),
        key=lambda p: math.hypot(p[0] - p_tip2[0], p[1] - p_tip2[1]),
    )
    tf2_out = pt(o2_out[0], o2_out[1], r2_out, ang_deg(o2_out, f2))
    tf2_in = pt(o2_in[0], o2_in[1], r2_in, ang_deg(o2_in, f2))

    def sample_arc(
        c: tuple[float, float], r: float, p_a: tuple[float, float], p_b: tuple[float, float], sweep: int, n: int = 56
    ) -> list[tuple[float, float]]:
        a0 = ang_deg(c, p_a)
        a1 = ang_deg(c, p_b)
        if sweep == 1:
            span = (a1 - a0) % 360.0
            return [pt(c[0], c[1], r, a0 + span * i / n) for i in range(n + 1)]
        span = (a0 - a1) % 360.0
        return [pt(c[0], c[1], r, a0 - span * i / n) for i in range(n + 1)]

    def large_arc_flag(c: tuple[float, float], p_a: tuple[float, float], p_b: tuple[float, float], sweep: int) -> int:
        a0 = ang_deg(c, p_a)
        a1 = ang_deg(c, p_b)
        span = ((a1 - a0) % 360.0) if sweep == 1 else ((a0 - a1) % 360.0)
        return 1 if span > 180.0 else 0

    arcs_stub = [
        (tf1_top, cut_r_top, o1_top, r1_top, 1),
        (cut_r_top, cut_r_bot, o2_out, rg_right, 1),
        (cut_r_bot, tf1_bot, o1_bot, r1_bot, 0),
        (tf1_bot, tf1_top, f1, rf, 0),
    ]
    arcs_main = [
        (cut_l_top, t1_out, o1_top, r1_top, 1),
        (t1_out, t2_out, o0_out, r0_out, 0),
        (t2_out, tf2_out, o2_out, r2_out, 0),
        (tf2_out, tf2_in, f2, rf, 0),
        (tf2_in, t2_in, o2_in, r2_in, 1),
        (t2_in, t1_in, o0_in, r0_in, 1),
        (t1_in, cut_l_bot, o1_bot, r1_bot, 0),
        (cut_l_bot, cut_l_top, o2_in, rg_left, 0),
    ]

    rad_rot = math.radians(rotate_deg)
    cos_r, sin_r = math.cos(rad_rot), math.sin(rad_rot)

    def rot_only(x: float, y: float) -> tuple[float, float]:
        dx, dy = x - 512.0, y - 512.0
        return (512.0 + dx * cos_r - dy * sin_r, 512.0 + dx * sin_r + dy * cos_r)

    all_pts = []
    for arcs in (arcs_stub, arcs_main):
        for p_a, p_b, c, r, sw in arcs:
            all_pts.extend(rot_only(*p) for p in sample_arc(c, r, p_a, p_b, sw, n=36))

    xs = [p[0] for p in all_pts]
    ys = [p[1] for p in all_pts]
    tx = 512.0 - (min(xs) + max(xs)) / 2.0 + 18.0
    ty = 512.0 - (min(ys) + max(ys)) / 2.0 - 10.0

    def xf(p: tuple[float, float]) -> tuple[float, float]:
        rx, ry = rot_only(p[0], p[1])
        return (rx + tx, ry + ty)

    def arcs_to_svg_d(arcs: list) -> str:
        p0 = xf(arcs[0][0])
        cmds = [f"M {p0[0]:.2f} {p0[1]:.2f}"]
        for p_a, p_b, c, r, sw in arcs:
            la = large_arc_flag(c, p_a, p_b, sw)
            pb = xf(p_b)
            cmds.append(f"A {r:.2f} {r:.2f} 0 {la} {sw} {pb[0]:.2f} {pb[1]:.2f}")
        cmds.append("Z")
        return " ".join(cmds)

    def arcs_to_poly(arcs: list) -> list[tuple[float, float]]:
        poly: list[tuple[float, float]] = []
        for p_a, p_b, c, r, sw in arcs:
            pts = sample_arc(c, r, p_a, p_b, sw, n=64)
            poly.extend(xf(p) for p in pts[:-1])
        return poly

    return {
        "d_stub": arcs_to_svg_d(arcs_stub),
        "d_main": arcs_to_svg_d(arcs_main),
        "poly_stub": arcs_to_poly(arcs_stub),
        "poly_main": arcs_to_poly(arcs_main),
        "circles": [
            ("C0_out", xf(o0_out), r0_out),
            ("C0_in", xf(o0_in), r0_in),
            ("C1_top", xf(o1_top), r1_top),
            ("C1_bot", xf(o1_bot), r1_bot),
            ("C2_out", xf(o2_out), r2_out),
            ("C2_in", xf(o2_in), r2_in),
            ("G_left", xf(o2_in), rg_left),
            ("G_right", xf(o2_out), rg_right),
            ("F_tip1", xf(f1), rf),
            ("F_tip2", xf(f2), rf),
        ],
        "tangents": [
            (xf(o0_out), xf(o1_top)),
            (xf(o0_in), xf(o1_bot)),
            (xf(o2_out), xf(t2_out)),
            (xf(o2_in), xf(t2_in)),
        ],
        "key_pts": [
            xf(p)
            for p in (t1_out, t1_in, t2_out, t2_in, tf1_top, tf1_bot, tf2_out, tf2_in, cut_l_top, cut_l_bot, cut_r_top, cut_r_bot)
        ],
    }


def write_svgs(m: dict) -> None:
    SVG_DIR.mkdir(parents=True, exist_ok=True)
    d_stub, d_main = m["d_stub"], m["d_main"]

    # 1. Transparent marks (currentColor, brand #426DA8, dark #202020, light #FFFFFF)
    for name, fill in [
        ("whalerein-mark.svg", "currentColor"),
        ("whalerein-mark-brand.svg", "#426DA8"),
        ("whalerein-mark-dark.svg", "#202020"),
        ("whalerein-mark-light.svg", "#FFFFFF"),
    ]:
        svg = (
            f"{COPYRIGHT_COMMENT}\n"
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">\n'
            f'  <g fill="{fill}">\n'
            f'    <path d="{d_stub}"/>\n'
            f'    <path d="{d_main}"/>\n'
            "  </g>\n"
            "</svg>\n"
        )
        (SVG_DIR / name).write_text(svg, encoding="utf-8")

    # 2. Default full-bleed App Icon: dark mark on white.
    svg_light = f'''{COPYRIGHT_COMMENT}
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">
  <rect width="1024" height="1024" fill="#FFFFFF"/>
  <g fill="#202020">
    <path d="{d_stub}"/>
    <path d="{d_main}"/>
  </g>
</svg>
'''
    (SVG_DIR / "whalerein-icon.svg").write_text(svg_light, encoding="utf-8")

    # 3. Dark full-bleed App Icon: white mark on near-black.
    svg_dark = f'''{COPYRIGHT_COMMENT}
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">
  <rect width="1024" height="1024" fill="#101010"/>
  <g fill="#FFFFFF">
    <path d="{d_stub}"/>
    <path d="{d_main}"/>
  </g>
</svg>
'''
    (SVG_DIR / "whalerein-icon-dark.svg").write_text(svg_dark, encoding="utf-8")

    # 4. Rounded display variant: dark mark on white with a subtle border.
    svg_rounded = f'''{COPYRIGHT_COMMENT}
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">
  <rect x="8" y="8" width="1008" height="1008" rx="224" fill="#FFFFFF" stroke="#E5E5E5" stroke-width="12"/>
  <g fill="#202020">
    <path d="{d_stub}"/>
    <path d="{d_main}"/>
  </g>
</svg>
'''
    (SVG_DIR / "whalerein-icon-rounded.svg").write_text(svg_rounded, encoding="utf-8")

    # 5. Compass-and-straightedge construction blueprint SVG (aligned with Penpot dark tokens)
    circle_els, center_els = [], []
    for name, (cx, cy), r in m["circles"]:
        is_gap = name.startswith("G_")
        dash = ' stroke-dasharray="6 6"' if is_gap else ""
        op = "0.42" if is_gap else "0.45"
        col = "#9EC5FF" if is_gap else "#6982A3"
        circle_els.append(
            f'    <circle cx="{cx:.2f}" cy="{cy:.2f}" r="{r:.2f}" fill="none" stroke="{col}" stroke-width="1.5" stroke-opacity="{op}"{dash}/>'
        )
        if not is_gap:
            center_els.append(
                f'    <line x1="{cx-9:.2f}" y1="{cy:.2f}" x2="{cx+9:.2f}" y2="{cy:.2f}" stroke="#9EC5FF" stroke-width="1.5" stroke-opacity="0.85"/>'
            )
            center_els.append(
                f'    <line x1="{cx:.2f}" y1="{cy-9:.2f}" x2="{cx:.2f}" y2="{cy+9:.2f}" stroke="#9EC5FF" stroke-width="1.5" stroke-opacity="0.85"/>'
            )
            center_els.append(f'    <circle cx="{cx:.2f}" cy="{cy:.2f}" r="3" fill="#9EC5FF"/>')

    tan_els = [
        f'    <line x1="{x1:.2f}" y1="{y1:.2f}" x2="{x2:.2f}" y2="{y2:.2f}" stroke="#F2CC7B" stroke-width="1.3" stroke-opacity="0.62" stroke-dasharray="4 5"/>'
        for (x1, y1), (x2, y2) in m["tangents"]
    ]
    pt_els = [
        f'    <circle cx="{kx:.2f}" cy="{ky:.2f}" r="4.2" fill="#101010" stroke="#F2CC7B" stroke-width="1.8"/>'
        for kx, ky in m["key_pts"]
    ]
    svg_bp = f'''{COPYRIGHT_COMMENT}
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">
  <rect width="1024" height="1024" fill="#101010"/>
  <g stroke="#2A2A2A" stroke-width="1" stroke-opacity="0.85">
    <line x1="512" y1="0" x2="512" y2="1024"/>
    <line x1="0" y1="512" x2="1024" y2="512"/>
    <circle cx="512" cy="512" r="410" fill="none" stroke="#426DA8" stroke-opacity="0.55" stroke-dasharray="8 8"/>
  </g>
  <g>
{chr(10).join(circle_els)}
  </g>
  <g>
{chr(10).join(tan_els)}
  </g>
  <g>
{chr(10).join(center_els)}
  </g>
  <g fill="#426DA8" fill-opacity="0.24" stroke="#EEEEEE" stroke-width="3.2" stroke-linejoin="round">
    <path d="{d_stub}"/>
    <path d="{d_main}"/>
  </g>
  <g>
{chr(10).join(pt_els)}
  </g>
</svg>
'''
    (SVG_DIR / "whalerein-blueprint.svg").write_text(svg_bp, encoding="utf-8")

    # 6. Build-channel colorways: identical mark, channel-specific field and
    # mark colors (near-black/gold for dev, brand blue/white for preview).
    for channel, style in CHANNEL_STYLES.items():
        (SVG_DIR / f"whalerein-icon-{channel}.svg").write_text(
            channel_icon_svg(m, style), encoding="utf-8"
        )


def scanline_mask(polys: list[list[tuple[float, float]]], hi: int) -> list[list[int]]:
    hi_scale = 1024.0 / hi
    poly_edges = []
    for pts in polys:
        edges = []
        n = len(pts)
        for i in range(n):
            x0, y0 = pts[i]
            x1, y1 = pts[(i + 1) % n]
            if y0 != y1:
                if y0 > y1:
                    x0, y0, x1, y1 = x1, y1, x0, y0
                edges.append((x0, y0, x1, y1, (x1 - x0) / (y1 - y0)))
        poly_edges.append(edges)

    hi_mask = [[0] * hi for _ in range(hi)]
    for py in range(hi):
        sy = (py + 0.5) * hi_scale
        row_m = hi_mask[py]
        for edges in poly_edges:
            xs_hit = []
            for x0, y0, x1, y1, inv_m in edges:
                if y0 <= sy < y1:
                    xs_hit.append(x0 + (sy - y0) * inv_m)
            xs_hit.sort()
            for k in range(0, len(xs_hit) - 1, 2):
                ix0 = max(0, int(xs_hit[k] / hi_scale))
                ix1 = min(hi, int(math.ceil(xs_hit[k + 1] / hi_scale)))
                for ix in range(ix0, ix1):
                    row_m[ix] = 1
    return hi_mask


def downsample_mask(hi_mask: list[list[int]], out_size: int) -> list[list[float]]:
    in_size = len(hi_mask)
    out = [[0.0] * out_size for _ in range(out_size)]
    ratio = in_size / out_size
    for oy in range(out_size):
        y0 = int(oy * ratio)
        y1 = max(y0 + 1, int((oy + 1) * ratio))
        for ox in range(out_size):
            x0 = int(ox * ratio)
            x1 = max(x0 + 1, int((ox + 1) * ratio))
            acc = 0
            cnt = 0
            for y in range(y0, min(y1, in_size)):
                rm = hi_mask[y]
                for x in range(x0, min(x1, in_size)):
                    acc += rm[x]
                    cnt += 1
            out[oy][ox] = acc / cnt if cnt else 0.0
    return out


def render_icon_png(alpha_grid: list[list[float]], path: Path, dark_mode: bool) -> None:
    size = len(alpha_grid)
    bg = (16, 16, 16) if dark_mode else (255, 255, 255)
    fg = (255, 255, 255) if dark_mode else (32, 32, 32)
    rows = []
    for y in range(size):
        row = bytearray(size * 3)
        ar = alpha_grid[y]
        for x in range(size):
            a = ar[x]
            idx = x * 3
            row[idx] = int(lerp(bg[0], fg[0], a))
            row[idx + 1] = int(lerp(bg[1], fg[1], a))
            row[idx + 2] = int(lerp(bg[2], fg[2], a))
        rows.append(bytes(row))
    write_png(path, size, size, rows, rgba=False)


def render_mark_rgba_png(alpha_grid: list[list[float]], path: Path, rgb: tuple[int, int, int]) -> None:
    size = len(alpha_grid)
    r_c, g_c, b_c = rgb
    rows = []
    for y in range(size):
        row = bytearray(size * 4)
        ar = alpha_grid[y]
        for x in range(size):
            a = int(clamp01(ar[x]) * 255)
            idx = x * 4
            row[idx] = r_c
            row[idx + 1] = g_c
            row[idx + 2] = b_c
            row[idx + 3] = a
        rows.append(bytes(row))
    write_png(path, size, size, rows, rgba=True)


# ---------------------------------------------------------------------------
# Build-channel colorways. The product mark keeps its exact geometry; each
# channel only changes the field and mark colors, using the brand palette:
# product = white field / near-black mark, dev = near-black field / brand gold
# mark, preview = near-black field / lime mark. Same-shaped logo, three
# unmistakable colorways, no extra badges or glyphs that shrink into noise.
# ---------------------------------------------------------------------------

CHANNEL_STYLES = {
    "dev": {"background": "#101010", "mark": "#F2CC7B"},
    "preview": {"background": "#101010", "mark": "#C6E86B"},
}


def hex_rgb(value: str) -> tuple[int, int, int]:
    value = value.lstrip("#")
    return (int(value[0:2], 16), int(value[2:4], 16), int(value[4:6], 16))


def render_channel_icon_png(alpha_grid: list[list[float]], path: Path, style: dict) -> None:
    size = len(alpha_grid)
    bg = hex_rgb(style["background"])
    fg = hex_rgb(style["mark"])
    rows = []
    for y in range(size):
        row = bytearray(size * 3)
        ar = alpha_grid[y]
        for x in range(size):
            a = ar[x]
            idx = x * 3
            row[idx] = int(lerp(bg[0], fg[0], a))
            row[idx + 1] = int(lerp(bg[1], fg[1], a))
            row[idx + 2] = int(lerp(bg[2], fg[2], a))
        rows.append(bytes(row))
    write_png(path, size, size, rows, rgba=False)


def channel_icon_svg(m: dict, style: dict) -> str:
    return f'''{COPYRIGHT_COMMENT}
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">
  <rect width="1024" height="1024" fill="{style["background"]}"/>
  <g fill="{style["mark"]}">
    <path d="{m["d_stub"]}"/>
    <path d="{m["d_main"]}"/>
  </g>
</svg>
'''

def render_blueprint_png(m: dict, hi_mask: list[list[int]], path: Path, size: int = 1024) -> None:
    hi = len(hi_mask)
    scale = 1024.0 / size
    aa = 1.35 * scale
    polys = [m["poly_stub"], m["poly_main"]]
    poly_segs = []
    for pts in polys:
        n = len(pts)
        for i in range(n):
            poly_segs.append((pts[i][0], pts[i][1], pts[(i + 1) % n][0], pts[(i + 1) % n][1]))

    def dist_seg(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
        vx, vy = bx - ax, by - ay
        wx, wy = px - ax, py - ay
        l2 = vx * vx + vy * vy
        t = 0.0 if l2 <= 1e-9 else clamp01((wx * vx + wy * vy) / l2)
        return math.hypot(px - (ax + vx * t), py - (ay + vy * t))

    rows = []
    ratio = hi / size
    for y in range(size):
        row = bytearray(size * 3)
        sy = (y + 0.5) * scale
        hy = min(hi - 1, int((y + 0.5) * ratio))
        for x in range(size):
            sx = (x + 0.5) * scale
            hx = min(hi - 1, int((x + 0.5) * ratio))
            # Penpot ref.dark.canvas (#101010)
            r_c, g_c, b_c = 16.0, 16.0, 16.0

            if abs(sx - 512.0) < 0.9 * scale or abs(sy - 512.0) < 0.9 * scale:
                r_c, g_c, b_c = lerp(r_c, 52, 0.7), lerp(g_c, 52, 0.7), lerp(b_c, 52, 0.7)
            elif abs(sx % 64.0) < 0.7 * scale or abs(sy % 64.0) < 0.7 * scale:
                r_c, g_c, b_c = lerp(r_c, 34, 0.65), lerp(g_c, 34, 0.65), lerp(b_c, 34, 0.65)

            d_safe = abs(math.hypot(sx - 512.0, sy - 512.0) - 410.0)
            if d_safe < 1.3 * scale and ((math.atan2(sy - 512.0, sx - 512.0) * 410.0) % 18.0) < 9.0:
                a_s = clamp01(1.0 - d_safe / (1.3 * scale)) * 0.55
                r_c, g_c, b_c = lerp(r_c, 66, a_s), lerp(g_c, 109, a_s), lerp(b_c, 168, a_s)

            for name, (cx, cy), rad in m["circles"]:
                dc = abs(math.hypot(sx - cx, sy - cy) - rad)
                if dc < 1.6 * scale:
                    if name.startswith("G_"):
                        if ((math.atan2(sy - cy, sx - cx) * rad) % 14.0) > 7.0:
                            continue
                        a_c = clamp01(1.0 - dc / (1.4 * scale)) * 0.45
                        r_c, g_c, b_c = lerp(r_c, 158, a_c), lerp(g_c, 197, a_c), lerp(b_c, 255, a_c)
                    else:
                        a_c = clamp01(1.0 - dc / (1.5 * scale)) * 0.48
                        r_c, g_c, b_c = lerp(r_c, 105, a_c), lerp(g_c, 130, a_c), lerp(b_c, 163, a_c)

            for (x1, y1), (x2, y2) in m["tangents"]:
                dt = dist_seg(sx, sy, x1, y1, x2, y2)
                if dt < 1.4 * scale and (math.hypot(sx - x1, sy - y1) % 12.0) < 6.0:
                    a_t = clamp01(1.0 - dt / (1.4 * scale)) * 0.62
                    r_c, g_c, b_c = lerp(r_c, 242, a_t), lerp(g_c, 204, a_t), lerp(b_c, 123, a_t)

            if hi_mask[hy][hx]:
                # Penpot color.action.primary (#426DA8) translucent fill
                r_c, g_c, b_c = lerp(r_c, 66, 0.24), lerp(g_c, 109, 0.24), lerp(b_c, 168, 0.24)

            if 130 <= sx <= 900 and 160 <= sy <= 840:
                y_lo, y_hi = max(0, hy - 5), min(hi - 1, hy + 5)
                x_lo, x_hi = max(0, hx - 5), min(hi - 1, hx + 5)
                cv = hi_mask[hy][hx]
                if (
                    hi_mask[y_lo][hx] != cv
                    or hi_mask[y_hi][hx] != cv
                    or hi_mask[hy][x_lo] != cv
                    or hi_mask[hy][x_hi] != cv
                ):
                    d_edge = 1e9
                    for ax, ay, bx, by in poly_segs:
                        if abs(sx - ax) < 30 and abs(sy - ay) < 30:
                            d = dist_seg(sx, sy, ax, ay, bx, by)
                            if d < d_edge:
                                d_edge = d
                    a_e = clamp01((1.8 * scale - d_edge) / aa + 0.5)
                    if a_e > 0.0:
                        r_c, g_c, b_c = lerp(r_c, 238, a_e), lerp(g_c, 238, a_e), lerp(b_c, 238, a_e)

            for name, (cx, cy), _ in m["circles"]:
                if not name.startswith("G_") and abs(sx - cx) < 10.0 and abs(sy - cy) < 10.0:
                    if (
                        math.hypot(sx - cx, sy - cy) < 3.6
                        or (abs(sx - cx) < 1.3 and abs(sy - cy) < 9.5)
                        or (abs(sy - cy) < 1.3 and abs(sx - cx) < 9.5)
                    ):
                        r_c, g_c, b_c = 158.0, 197.0, 255.0

            for kx, ky in m["key_pts"]:
                dk = math.hypot(sx - kx, sy - ky)
                if dk < 5.5:
                    r_c, g_c, b_c = (16.0, 16.0, 16.0) if dk < 2.8 else (242.0, 204.0, 123.0)

            idx = x * 3
            row[idx] = int(clamp01(r_c / 255.0) * 255)
            row[idx + 1] = int(clamp01(g_c / 255.0) * 255)
            row[idx + 2] = int(clamp01(b_c / 255.0) * 255)
        rows.append(bytes(row))
    write_png(path, size, size, rows, rgba=False)


def main() -> None:
    m = build_geometry()
    write_svgs(m)

    PNG_DIR.mkdir(parents=True, exist_ok=True)
    hi_mask = scanline_mask([m["poly_stub"], m["poly_main"]], hi=2048)

    g_1024 = downsample_mask(hi_mask, 1024)
    g_512 = downsample_mask(hi_mask, 512)
    g_192 = downsample_mask(hi_mask, 192)

    render_icon_png(g_1024, PNG_DIR / "whalerein-icon-1024.png", dark_mode=False)
    render_icon_png(g_1024, PNG_DIR / "whalerein-icon-dark-1024.png", dark_mode=True)
    render_mark_rgba_png(g_1024, PNG_DIR / "whalerein-icon-tinted-1024.png", (255, 255, 255))
    render_icon_png(g_512, PNG_DIR / "whalerein-icon-512.png", dark_mode=False)
    render_icon_png(g_192, PNG_DIR / "whalerein-icon-192.png", dark_mode=False)
    render_mark_rgba_png(g_512, PNG_DIR / "whalerein-mark-dark-512.png", (32, 32, 32))
    render_mark_rgba_png(g_512, PNG_DIR / "whalerein-mark-light-512.png", (255, 255, 255))
    for channel, style in CHANNEL_STYLES.items():
        render_channel_icon_png(g_1024, PNG_DIR / f"whalerein-icon-{channel}-1024.png", style)
    render_blueprint_png(m, hi_mask, PNG_DIR / "whalerein-blueprint-1024.png", size=1024)
    print(f"Generated brand SVGs in {SVG_DIR} and PNGs in {PNG_DIR}")


if __name__ == "__main__":
    main()
