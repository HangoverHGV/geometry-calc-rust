//! Voronoi perforation pattern for plates and sheet-metal panels.
//!
//! All lengths are in millimetres. Coordinates have the origin in the
//! bottom-left corner of the sheet with Y pointing up, the same as the DXF
//! and an Inventor sketch, so the geometry is written to the file unchanged.
//! Only the Slint preview flips Y.
//!
//! How a hole is built from a Voronoi cell:
//! 1. Sites are scattered over the area inside the margin and optionally
//!    spread out with Lloyd relaxation, so the cells come out more even.
//! 2. Each cell is shrunk with a true offset of its edges (`space / 2` from
//!    every edge), so the bridge between two neighbouring holes is exactly
//!    `space` wide everywhere and the frame around the pattern is exactly
//!    `margin` wide.
//! 3. Corners are rounded with radius `corner_radius`. The cell is shrunk by
//!    a further `corner_radius` and then grown back by the same amount with
//!    arcs at the corners, which keeps the bridges at `space` and adds no
//!    self-intersections. In the DXF the arcs are polyline bulges, so
//!    Inventor imports real arcs, not short segments.

use std::fs::File;
use std::io::{BufWriter, Result, Write};
use std::path::Path;

use voronoice::{BoundingBox, ClipBehavior, Point, VoronoiBuilder};

/// Above this the preview gets slow and the pattern is no longer a pattern.
pub const MAX_CELLS: usize = 5000;
/// More Lloyd iterations than this turn the pattern into a plain honeycomb.
pub const MAX_RELAX: u32 = 20;

/// Area of a hexagon with flat-to-flat size 1. A cell "size" of 50 mm means
/// the centres of neighbouring cells are about 50 mm apart.
const HEX_AREA_FACTOR: f64 = 0.866_025_403_784_438_6; // sqrt(3) / 2

const EPS: f64 = 1e-9;

#[derive(Debug, Clone, PartialEq)]
pub struct VoronoiParameters {
    /// Sheet width (X), mm.
    pub width: f64,
    /// Sheet height (Y), mm.
    pub height: f64,
    /// Approximate distance between the centres of neighbouring cells, mm.
    pub cell_size: f64,
    /// Width of the bridge left between two holes, mm.
    pub space: f64,
    /// Solid border between the sheet edge and the holes, mm.
    pub margin: f64,
    /// Radius of the rounded corners of each hole, mm. 0 keeps sharp corners.
    pub corner_radius: f64,
    /// Holes narrower than this (diameter of the largest circle that fits
    /// inside) are left out, mm. Removes slivers and tiny holes that look bad
    /// and cut badly. 0 keeps every hole.
    pub min_hole: f64,
    /// Lloyd relaxation iterations. 0 = raw random cells, higher = more even.
    pub relax: u32,
    /// Picks a different pattern. Only changes the layout, never the density.
    pub seed: u64,
}

impl Default for VoronoiParameters {
    fn default() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            cell_size: 50.0,
            space: 5.0,
            margin: 20.0,
            corner_radius: 3.0,
            min_hole: 10.0,
            relax: 2,
            seed: 1,
        }
    }
}

/// One cut-out, as a closed polyline with bulges.
///
/// The outline runs counter-clockwise. `bulges[i]` belongs to the segment
/// from `vertices[i]` to the next vertex (the last one closes the loop):
/// 0 is a straight line, otherwise `tan(arc angle / 4)` as in the DXF.
#[derive(Debug, Clone, PartialEq)]
pub struct Hole {
    pub vertices: Vec<(f64, f64)>,
    pub bulges: Vec<f64>,
}

impl Hole {
    /// Area enclosed by the outline, arcs included, mm².
    pub fn area(&self) -> f64 {
        let n = self.vertices.len();
        let mut area = polygon_area(&self.vertices);
        for i in 0..n {
            let b = self.bulges[i];
            if b.abs() > EPS {
                let chord = dist(self.vertices[i], self.vertices[(i + 1) % n]);
                let (radius, theta) = arc_radius_angle(chord, b);
                // Circular segment between the chord and the arc. A positive
                // bulge on a counter-clockwise outline bulges outwards.
                area += 0.5 * radius * radius * (theta - theta.sin()) * b.signum();
            }
        }
        area
    }

