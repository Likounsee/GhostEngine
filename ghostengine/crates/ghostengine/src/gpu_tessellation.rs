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
}

/// Selects the broad-phase sweep axis with the lowest summed interval density.
fn intersection_sort_x(edges: &[Edge]) -> bool {
    let Some(first) = edges.first().copied() else {
        return true;
    };
    let mut min_x = first.x0.min(first.x1);
    let mut max_x = first.x0.max(first.x1);
    let mut min_y = first.y0;
    let mut max_y = first.y1;
    let mut total_x = 0.0_f64;
    let mut total_y = 0.0_f64;
    for edge in edges {
        min_x = min_x.min(edge.x0.min(edge.x1));
        max_x = max_x.max(edge.x0.max(edge.x1));
        min_y = min_y.min(edge.y0);
        max_y = max_y.max(edge.y1);
        total_x += (edge.x1 - edge.x0).abs();
        total_y += edge.y1 - edge.y0;
    }
    let x_extent = max_x - min_x;
    let y_extent = max_y - min_y;
    let x_density = if x_extent > 0.0 {
        total_x / x_extent
    } else {
        f64::INFINITY
    };
    let y_density = if y_extent > 0.0 {
        total_y / y_extent
    } else {
        f64::INFINITY
    };
    x_density <= y_density
}

