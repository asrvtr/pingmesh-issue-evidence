#!/usr/bin/env python3
"""Generates crates/controller/src/worldmap.path, the land outline of the Map view.

    npm pack world-atlas@2.0.2 && tar xzf world-atlas-2.0.2.tgz        # Natural Earth, public domain
    python3 tools/gen_worldmap.py package/land-50m.json > crates/controller/src/worldmap.path

The output is one SVG path `d` string in the Map's 1000 x 500 view box, using exactly the projection of
`project()` in crates/controller/src/map_html.rs (equirectangular, longitude -170..190, latitude 72..-50).
Keep the constants below in step with it. Python 3.9+, standard library only.

Land is clipped to that frame; the part of the world west of -170 (the Aleutians, Chukotka) is
drawn again at the right-hand edge, as the dots are. Rings smaller than MIN_SIZE view-box units
are dropped and the rest simplified (Ramer-Douglas-Peucker, EPSILON), to keep the page small.
"""

import json
import sys

W, H = 1000.0, 500.0
LON_MIN, LON_MAX = -170.0, 190.0
LAT_MAX, LAT_MIN = 72.0, -50.0
EPSILON = 0.4  # view-box units; under half a pixel at the default page width
MIN_SIZE = 1.0  # drop rings smaller than this in both directions
PAD = 1.5  # degrees: land is clipped this far outside the frame, so no clip edge is ever visible


def decode_arcs(topo):
    sx, sy = topo["transform"]["scale"]
    tx, ty = topo["transform"]["translate"]
    arcs = []
    for arc in topo["arcs"]:
        x = y = 0
        pts = []
        for dx, dy in arc:
            x += dx
            y += dy
            pts.append((x * sx + tx, y * sy + ty))
        arcs.append(pts)
    return arcs


def ring_points(ring, arcs):
    pts = []
    for i in ring:
        a = arcs[i] if i >= 0 else arcs[~i][::-1]
        pts.extend(a if not pts else a[1:])
    return pts


def polygons(topo, arcs):
    """Yields every ring (outer rings and holes) of the land object, as (lon, lat) lists."""
    def geoms(g):
        if g["type"] == "GeometryCollection":
            for h in g["geometries"]:
                yield from geoms(h)
        else:
            yield g

    for g in geoms(next(iter(topo["objects"].values()))):
        polys = g["arcs"] if g["type"] == "MultiPolygon" else [g["arcs"]]
        for poly in polys:
            for ring in poly:
                yield ring_points(ring, arcs)


def unwrap(ring):
    """Makes longitudes continuous: a ring that crosses the antimeridian jumps from 180 to -180
    in the data (Eurasia, at Chukotka), which would otherwise be drawn as an edge across the whole
    map. After this such a ring runs on past 180, to about 190."""
    out, offset = [ring[0]], 0.0
    for prev, cur in zip(ring, ring[1:]):
        if cur[0] - prev[0] > 180:
            offset -= 360.0
        elif cur[0] - prev[0] < -180:
            offset += 360.0
        out.append((cur[0] + offset, cur[1]))
    return out


def clip(poly, inside, cross):
    """One Sutherland-Hodgman step: keep the part of `poly` for which inside(p) holds."""
    out = []
    for i, cur in enumerate(poly):
        prev = poly[i - 1]
        if inside(cur):
            if not inside(prev):
                out.append(cross(prev, cur))
            out.append(cur)
        elif inside(prev):
            out.append(cross(prev, cur))
    return out


def clip_rect(poly):
    def at_x(x):
        return lambda a, b: (x, a[1] + (b[1] - a[1]) * (x - a[0]) / (b[0] - a[0]))

    def at_y(y):
        return lambda a, b: (a[0] + (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]), y)

    for inside, cross in (
        (lambda p: p[0] >= LON_MIN - PAD, at_x(LON_MIN - PAD)),
        (lambda p: p[0] <= LON_MAX + PAD, at_x(LON_MAX + PAD)),
        (lambda p: p[1] <= LAT_MAX + PAD, at_y(LAT_MAX + PAD)),
        (lambda p: p[1] >= LAT_MIN - PAD, at_y(LAT_MIN - PAD)),
    ):
        if not poly:
            return []
        poly = clip(poly, inside, cross)
    return poly


def project(p):
    return ((p[0] - LON_MIN) / (LON_MAX - LON_MIN) * W, (LAT_MAX - p[1]) / (LAT_MAX - LAT_MIN) * H)


def rdp(pts, eps):
    if len(pts) < 3:
        return pts
    (x1, y1), (x2, y2) = pts[0], pts[-1]
    dx, dy = x2 - x1, y2 - y1
    norm = (dx * dx + dy * dy) ** 0.5
    best, idx = -1.0, 0
    for i in range(1, len(pts) - 1):
        px, py = pts[i]
        d = abs(dy * (px - x1) - dx * (py - y1)) / norm if norm else ((px - x1) ** 2 + (py - y1) ** 2) ** 0.5
        if d > best:
            best, idx = d, i
    if best <= eps:
        return [pts[0], pts[-1]]
    return rdp(pts[: idx + 1], eps)[:-1] + rdp(pts[idx:], eps)


def simplify_ring(pts, eps):
    """RDP for a closed ring: split at the point farthest from the start so the ends differ."""
    far = max(range(len(pts)), key=lambda i: (pts[i][0] - pts[0][0]) ** 2 + (pts[i][1] - pts[0][1]) ** 2)
    if far == 0:
        return pts
    a = rdp(pts[: far + 1], eps)
    b = rdp(pts[far:] + [pts[0]], eps)
    return a[:-1] + b[:-1]


def path_of(pts):
    """`M x y l dx dy ... z`: the first point absolute, the rest relative, all rounded to 0.1."""
    q = [(round(x * 10), round(y * 10)) for x, y in pts]
    out = [f"M{q[0][0] / 10:g} {q[0][1] / 10:g}l"]
    for (x0, y0), (x1, y1) in zip(q, q[1:]):
        dx, dy = x1 - x0, y1 - y0
        if dx or dy:
            out.append(f"{dx / 10:g} {dy / 10:g}")
    return out[0] + " ".join(out[1:]) + "z"


def main(path):
    topo = json.load(open(path))
    arcs = decode_arcs(topo)
    d = []
    for ring in polygons(topo, arcs):
        ring = unwrap(ring)
        for shift in (0.0, 360.0):  # the second copy draws what lies west of LON_MIN at the right edge
            moved = [(lon + shift, lat) for lon, lat in ring]
            if shift and not any(lon <= LON_MAX + PAD for lon, _ in moved):
                continue
            clipped = clip_rect(moved)
            if len(clipped) < 3:
                continue
            pts = [project(p) for p in clipped]
            xs, ys = [p[0] for p in pts], [p[1] for p in pts]
            if max(xs) - min(xs) < MIN_SIZE and max(ys) - min(ys) < MIN_SIZE:
                continue
            pts = simplify_ring(pts, EPSILON)
            if len(pts) < 3:
                continue
            d.append(path_of(pts))
    sys.stdout.write("".join(d))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