    /// Length of the outline, arcs included, mm. This is the cut length.
    pub fn perimeter(&self) -> f64 {
        let n = self.vertices.len();
        (0..n)
            .map(|i| {
                let chord = dist(self.vertices[i], self.vertices[(i + 1) % n]);
                let b = self.bulges[i];
                if b.abs() > EPS {
                    let (radius, theta) = arc_radius_angle(chord, b);
                    radius * theta
                } else {
                    chord
                }
            })
            .sum()
    }

    /// The outline with every arc replaced by short segments, for the preview.
    pub fn flattened(&self, max_step_deg: f64) -> Vec<(f64, f64)> {
        let n = self.vertices.len();
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let p1 = self.vertices[i];
            out.push(p1);
            let b = self.bulges[i];
            if b.abs() <= EPS {
                continue;
            }
            let p2 = self.vertices[(i + 1) % n];
            let chord = dist(p1, p2);
            if chord <= EPS {
                continue;
            }
            let (radius, theta) = arc_radius_angle(chord, b);
            // The centre sits on the left of p1 -> p2 for a positive bulge.
            let (mx, my) = ((p1.0 + p2.0) / 2.0, (p1.1 + p2.1) / 2.0);
            let (lx, ly) = (-(p2.1 - p1.1) / chord, (p2.0 - p1.0) / chord);
            let offset = b.signum() * chord / (2.0 * (theta / 2.0).tan());
            let (cx, cy) = (mx + lx * offset, my + ly * offset);
            let start = (p1.1 - cy).atan2(p1.0 - cx);
            let sweep = theta * b.signum();
            let steps = ((theta.to_degrees() / max_step_deg).ceil() as usize).max(1);
            for k in 1..steps {
                let a = start + sweep * k as f64 / steps as f64;
                out.push((cx + radius * a.cos(), cy + radius * a.sin()));
            }
        }
        out
    }
}

/// Numbers shown under the preview.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PatternStats {
    pub holes: usize,
    /// Share of the sheet that is cut away, %.
    pub open_area_pct: f64,
    /// Total length of all hole outlines, mm.
    pub cut_length: f64,
}

/// Result of [`generate`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pattern {
    pub holes: Vec<Hole>,
    /// Cells that got no hole: too small for the bridge and the corner
    /// radius, or narrower than `min_hole`.
    pub left_out: usize,
}

/// Computes the holes. Single source of truth for the preview, the stats and
/// the DXF. Deterministic for a given set of parameters.
pub fn generate(params: &VoronoiParameters) -> Pattern {
    let p = params;
    let valid = |v: f64| v.is_finite() && v >= 0.0;
    if !(p.width > 0.0 && p.height > 0.0 && p.cell_size > 0.0)
        || !p.width.is_finite()
        || !p.height.is_finite()
        || !valid(p.space)
        || !valid(p.margin)
        || !valid(p.corner_radius)
        || !valid(p.min_hole)
    {
        return Pattern::default();
    }

    // The cells tile a box that sticks out `space / 2` past the margin, so
    // after shrinking by `space / 2` the holes stop exactly at the margin.
    let half = p.space / 2.0;
    let x0 = p.margin - half;
    let y0 = p.margin - half;
    let box_w = p.width - 2.0 * p.margin + p.space;
    let box_h = p.height - 2.0 * p.margin + p.space;
    if box_w <= EPS || box_h <= EPS {
        return Pattern::default();
    }

    let count = cell_count(box_w, box_h, p.cell_size);

    let mut rng = SplitMix64::new(p.seed);
    let sites: Vec<Point> = (0..count)
        .map(|_| Point {
            x: x0 + rng.next_open01() * box_w,
            y: y0 + rng.next_open01() * box_h,
        })
        .collect();

    let bounding_box = BoundingBox::new(
        Point {
            x: x0 + box_w / 2.0,
            y: y0 + box_h / 2.0,
        },
        box_w,
        box_h,
    );

    let Some(voronoi) = VoronoiBuilder::default()
        .set_sites(sites)
        .set_bounding_box(bounding_box)
        .set_clip_behavior(ClipBehavior::Clip)
        .set_lloyd_relaxation_iterations(p.relax.min(MAX_RELAX) as usize)
        .build()
    else {
        return Pattern::default();
    };

    let r = p.corner_radius;
    let mut pattern = Pattern::default();
    for cell in voronoi.iter_cells() {
        let mut poly: Vec<(f64, f64)> = cell.iter_vertices().map(|v| (v.x, v.y)).collect();
        clean_polygon(&mut poly);
        if poly.len() < 3 {
            continue;
        }
        if polygon_area(&poly) < 0.0 {
            poly.reverse();
        }

        // Shrink by the half bridge plus the corner radius, then grow the
        // corners back with arcs. With r = 0 this is a plain offset.
        let core = inset_convex(&poly, half + r);
        if core.is_empty() {
            pattern.left_out += 1; // too small for the bridge and the corner radius
            continue;
        }

        // The rounded hole is the core grown by r, so it is 2 r wider.
        if p.min_hole > 0.0 && 2.0 * (inradius(&core) + r) < p.min_hole {
            pattern.left_out += 1;
            continue;
        }
        pattern.holes.push(round_outward(&core, r));
    }

    pattern
}