fn intersection_y(first: Edge, second: Edge) -> Option<f64> {
    // Reject non-overlapping edge bounds before doing intersection arithmetic.
    // Complex paths often contain many edges whose bounding boxes are disjoint;
    // this keeps the quadratic candidate scan substantially cheaper in practice.
    if first.y1 <= second.y0
        || second.y1 <= first.y0
        || first.x0.max(first.x1) <= second.x0.min(second.x1)
        || second.x0.max(second.x1) <= first.x0.min(first.x1)
    {
        return None;
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TessellationAllocationError {
    pub(crate) requested_bytes: usize,
}

fn try_reserve<T>(
    values: &mut Vec<T>,
    additional: usize,
) -> Result<(), TessellationAllocationError> {
    values
        .try_reserve(additional)
        .map_err(|_| TessellationAllocationError {
            requested_bytes: values
                .len()
                .saturating_add(additional)
                .saturating_mul(core::mem::size_of::<T>()),
        })
}

fn try_reserve_for<T>(
    values: &mut Vec<T>,
    additional: usize,
) -> Result<(), TessellationAllocationError> {
    if additional > values.capacity().saturating_sub(values.len()) {
        try_reserve(values, additional)?;
    }
    Ok(())
}

fn try_push<T>(values: &mut Vec<T>, value: T) -> Result<(), TessellationAllocationError> {
    if values.len() == values.capacity() {
        // Grow in chunks to avoid a fallible reserve call for every
        // intersection event while retaining explicit allocation handling.
        try_reserve(values, values.capacity().max(8))?;
    }
    values.push(value);
    Ok(())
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
        // The caller reserves space for both triangles of the trapezoid.
        output.push(points);
    }
}

/// Reusable storage for path tessellation. Keeping these buffers alive between
/// paths avoids rebuilding the edge/event/active-edge vectors every frame.
#[derive(Default)]
pub(crate) struct TessellationScratch {
    edges: Vec<Edge>,
    y_events: Vec<f64>,
    active: Vec<(f64, usize, i32)>,
    spans: Vec<(usize, usize)>,
    // Edge indices sorted on the axis with the lowest interval density.
    intersection_order: Vec<usize>,
    #[cfg(test)]
    intersection_candidate_checks: usize,
    // Edge indices sorted by their lower Y coordinate for incremental scan bands.
    edge_y_order: Vec<usize>,
    mesh: Vec<[Vector; 3]>,
    // Reusable geometry workspace for translucent open-stroke outlines.
    pub(crate) stroke_directions: Vec<(f32, f32)>,
    pub(crate) stroke_left: Vec<Vector>,
    pub(crate) stroke_right: Vec<Vector>,
    pub(crate) stroke_outline: Vec<Vector>,
    pub(crate) stroke_intersection_bounds: Vec<(f32, f32, f32, f32, usize)>,
    pub(crate) stroke_geometry: FlattenedPath,
    #[cfg(test)]
    pub(crate) tessellation_calls: usize,
    #[cfg(test)]
    active_edge_sorts: usize,
}

impl TessellationScratch {
    /// Returns the logical heap capacity retained by this scratch workspace.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.edges
            .capacity()
            .saturating_mul(core::mem::size_of::<Edge>())
            .saturating_add(
                self.y_events
                    .capacity()
                    .saturating_mul(core::mem::size_of::<f64>()),
            )
            .saturating_add(self.active.capacity().saturating_mul(core::mem::size_of::<(
                f64,
                usize,
                i32,
            )>()))
            .saturating_add(
                self.spans
                    .capacity()
                    .saturating_mul(core::mem::size_of::<(usize, usize)>()),
            )
            .saturating_add(
                self.intersection_order
                    .capacity()
                    .saturating_mul(core::mem::size_of::<usize>()),
            )
            .saturating_add(
                self.edge_y_order
                    .capacity()
                    .saturating_mul(core::mem::size_of::<usize>()),
            )
            .saturating_add(
                self.mesh
                    .capacity()
                    .saturating_mul(core::mem::size_of::<[Vector; 3]>()),
            )
            .saturating_add(
                self.stroke_directions
                    .capacity()
                    .saturating_mul(core::mem::size_of::<(f32, f32)>()),
            )
            .saturating_add(
                self.stroke_intersection_bounds
                    .capacity()
                    .saturating_mul(core::mem::size_of::<(f32, f32, f32, f32, usize)>()),
            )
            .saturating_add(
                self.stroke_left
                    .capacity()
                    .saturating_add(self.stroke_right.capacity())
                    .saturating_add(self.stroke_outline.capacity())
                    .saturating_mul(core::mem::size_of::<Vector>()),
            )
            .saturating_add(
                self.stroke_geometry
                    .subpaths
                    .iter()
                    .map(|subpath| {
                        subpath
                            .points
                            .capacity()
                            .saturating_mul(core::mem::size_of::<Vector>())
                    })
                    .sum::<usize>(),
            )
    }

    /// Drops all retained allocations.
    pub(crate) fn release(&mut self) {
        *self = Self::default();
    }

    /// Tessellates into reusable scratch storage and returns the resulting mesh.
    ///
    /// Every scratch/output growth is fallible so oversized or memory-starved
    /// paths return an error instead of triggering an allocation panic.
    pub(crate) fn tessellate(
        &mut self,
        geometry: &FlattenedPath,
        fill_rule: FillRule,
    ) -> Result<&[[Vector; 3]], TessellationAllocationError> {
        #[cfg(test)]
        {
            self.tessellation_calls = self.tessellation_calls.saturating_add(1);
        }
        self.edges.clear();
        self.y_events.clear();
        self.active.clear();
        self.spans.clear();
        self.intersection_order.clear();
        #[cfg(test)]
        {
            self.intersection_candidate_checks = 0;
        }
        self.edge_y_order.clear();
        self.mesh.clear();
        #[cfg(test)]
        {
            self.active_edge_sorts = 0;
        }

        let point_count = geometry
            .subpaths
            .iter()
            .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
            .try_fold(0_usize, |total, subpath| {
                total.checked_add(subpath.points.len())
            })
            .ok_or(TessellationAllocationError {
                requested_bytes: usize::MAX,
            })?;
        // Reserve predictable input storage once instead of asking the
        // allocator for every contour vertex.
        try_reserve(&mut self.edges, point_count)?;
        try_reserve(&mut self.y_events, point_count)?;

        for contour in geometry
            .subpaths
            .iter()
            .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
        {
            for index in 0..contour.points.len() {
                let a = contour.points[index];
                let b = contour.points[(index + 1) % contour.points.len()];
                if !a.x.is_finite() || !a.y.is_finite() || !b.x.is_finite() || !b.y.is_finite() {
                    self.mesh.clear();
                    return Ok(&self.mesh);
                }
                self.y_events.push(f64::from(a.y));
                if let Some(edge) = Edge::new(a, b) {
                    self.edges.push(edge);
                }
            }
        }

        if self.edges.is_empty() {
            return Ok(&self.mesh);
        }

        // Add crossing events so edges cannot swap order inside a trapezoid
        // slab. Sorting by the sparsest interval axis lets each scan stop once
        // later edges cannot overlap the current edge on that axis.
        // Keep the edge array itself in contour order for stable winding.
        // Choose the axis with the lower summed interval density. This avoids
        // quadratic candidate scans for long, shallow edges whose X bounds
        // overlap broadly but whose Y intervals are sparse (and vice versa).
        let sort_x = intersection_sort_x(&self.edges);
        try_reserve(&mut self.intersection_order, self.edges.len())?;
        self.intersection_order.extend(0..self.edges.len());
        self.intersection_order.sort_unstable_by(|left, right| {
            let a = self.edges[*left];
            let b = self.edges[*right];
            let (a_min, b_min) = if sort_x {
                (a.x0.min(a.x1), b.x0.min(b.x1))
            } else {
                (a.y0, b.y0)
            };
            a_min.total_cmp(&b_min).then_with(|| left.cmp(right))
        });
        for order_index in 0..self.intersection_order.len() {
            let first = self.edges[self.intersection_order[order_index]];
            let first_max = if sort_x {
                first.x0.max(first.x1)
            } else {
                first.y1
            };
            for later_index in self
                .intersection_order
                .iter()
                .copied()
                .skip(order_index + 1)
            {
                let second = self.edges[later_index];
                let second_min = if sort_x {
                    second.x0.min(second.x1)
                } else {
                    second.y0
                };
                if second_min >= first_max {
                    break;
                }
                #[cfg(test)]
                {
                    self.intersection_candidate_checks =
                        self.intersection_candidate_checks.saturating_add(1);
                }
                if let Some(y) = intersection_y(first, second) {
                    try_push(&mut self.y_events, y)?;
                }
            }
        }
        // Equal event order has no semantic meaning: duplicate Y values
        // are collapsed immediately, so an unstable in-place sort avoids the
        // temporary allocation used by the stable slice sort.
        self.y_events.sort_unstable_by(f64::total_cmp);
        self.y_events.dedup_by(|left, right| *left == *right);

        // Build a Y-start order once. Each edge enters the active set once
        // and leaves it once, instead of rescanning every edge for every band.
        try_reserve(&mut self.edge_y_order, self.edges.len())?;
        self.edge_y_order.extend(0..self.edges.len());
        let edges = &self.edges;
        self.edge_y_order.sort_unstable_by(|left, right| {
            edges[*left]
                .y0
                .total_cmp(&edges[*right].y0)
                .then_with(|| left.cmp(right))
        });

        // Active edges and spans can never exceed the number of input edges.
        try_reserve(&mut self.active, self.edges.len())?;
        try_reserve(&mut self.spans, self.edges.len())?;
        let edge_y_order = &self.edge_y_order;
        let mut next_edge = 0;

        for band_index in 0..self.y_events.len().saturating_sub(1) {
            let top = self.y_events[band_index];
            let bottom = self.y_events[band_index + 1];
            if bottom.partial_cmp(&top) != Some(core::cmp::Ordering::Greater) {
                continue;
            }
            let middle = top + (bottom - top) * 0.5;

            // Remove edges that ended before this band and activate only the
            // edges whose lower endpoint has now been reached.
            self.active
                .retain(|(_, index, _)| edges[*index].y1 > middle);
            while next_edge < edge_y_order.len() {
                let edge_index = edge_y_order[next_edge];
                let edge = edges[edge_index];
                if edge.y0 > middle {
                    break;
                }
                next_edge += 1;
                if edge.y1 > middle {
                    self.active
                        .push((edge.x_at(middle), edge_index, edge.winding));
                }
            }

            // Between adjacent Y events no two edges can exchange order:
            // all proper intersections are already inserted as events. Update
            // X positions in-place and sort only when a newly activated edge
            // or a crossing actually invalidates the retained order.
            for active in &mut self.active {
                active.0 = edges[active.1].x_at(middle);
            }
            if self.active.windows(2).any(|pair| pair[0].0 > pair[1].0) {
                self.active
                    .sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
                #[cfg(test)]
                {
                    self.active_edge_sorts = self.active_edge_sorts.saturating_add(1);
                }
            }

            self.spans.clear();
            match fill_rule {
                FillRule::EvenOdd => {
                    for pair in self.active.chunks_exact(2) {
                        self.spans.push((pair[0].1, pair[1].1));
                    }
                }
                FillRule::NonZero => {
                    let mut winding = 0_i32;
                    let mut span_start = None;
                    let mut index = 0;
                    while index < self.active.len() {
                        let x = self.active[index].0;
                        let previous = winding;
                        let mut boundary_edge = self.active[index].1;
                        while index < self.active.len() && self.active[index].0 == x {
                            winding += self.active[index].2;
                            boundary_edge = self.active[index].1;
                            index += 1;
                        }
                        if previous == 0 && winding != 0 {
                            span_start = Some(boundary_edge);
                        } else if previous != 0 && winding == 0 {
                            if let Some(left_edge) = span_start.take() {
                                self.spans.push((left_edge, boundary_edge));
                            }
                        }
                    }
                }
            }

            try_reserve_for(&mut self.mesh, self.spans.len().saturating_mul(2))?;
            for span_index in 0..self.spans.len() {
                let (left_index, right_index) = self.spans[span_index];
                let left = self.edges[left_index];
                let right = self.edges[right_index];
                let lt = (left.x_at(top), top);
                let rt = (right.x_at(top), top);
                let rb = (right.x_at(bottom), bottom);
                let lb = (left.x_at(bottom), bottom);
                append_triangle(&mut self.mesh, lt, rt, rb);
                append_triangle(&mut self.mesh, lt, rb, lb);
            }
        }
        Ok(&self.mesh)
    }
}

