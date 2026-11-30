//! GPU-oriented vector path tessellation.
//!
//! Converts flattened closed contours into non-overlapping triangle meshes.
//! This is deliberately separate from the CPU scanline rasterizer: GPU paths
//! need geometry, not a list of covered pixels.

use crate::path::FlattenedPath;
use crate::Vector;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FillRule {
    EvenOdd,
    NonZero,
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    winding: i32,
}

impl Edge {
    fn new(a: Vector, b: Vector) -> Option<Self> {
        if !a.x.is_finite() || !a.y.is_finite() || !b.x.is_finite() || !b.y.is_finite() {
            return None;
        }
        if a.y == b.y {
            return None;
        }
        let (lower, upper, winding) = if a.y < b.y { (a, b, 1) } else { (b, a, -1) };
        Some(Self {
            x0: f64::from(lower.x),
            y0: f64::from(lower.y),
            x1: f64::from(upper.x),
            y1: f64::from(upper.y),
            winding,
        })
    }

    fn x_at(self, y: f64) -> f64 {
        self.x0 + (y - self.y0) * (self.x1 - self.x0) / (self.y1 - self.y0)
    }

    fn active_at(self, y: f64) -> bool {
        self.y0 <= y && y < self.y1
    }
}

fn intersection_y(first: Edge, second: Edge) -> Option<f64> {
    let ax = first.x1 - first.x0;
    let ay = first.y1 - first.y0;
    let bx = second.x1 - second.x0;
    let by = second.y1 - second.y0;
    let denominator = ax * by - ay * bx;
    if denominator == 0.0 {
        return None;
    }

    let dx = second.x0 - first.x0;
    let dy = second.y0 - first.y0;
    let t = (dx * by - dy * bx) / denominator;
    let u = (dx * ay - dy * ax) / denominator;
    if !(0.0..1.0).contains(&t) || !(0.0..1.0).contains(&u) {
        return None;
    }
    let y = first.y0 + t * ay;
    y.is_finite().then_some(y)
}

fn append_triangle(output: &mut Vec<[Vector; 3]>, a: (f64, f64), b: (f64, f64), c: (f64, f64)) {
    let area = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
    if area == 0.0 || !area.is_finite() {
        return;
    }
    let points = [
        Vector::new(a.0 as f32, a.1 as f32),
        Vector::new(b.0 as f32, b.1 as f32),
        Vector::new(c.0 as f32, c.1 as f32),
    ];
    if points
        .iter()
        .all(|point| point.x.is_finite() && point.y.is_finite())
    {
        output.push(points);
    }
}