/// Number of sites for the box, from the requested cell size.
pub fn cell_count(box_w: f64, box_h: f64, cell_size: f64) -> usize {
    let n = (box_w * box_h / (HEX_AREA_FACTOR * cell_size * cell_size)).round();
    // voronoice needs at least 3 sites to triangulate.
    (n as usize).clamp(3, MAX_CELLS)
}

/// True when the cell size is so small for the sheet that the number of
/// cells was capped at [`MAX_CELLS`].
pub fn is_capped(params: &VoronoiParameters) -> bool {
    let box_w = params.width - 2.0 * params.margin + params.space;
    let box_h = params.height - 2.0 * params.margin + params.space;
    box_w > 0.0
        && box_h > 0.0
        && params.cell_size > 0.0
        && box_w * box_h / (HEX_AREA_FACTOR * params.cell_size * params.cell_size) > MAX_CELLS as f64
}

pub fn stats(holes: &[Hole], width: f64, height: f64) -> PatternStats {
    let open: f64 = holes.iter().map(Hole::area).sum();
    let sheet = width * height;
    PatternStats {
        holes: holes.len(),
        open_area_pct: if sheet > 0.0 { open / sheet * 100.0 } else { 0.0 },
        cut_length: holes.iter().map(Hole::perimeter).sum(),
    }
}

/// SVG-style path commands for the Slint `Path` preview: every hole as its
/// own `M ... Z` sub-path, Y flipped so the sheet's bottom edge is at the
/// bottom of the preview.
pub fn preview_path(holes: &[Hole], sheet_height: f64) -> String {
    let mut s = String::new();
    for hole in holes {
        let pts = hole.flattened(10.0);
        for (i, (x, y)) in pts.iter().enumerate() {
            let cmd = if i == 0 { 'M' } else { 'L' };
            s.push_str(&format!("{cmd} {:.2} {:.2} ", x, sheet_height - y));
        }
        s.push_str("Z ");
    }
    s.trim_end().to_string()
}

// ---------------------------------------------------------------------
//  Geometry helpers
// ---------------------------------------------------------------------

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt()
}

/// Signed area, positive for counter-clockwise (Y up).
pub fn polygon_area(poly: &[(f64, f64)]) -> f64 {
    let n = poly.len();
    if n < 3 {
        return 0.0;
    }
    let mut twice = 0.0;
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[(i + 1) % n];
        twice += x1 * y2 - x2 * y1;
    }
    twice / 2.0
}