/// Convenience entry point for callers that do not retain tessellation storage.
#[cfg(test)]
fn tessellate(geometry: &FlattenedPath, fill_rule: FillRule) -> Vec<[Vector; 3]> {
    TessellationScratch::default()
        .tessellate(geometry, fill_rule)
        .expect("test tessellation allocation")
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::{intersection_y, tessellate, Edge, FillRule, TessellationScratch};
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
    fn intersection_bounds_reject_disjoint_edges() {
        let first = Edge::new(Vector::new(0.0, 0.0), Vector::new(4.0, 8.0)).unwrap();
        let disjoint_x = Edge::new(Vector::new(8.0, 0.0), Vector::new(12.0, 8.0)).unwrap();
        let disjoint_y = Edge::new(Vector::new(0.0, 10.0), Vector::new(4.0, 18.0)).unwrap();
        assert_eq!(intersection_y(first, disjoint_x), None);
        assert_eq!(intersection_y(first, disjoint_y), None);
    }

    #[test]
    fn tessellation_reservation_failure_is_reported_without_panicking() {
        let mut scratch = TessellationScratch::default();

        let error = super::try_reserve(&mut scratch.edges, usize::MAX)
            .expect_err("an impossible reservation must return an allocation error");

        assert_eq!(error.requested_bytes, usize::MAX);
        assert_eq!(scratch.allocated_bytes(), 0);

        let path = geometry(&[(&[(0.0, 0.0), (8.0, 0.0), (8.0, 6.0), (0.0, 6.0)], true)]);
        let mesh = scratch
            .tessellate(&path, FillRule::EvenOdd)
            .expect("scratch remains reusable after a failed reservation");
        assert_eq!(mesh.len(), 2);
    }

    #[test]
    fn scratch_reports_and_releases_retained_capacity() {
        let path = geometry(&[(&[(0.0, 0.0), (12.0, 0.0), (12.0, 8.0), (0.0, 8.0)], true)]);
        let mut scratch = TessellationScratch::default();
        assert!(scratch.allocated_bytes() == 0);
        scratch.tessellate(&path, FillRule::EvenOdd).unwrap();
        assert!(scratch.allocated_bytes() > 0);
        scratch.release();
        assert_eq!(scratch.allocated_bytes(), 0);
    }

    #[test]
    fn reusable_scratch_keeps_allocated_capacity_between_paths() {
        let path = geometry(&[(
            &[
                (0.0, 0.0),
                (12.0, 0.0),
                (12.0, 3.0),
                (4.0, 3.0),
                (4.0, 12.0),
                (0.0, 12.0),
            ],
            true,
        )]);
        let expected = tessellate(&path, FillRule::EvenOdd);
        let mut scratch = TessellationScratch::default();

        assert_eq!(
            scratch.tessellate(&path, FillRule::EvenOdd).unwrap(),
            expected.as_slice()
        );
        let capacities = (
            scratch.edges.capacity(),
            scratch.y_events.capacity(),
            scratch.active.capacity(),
            scratch.spans.capacity(),
            scratch.intersection_order.capacity(),
            scratch.mesh.capacity(),
        );

        assert_eq!(
            scratch.tessellate(&path, FillRule::EvenOdd).unwrap(),
            expected.as_slice()
        );
        assert_eq!(
            (
                scratch.edges.capacity(),
                scratch.y_events.capacity(),
                scratch.active.capacity(),
                scratch.spans.capacity(),
                scratch.intersection_order.capacity(),
                scratch.mesh.capacity(),
            ),
            capacities
        );
    }

    #[test]
    fn dense_crossing_contour_reuses_event_and_mesh_capacity() {
        let points: Vec<_> = (0..96)
            .map(|index| {
                let angle = (index * 37 % 96) as f32 * std::f32::consts::TAU / 96.0;
                (
                    angle.cos().mul_add(64.0, 64.0),
                    angle.sin().mul_add(64.0, 64.0),
                )
            })
            .collect();
        let path = geometry(&[(&points, true)]);
        let mut scratch = TessellationScratch::default();

        let first = scratch
            .tessellate(&path, FillRule::EvenOdd)
            .expect("dense crossing contour should tessellate")
            .to_vec();
        assert!(!first.is_empty());
        assert!(first
            .iter()
            .flatten()
            .all(|point| { point.x.is_finite() && point.y.is_finite() }));

        let capacities = (
            scratch.y_events.capacity(),
            scratch.mesh.capacity(),
            scratch.active.capacity(),
            scratch.spans.capacity(),
        );
        let second = scratch
            .tessellate(&path, FillRule::EvenOdd)
            .expect("reused dense crossing workspace should tessellate");
        assert_eq!(second, first.as_slice());
        assert_eq!(
            (
                scratch.y_events.capacity(),
                scratch.mesh.capacity(),
                scratch.active.capacity(),
                scratch.spans.capacity(),
            ),
            capacities
        );
    }

    #[test]
    fn incremental_band_sweep_avoids_repeated_active_edge_sorts() {
        let path = FlattenedPath {
            subpaths: (0..64)
                .map(|index| {
                    let left = index as f32 * 10.0;
                    let top = index as f32 * 0.25;
                    FlattenedSubpath {
                        points: vec![
                            Vector::new(left, top),
                            Vector::new(left, top + 256.0),
                            Vector::new(left + 4.0, top + 256.0),
                            Vector::new(left + 4.0, top),
                        ],
                        closed: true,
                    }
                })
                .collect(),
        };
        let mut scratch = TessellationScratch::default();
        let triangles = scratch
            .tessellate(&path, FillRule::EvenOdd)
            .expect("overlapping scan bands should tessellate");

        assert!((area(triangles) - 64.0 * 4.0 * 256.0).abs() < 1.0e-3);
        assert!(scratch.y_events.len() > 64);
        assert_eq!(
            scratch.active_edge_sorts, 0,
            "non-crossing edges should retain their horizontal order between bands"
        );
    }

    #[test]
    fn sparse_y_intervals_prune_dense_x_intersection_candidates() {
        let path = FlattenedPath {
            subpaths: (0..128)
                .map(|index| {
                    let top = index as f32 * 2.0;
                    FlattenedSubpath {
                        points: vec![
                            Vector::new(0.0, top),
                            Vector::new(10.0, top + 0.1),
                            Vector::new(10.0, top + 0.2),
                        ],
                        closed: true,
                    }
                })
                .collect(),
        };
        let mut scratch = TessellationScratch::default();
        let triangles = scratch
            .tessellate(&path, FillRule::EvenOdd)
            .expect("sparse Y intervals should tessellate");

        assert!((area(triangles) - 128.0 * 0.5).abs() < 1.0e-2);
        assert!(
            scratch.intersection_candidate_checks < scratch.edges.len() * 4,
            "Y sweep should prune most pairs despite broadly overlapping X bounds"
        );
        assert!(
            scratch
                .intersection_order
                .windows(2)
                .all(|pair| { scratch.edges[pair[0]].y0 <= scratch.edges[pair[1]].y0 }),
            "candidate order should be sorted by Y"
        );
    }

    #[test]
    fn separated_contours_keep_exact_area_with_adaptive_intersection_candidates() {
        let path = FlattenedPath {
            subpaths: (0..32)
                .map(|index| {
                    let left = index as f32 * 20.0;
                    FlattenedSubpath {
                        points: vec![
                            Vector::new(left, 0.0),
                            Vector::new(left + 4.0, 0.0),
                            Vector::new(left + 4.0, 4.0),
                            Vector::new(left, 4.0),
                        ],
                        closed: true,
                    }
                })
                .collect(),
        };
        let mut scratch = TessellationScratch::default();
        let triangles = scratch.tessellate(&path, FillRule::EvenOdd).unwrap();

        assert!((area(triangles) - 32.0 * 16.0).abs() < 1.0e-6);
        assert!(scratch.intersection_order.windows(2).all(|pair| {
            let first = scratch.edges[pair[0]];
            let second = scratch.edges[pair[1]];
            first.x0.min(first.x1) <= second.x0.min(second.x1)
        }));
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
    fn non_zero_rule_keeps_same_winding_nested_contour_filled() {
        let outer = &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let inner = &[(3.0, 3.0), (7.0, 3.0), (7.0, 7.0), (3.0, 7.0)];
        let path = geometry(&[(outer, true), (inner, true)]);
        let triangles = tessellate(&path, FillRule::NonZero);
        assert!((area(&triangles) - 100.0).abs() < 1.0e-6);
    }

    #[test]
    fn adjacent_contours_sharing_an_edge_have_no_gap_or_overlap() {
        let left = &[(0.0, 0.0), (4.0, 0.0), (4.0, 8.0), (0.0, 8.0)];
        let right = &[(4.0, 0.0), (8.0, 0.0), (8.0, 8.0), (4.0, 8.0)];
        let path = geometry(&[(left, true), (right, true)]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!((area(&triangles) - 64.0).abs() < 1.0e-6);
    }

    #[test]
    fn repeated_vertices_and_collinear_edges_do_not_create_area() {
        let path = geometry(&[(
            &[
                (0.0, 0.0),
                (4.0, 0.0),
                (4.0, 0.0),
                (8.0, 0.0),
                (8.0, 6.0),
                (0.0, 6.0),
                (0.0, 0.0),
            ],
            true,
        )]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!((area(&triangles) - 48.0).abs() < 1.0e-6);
    }

    #[test]
    fn invalid_coordinates_abort_mesh_generation_without_non_finite_vertices() {
        let path = geometry(&[(&[(0.0, 0.0), (8.0, 0.0), (f32::NAN, 8.0), (0.0, 8.0)], true)]);
        let triangles = tessellate(&path, FillRule::EvenOdd);
        assert!(triangles.is_empty());
    }

    #[test]
    fn open_contours_are_ignored() {
        let path = geometry(&[(&[(0.0, 0.0), (8.0, 0.0), (8.0, 8.0)], false)]);
        assert!(tessellate(&path, FillRule::EvenOdd).is_empty());
    }
    /// Manual CPU-side benchmark for the geometry preparation used by GPU 2D paths.
    ///
    /// Run with:
    /// `cargo test -p ghostengine --features gpu-wgpu benchmark_adaptive_intersection_sweep -- --ignored --nocapture`
    ///
    /// Reports end-to-end tessellation time and broad-phase candidate reduction.
    /// This does not measure GPU execution or claim a GPU speedup.
    #[test]
    #[ignore = "manual tessellation benchmark; run with --ignored --nocapture"]
    fn benchmark_adaptive_intersection_sweep() {
        use std::hint::black_box;
        use std::time::Instant;

        const WARMUP: usize = 5;
        const ITERATIONS: usize = 30;

        let sparse_y = FlattenedPath {
            subpaths: (0..256)
                .map(|index| {
                    let top = index as f32 * 2.0;
                    FlattenedSubpath {
                        points: vec![
                            Vector::new(0.0, top),
                            Vector::new(10.0, top + 0.1),
                            Vector::new(10.0, top + 0.2),
                        ],
                        closed: true,
                    }
                })
                .collect(),
        };
        let dense_y = FlattenedPath {
            subpaths: (0..64)
                .map(|index| {
                    let top = index as f32 * 0.0005;
                    FlattenedSubpath {
                        points: vec![
                            Vector::new(0.0, top),
                            Vector::new(10.0, top + 0.1),
                            Vector::new(10.0, top + 0.2),
                        ],
                        closed: true,
                    }
                })
                .collect(),
        };
        let star_points = (0..192)
            .map(|index| {
                let angle = index as f32 * 37.0 * core::f32::consts::TAU / 192.0;
                Vector::new(100.0 * angle.cos(), 100.0 * angle.sin())
            })
            .collect();
        let crossing_star = FlattenedPath {
            subpaths: vec![FlattenedSubpath {
                points: star_points,
                closed: true,
            }],
        };

        for (name, path) in [
            ("sparse Y intervals", sparse_y),
            ("dense Y intervals", dense_y),
            ("self-crossing star", crossing_star),
        ] {
            let mut scratch = TessellationScratch::default();
            let mut triangle_count = 0;
            for _ in 0..WARMUP {
                triangle_count = black_box(
                    scratch
                        .tessellate(&path, FillRule::EvenOdd)
                        .expect("benchmark geometry should tessellate")
                        .len(),
                );
            }

            let start = Instant::now();
            for _ in 0..ITERATIONS {
                triangle_count = black_box(
                    scratch
                        .tessellate(&path, FillRule::EvenOdd)
                        .expect("benchmark geometry should tessellate")
                        .len(),
                );
            }
            let elapsed = start.elapsed();
            let possible_pairs = scratch
                .edges
                .len()
                .saturating_mul(scratch.edges.len().saturating_sub(1))
                / 2;
            let candidate_ratio = if possible_pairs == 0 {
                0.0
            } else {
                scratch.intersection_candidate_checks as f64 / possible_pairs as f64
            };

            println!(
                "{name}: {:.3} us/iteration, {} edges, {} triangles, {} broad-phase candidates / {} possible pairs ({:.2}%), {} retained bytes",
                elapsed.as_secs_f64() * 1_000_000.0 / ITERATIONS as f64,
                scratch.edges.len(),
                triangle_count,
                scratch.intersection_candidate_checks,
                possible_pairs,
                candidate_ratio * 100.0,
                scratch.allocated_bytes(),
            );
        }
    }

}