/// Tessellates closed flattened contours into triangles.
///
/// Horizontal slabs are split at every contour vertex and every proper edge
/// crossing. Within a slab the edge ordering is stable, so fill-rule transitions
/// identify left/right boundaries and each filled trapezoid becomes two
/// triangles. This handles concavity, holes, and self-intersections without
/// depending on framebuffer resolution.
pub(crate) fn tessellate(geometry: &FlattenedPath, fill_rule: FillRule) -> Vec<[Vector; 3]> {
    let mut edges = Vec::new();
    let mut y_events = Vec::new();

    for contour in geometry
        .subpaths
        .iter()
        .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
    {
        for index in 0..contour.points.len() {
            let a = contour.points[index];
            let b = contour.points[(index + 1) % contour.points.len()];
            if !a.x.is_finite() || !a.y.is_finite() || !b.x.is_finite() || !b.y.is_finite() {
                return Vec::new();
            }
            y_events.push(f64::from(a.y));
            if let Some(edge) = Edge::new(a, b) {
                edges.push(edge);
            }
        }
    }

    if edges.is_empty() {
        return Vec::new();
    }

    // Add crossing events so edges cannot swap order inside a trapezoid slab.
    for first in 0..edges.len() {
        for second in (first + 1)..edges.len() {
            if let Some(y) = intersection_y(edges[first], edges[second]) {
                y_events.push(y);
            }
        }
    }
    y_events.sort_by(f64::total_cmp);
    y_events.dedup_by(|left, right| *left == *right);

    let mut output = Vec::new();
    let mut active = Vec::<(f64, usize, i32)>::new();
    for band in y_events.windows(2) {
        let top = band[0];
        let bottom = band[1];
        if !(bottom > top) {
            continue;
        }
        let middle = top + (bottom - top) * 0.5;
        active.clear();
        for (index, edge) in edges.iter().copied().enumerate() {
            if edge.active_at(middle) {
                active.push((edge.x_at(middle), index, edge.winding));
            }
        }
        active.sort_by(|left, right| left.0.total_cmp(&right.0));

        let mut spans = Vec::<(usize, usize)>::new();
        match fill_rule {
            FillRule::EvenOdd => {
                for pair in active.chunks_exact(2) {
                    spans.push((pair[0].1, pair[1].1));
                }
            }
            FillRule::NonZero => {
                let mut winding = 0_i32;
                let mut start = None;
                let mut index = 0;
                while index < active.len() {
                    let x = active[index].0;
                    let previous = winding;
                    let mut boundary_edge = active[index].1;
                    while index < active.len() && active[index].0 == x {
                        winding += active[index].2;
                        boundary_edge = active[index].1;
                        index += 1;
                    }
                    if previous == 0 && winding != 0 {
                        start = Some(boundary_edge);
                    } else if previous != 0 && winding == 0 {
                        if let Some(left_edge) = start.take() {
                            spans.push((left_edge, boundary_edge));
                        }
                    }
                }
            }
        }

        for (left_index, right_index) in spans {
            let left = edges[left_index];
            let right = edges[right_index];
            let lt = (left.x_at(top), top);
            let rt = (right.x_at(top), top);
            let rb = (right.x_at(bottom), bottom);
            let lb = (left.x_at(bottom), bottom);
            let old_len = output.len();
            append_triangle(&mut output, lt, rt, rb);
            append_triangle(&mut output, lt, rb, lb);
            if output.len() == old_len {
                continue;
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{tessellate, FillRule};
    use crate::{
        path::{FlattenedPath, FlattenedSubpath},
        Vector,
    };

    fn geometry(contours: &[(&[(f32, f32)], bool)]) -> FlattenedPath {
        FlattenedPath {
            subpaths: contours
                .iter()
                .map(|(points, closed)| FlattenedSubpath {
                    points: points.iter().map(|&(x, y)| Vector::new(x, y)).collect(),
                    closed: *closed,
                })
                .collect(),
        }
    }

    fn area(triangles: &[[Vector; 3]]) -> f64 {
        triangles
            .iter()
            .map(|triangle| {
                let [a, b, c] = triangle;
                ((f64::from(b.x - a.x) * f64::from(c.y - a.y)
                    - f64::from(b.y - a.y) * f64::from(c.x - a.x))
                .abs())
                    * 0.5
            })
            .sum()
    }

    #[test]
    fn rectangle_becomes_two_triangles_with_exact_area() {
        let path = geometry(&[(&[(0.0, 0.0), (8.0, 0.0), (8.0, 6.0), (0.0, 6.0)], true)]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert_eq!(triangles.len(), 2);
        assert!((area(&triangles) - 48.0).abs() < 1.0e-6);
    }

    #[test]
    fn concave_contour_is_split_without_filling_its_notch() {
        let path = geometry(&[(
            &[
                (0.0, 0.0),
                (6.0, 0.0),
                (6.0, 2.0),
                (2.0, 2.0),
                (2.0, 6.0),
                (0.0, 6.0),
            ],
            true,
        )]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!((area(&triangles) - 20.0).abs() < 1.0e-6);
    }

    #[test]
    fn even_odd_rule_preserves_nested_hole() {
        let outer = &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let inner = &[(3.0, 3.0), (7.0, 3.0), (7.0, 7.0), (3.0, 7.0)];
        let path = geometry(&[(outer, true), (inner, true)]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!((area(&triangles) - 84.0).abs() < 1.0e-6);
    }

    #[test]
    fn non_zero_rule_respects_opposite_winding_hole() {
        let outer = &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let inner = &[(3.0, 3.0), (3.0, 7.0), (7.0, 7.0), (7.0, 3.0)];
        let path = geometry(&[(outer, true), (inner, true)]);
        let triangles = tessellate(&path, FillRule::NonZero);
        assert!((area(&triangles) - 84.0).abs() < 1.0e-6);
    }

    #[test]
    fn bow_tie_self_intersection_is_split_at_crossing() {
        let path = geometry(&[(&[(0.0, 0.0), (8.0, 8.0), (0.0, 8.0), (8.0, 0.0)], true)]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!((area(&triangles) - 32.0).abs() < 1.0e-6);
    }

    #[test]
    fn open_contours_are_ignored() {
        let path = geometry(&[(&[(0.0, 0.0), (8.0, 0.0), (8.0, 8.0)], false)]);
        assert!(tessellate(&path, FillRule::EvenOdd).is_empty());
    }
}