/// Radius of the largest circle that fits in a convex counter-clockwise
/// polygon: the largest inset that doesn't make it vanish, by bisection.
pub fn inradius(poly: &[(f64, f64)]) -> f64 {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(x, y) in poly {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    let (mut lo, mut hi) = (0.0, (x1 - x0).min(y1 - y0) / 2.0);
    if !(hi > 0.0) {
        return 0.0;
    }
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if inset_convex(poly, mid).is_empty() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    lo
}

/// Radius and included angle (radians, positive) of a bulge segment.
fn arc_radius_angle(chord: f64, bulge: f64) -> (f64, f64) {
    let theta = 4.0 * bulge.abs().atan();
    let radius = chord / (2.0 * (theta / 2.0).sin());
    (radius, theta)
}

/// Drops repeated points and points that lie on a straight edge.
fn clean_polygon(poly: &mut Vec<(f64, f64)>) {
    const TOL: f64 = 1e-7;
    poly.dedup_by(|a, b| dist(*a, *b) < TOL);
    while poly.len() > 1 && dist(poly[0], *poly.last().unwrap()) < TOL {
        poly.pop();
    }
    let mut i = 0;
    while poly.len() >= 3 && i < poly.len() {
        let n = poly.len();
        let a = poly[(i + n - 1) % n];
        let b = poly[i];
        let c = poly[(i + 1) % n];
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        // Relative test so it behaves the same for 5 mm and 500 mm cells.
        if cross.abs() <= TOL * dist(a, b).max(TOL) * dist(b, c).max(TOL) {
            poly.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Shrinks a convex counter-clockwise polygon by moving every edge `d`
/// inwards. Edges that become too short disappear; an empty result means the
/// polygon vanished.
///
/// Implemented as the intersection of the inward half-planes, one
/// Sutherland-Hodgman clip per edge, which is exact for convex polygons.
pub fn inset_convex(poly: &[(f64, f64)], d: f64) -> Vec<(f64, f64)> {
    if d <= 0.0 {
        return poly.to_vec();
    }
    let n = poly.len();
    let mut out = poly.to_vec();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let len = dist(a, b);
        if len <= EPS {
            continue;
        }
        // Inward (left) normal of a counter-clockwise edge.
        let (nx, ny) = (-(b.1 - a.1) / len, (b.0 - a.0) / len);
        let side = |p: (f64, f64)| nx * (p.0 - a.0) + ny * (p.1 - a.1) - d;

        let input = std::mem::take(&mut out);
        let m = input.len();
        for j in 0..m {
            let cur = input[j];
            let next = input[(j + 1) % m];
            let (sc, sn) = (side(cur), side(next));
            if sc >= 0.0 {
                out.push(cur);
            }
            if (sc >= 0.0) != (sn >= 0.0) {
                let t = sc / (sc - sn);
                out.push((cur.0 + (next.0 - cur.0) * t, cur.1 + (next.1 - cur.1) * t));
            }
        }
        if out.len() < 3 {
            return Vec::new();
        }
    }
    clean_polygon(&mut out);
    if out.len() < 3 || polygon_area(&out) <= EPS {
        return Vec::new(); // shrunk down to a line or a point
    }
    out
}

/// Grows a convex counter-clockwise polygon by `r`, with arcs of radius `r`
/// at the corners (the Minkowski sum with a disc).
pub fn round_outward(core: &[(f64, f64)], r: f64) -> Hole {
    let n = core.len();
    if r <= EPS {
        return Hole {
            vertices: core.to_vec(),
            bulges: vec![0.0; n],
        };
    }

    // Outward (right) unit normal of the edge from p to q.
    let normal = |p: (f64, f64), q: (f64, f64)| {
        let len = dist(p, q);
        ((q.1 - p.1) / len, -(q.0 - p.0) / len)
    };

    let mut vertices = Vec::with_capacity(n * 2);
    let mut bulges = Vec::with_capacity(n * 2);
    for i in 0..n {
        let prev = core[(i + n - 1) % n];
        let cur = core[i];
        let next = core[(i + 1) % n];
        let n_in = normal(prev, cur);
        let n_out = normal(cur, next);
        let turn = (n_in.0 * n_out.1 - n_in.1 * n_out.0).atan2(n_in.0 * n_out.0 + n_in.1 * n_out.1);

        let start = (cur.0 + r * n_in.0, cur.1 + r * n_in.1);
        let end = (cur.0 + r * n_out.0, cur.1 + r * n_out.1);
        if turn > 1e-6 {
            vertices.push(start);
            bulges.push((turn / 4.0).tan()); // arc around the corner
            vertices.push(end);
            bulges.push(0.0); // straight edge to the next corner
        } else {
            vertices.push(start);
            bulges.push(0.0);
        }
    }
    Hole { vertices, bulges }
}

/// Small, fast, well-mixed PRNG. Keeps the pattern for a given seed the same
/// across versions and platforms, unlike `rand`'s default generators.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in (0, 1), never exactly on the edge of the box.
    fn next_open01(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
}

// ---------------------------------------------------------------------
//  DXF
// ---------------------------------------------------------------------

const LAYER_HOLES: &str = "VORONOI";
const LAYER_OUTLINE: &str = "CONTUR";

/// Writes the holes as a DXF R12 file in millimetres.
///
/// Holes are closed `POLYLINE`s with bulges on layer `VORONOI`. With
/// `include_outline` the sheet rectangle goes on its own layer `CONTUR`, so it
/// can be switched off when importing.
///
/// `$INSUNITS = 4` (mm) and `$MEASUREMENT = 1` (metric) are in the header.
/// Without them the file is unitless and Inventor reads it as inches, which
/// makes everything 25.4 times too big.
pub fn write_dxf(
    path: &Path,
    holes: &[Hole],
    width: f64,
    height: f64,
    include_outline: bool,
) -> Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    write_dxf_to(&mut w, holes, width, height, include_outline)?;
    w.flush()
}

pub fn write_dxf_to<W: Write>(
    w: &mut W,
    holes: &[Hole],
    width: f64,
    height: f64,
    include_outline: bool,
) -> Result<()> {
    // ---- HEADER ----
    pair(w, 0, "SECTION")?;
    pair(w, 2, "HEADER")?;
    pair(w, 9, "$ACADVER")?;
    pair(w, 1, "AC1009")?;
    pair(w, 9, "$INSUNITS")?;
    pair(w, 70, "4")?; // millimetres
    pair(w, 9, "$MEASUREMENT")?;
    pair(w, 70, "1")?; // metric
    pair(w, 9, "$EXTMIN")?;
    pair(w, 10, "0.0")?;
    pair(w, 20, "0.0")?;
    pair(w, 30, "0.0")?;
    pair(w, 9, "$EXTMAX")?;
    pair(w, 10, &num(width))?;
    pair(w, 20, &num(height))?;
    pair(w, 30, "0.0")?;
    pair(w, 0, "ENDSEC")?;

    // ---- TABLES (declare the layers so pickier readers don't complain) ----
    let layers: &[(&str, &str)] = if include_outline {
        &[(LAYER_HOLES, "7"), (LAYER_OUTLINE, "1")]
    } else {
        &[(LAYER_HOLES, "7")]
    };
    pair(w, 0, "SECTION")?;
    pair(w, 2, "TABLES")?;
    pair(w, 0, "TABLE")?;
    pair(w, 2, "LAYER")?;
    pair(w, 70, &layers.len().to_string())?;
    for (name, colour) in layers {
        pair(w, 0, "LAYER")?;
        pair(w, 2, name)?;
        pair(w, 70, "0")?;
        pair(w, 62, colour)?; // 7 = white/black, 1 = red
        pair(w, 6, "CONTINUOUS")?;
    }
    pair(w, 0, "ENDTAB")?;
    pair(w, 0, "ENDSEC")?;

    // ---- ENTITIES ----
    pair(w, 0, "SECTION")?;
    pair(w, 2, "ENTITIES")?;

    if include_outline {
        let rect = [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)];
        polyline(w, LAYER_OUTLINE, &rect, &[0.0; 4])?;
    }
    for hole in holes {
        if hole.vertices.len() >= 2 {
            polyline(w, LAYER_HOLES, &hole.vertices, &hole.bulges)?;
        }
    }

    pair(w, 0, "ENDSEC")?;
    pair(w, 0, "EOF")?;
    Ok(())
}

fn polyline<W: Write>(w: &mut W, layer: &str, pts: &[(f64, f64)], bulges: &[f64]) -> Result<()> {
    pair(w, 0, "POLYLINE")?;
    pair(w, 8, layer)?;
    pair(w, 66, "1")?; // vertices follow
    pair(w, 70, "1")?; // closed
    pair(w, 10, "0.0")?;
    pair(w, 20, "0.0")?;
    pair(w, 30, "0.0")?;
    for (i, (x, y)) in pts.iter().enumerate() {
        pair(w, 0, "VERTEX")?;
        pair(w, 8, layer)?;
        pair(w, 10, &num(*x))?;
        pair(w, 20, &num(*y))?;
        pair(w, 30, "0.0")?;
        let b = bulges.get(i).copied().unwrap_or(0.0);
        if b.abs() > EPS {
            pair(w, 42, &num(b))?;
        }
    }
    pair(w, 0, "SEQEND")?;
    pair(w, 8, layer)?;
    Ok(())
}

fn num(v: f64) -> String {
    format!("{:.6}", v)
}

/// DXF is a stream of (group code, value) pairs, each on its own line.
fn pair<W: Write>(w: &mut W, code: i32, value: &str) -> Result<()> {
    writeln!(w, "{}", code)?;
    writeln!(w, "{}", value)
}

// ---------------------------------------------------------------------
//  Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn params(w: f64, h: f64) -> VoronoiParameters {
        VoronoiParameters {
            width: w,
            height: h,
            ..Default::default()
        }
    }

    fn bbox(holes: &[Hole]) -> (f64, f64, f64, f64) {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for h in holes {
            for (x, y) in h.flattened(1.0) {
                b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
            }
        }
        b
    }

    /// Shortest distance between two outlines (arcs flattened in 5° steps,
    /// which is accurate to a few thousandths of a mm for small radii).
    fn gap(pa: &[(f64, f64)], pb: &[(f64, f64)]) -> f64 {
        let seg_dist = |p: (f64, f64), s: (f64, f64), e: (f64, f64)| {
            let (dx, dy) = (e.0 - s.0, e.1 - s.1);
            let l2 = dx * dx + dy * dy;
            let t = if l2 > 0.0 {
                (((p.0 - s.0) * dx + (p.1 - s.1) * dy) / l2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            dist(p, (s.0 + t * dx, s.1 + t * dy))
        };
        let mut best = f64::MAX;
        for (pts, other) in [(pa, pb), (pb, pa)] {
            for &p in pts.iter() {
                for j in 0..other.len() {
                    best = best.min(seg_dist(p, other[j], other[(j + 1) % other.len()]));
                }
            }
        }
        best
    }

    #[test]
    fn holes_stay_inside_the_margin() {
        let p = params(600.0, 200.0);
        let holes = generate(&p).holes;
        assert!(holes.len() > 10);
        let (x0, y0, x1, y1) = bbox(&holes);
        let tol = 1e-6;
        assert!(x0 >= p.margin - tol && y0 >= p.margin - tol, "{x0} {y0}");
        assert!(x1 <= p.width - p.margin + tol && y1 <= p.height - p.margin + tol, "{x1} {y1}");
        // ... and actually reach it, so the frame is the margin and not more.
        assert!(x0 < p.margin + 0.5 && x1 > p.width - p.margin - 0.5);
    }

    #[test]
    fn bridges_are_never_narrower_than_space() {
        for r in [0.0, 3.0] {
            let p = VoronoiParameters {
                corner_radius: r,
                ..params(400.0, 300.0)
            };
            let outlines: Vec<_> = generate(&p).holes.iter().map(|h| h.flattened(5.0)).collect();
            let boxes: Vec<_> = outlines
                .iter()
                .map(|o| {
                    o.iter().fold((f64::MAX, f64::MAX, f64::MIN, f64::MIN), |b, &(x, y)| {
                        (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))
                    })
                })
                .collect();
            let mut min_gap = f64::MAX;
            for i in 0..outlines.len() {
                for j in i + 1..outlines.len() {
                    let (a, b) = (boxes[i], boxes[j]);
                    let far = a.0 > b.2 + 2.0 * p.space
                        || b.0 > a.2 + 2.0 * p.space
                        || a.1 > b.3 + 2.0 * p.space
                        || b.1 > a.3 + 2.0 * p.space;
                    if !far {
                        min_gap = min_gap.min(gap(&outlines[i], &outlines[j]));
                    }
                }
            }
            assert!(min_gap > p.space - 0.05, "r={r}: min bridge {min_gap}");
            assert!(min_gap < p.space + 0.05, "r={r}: min bridge {min_gap}");
        }
    }

    #[test]
    fn cell_size_controls_density_and_seed_does_not() {
        let a = generate(&VoronoiParameters { seed: 1, ..params(500.0, 500.0) }).holes;
        let b = generate(&VoronoiParameters { seed: 99, ..params(500.0, 500.0) }).holes;
        assert_ne!(a, b);
        let diff = (a.len() as f64 - b.len() as f64).abs();
        assert!(diff <= 0.15 * a.len() as f64, "{} vs {}", a.len(), b.len());

        let small = generate(&VoronoiParameters { cell_size: 25.0, ..params(500.0, 500.0) }).holes;
        assert!(small.len() > 3 * a.len(), "{} vs {}", small.len(), a.len());
    }

    #[test]
    fn same_parameters_give_the_same_pattern() {
        let p = params(300.0, 150.0);
        assert_eq!(generate(&p), generate(&p));
    }

    #[test]
    fn inset_of_a_square() {
        let sq = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let ins = inset_convex(&sq, 2.0);
        assert_eq!(ins.len(), 4);
        assert!((polygon_area(&ins) - 36.0).abs() < 1e-9);
        assert!(inset_convex(&sq, 5.0).is_empty());
    }

    #[test]
    fn inset_of_a_thin_triangle_collapses_instead_of_inverting() {
        let tri = [(0.0, 0.0), (100.0, 0.0), (100.0, 4.0)];
        assert!(inset_convex(&tri, 2.5).is_empty());
    }

    #[test]
    fn rounded_square_area_and_length() {
        let core = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let hole = round_outward(&core, 2.0);
        assert_eq!(hole.vertices.len(), 8);
        // Minkowski sum with a disc: A + P r + pi r^2, P + 2 pi r.
        let area = 100.0 + 40.0 * 2.0 + PI * 4.0;
        let perim = 40.0 + 2.0 * PI * 2.0;
        assert!((hole.area() - area).abs() < 1e-9, "{}", hole.area());
        assert!((hole.perimeter() - perim).abs() < 1e-9, "{}", hole.perimeter());
        // A 90 degree corner has bulge tan(22.5 deg).
        assert!((hole.bulges[0] - (PI / 8.0).tan()).abs() < 1e-12);
    }

    #[test]
    fn flattened_arcs_stay_on_the_circle() {
        let core = [(0.0, 0.0), (10.0, 0.0), (5.0, 8.0)];
        let hole = round_outward(&core, 3.0);
        for (x, y) in hole.flattened(5.0) {
            // Every point is exactly r away from the core triangle.
            let d = [(core[0], core[1]), (core[1], core[2]), (core[2], core[0])]
                .iter()
                .map(|&(s, e)| {
                    let (dx, dy) = (e.0 - s.0, e.1 - s.1);
                    let t = (((x - s.0) * dx + (y - s.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                    dist((x, y), (s.0 + t * dx, s.1 + t * dy))
                })
                .fold(f64::MAX, f64::min);
            assert!((d - 3.0).abs() < 1e-9, "{d}");
        }
    }

    #[test]
    fn min_hole_drops_narrow_holes() {
        let base = VoronoiParameters { min_hole: 0.0, ..params(400.0, 200.0) };
        let all = generate(&base);
        let filtered = generate(&VoronoiParameters { min_hole: 30.0, ..base.clone() });
        assert!(filtered.holes.len() < all.holes.len());
        // Same cells, some just moved from holes to left out.
        assert_eq!(
            filtered.holes.len() + filtered.left_out,
            all.holes.len() + all.left_out
        );
        for h in &filtered.holes {
            // Flattening cuts the arcs a little, hence the tolerance.
            assert!(2.0 * inradius(&h.flattened(2.0)) > 30.0 - 0.05);
        }
    }

    #[test]
    fn inradius_of_known_shapes() {
        let sq = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        assert!((inradius(&sq) - 5.0).abs() < 1e-4);
        let tri = [(0.0, 0.0), (4.0, 0.0), (4.0, 3.0)]; // 3-4-5 triangle
        assert!((inradius(&tri) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn bad_input_gives_no_holes() {
        assert!(generate(&params(0.0, 100.0)).holes.is_empty());
        assert!(generate(&params(100.0, 100.0 / 0.0)).holes.is_empty());
        assert!(generate(&VoronoiParameters { margin: 60.0, ..params(100.0, 100.0) }).holes.is_empty());
        assert!(generate(&VoronoiParameters { cell_size: 0.0, ..params(100.0, 100.0) }).holes.is_empty());
    }

    #[test]
    fn dxf_is_in_millimetres_and_has_bulges() {
        let holes = generate(&params(300.0, 100.0)).holes;
        let mut buf = Vec::new();
        write_dxf_to(&mut buf, &holes, 300.0, 100.0, true).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("$INSUNITS\n70\n4\n"));
        assert!(text.contains("$MEASUREMENT\n70\n1\n"));
        assert!(text.contains("\n42\n"));
        assert_eq!(text.matches("POLYLINE").count(), holes.len() + 1);
        assert!(text.ends_with("0\nEOF\n"));
    }

    #[test]
    fn preview_flips_y() {
        let hole = round_outward(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], 0.0);
        assert_eq!(preview_path(&[hole], 100.0), "M 0.00 100.00 L 10.00 100.00 L 10.00 90.00 Z");
    }
}
