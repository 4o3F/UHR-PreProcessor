//! Affine patch footprints. All coordinates remain in the source CRS here.

use gdal::spatial_ref::{CoordTransform, SpatialRef};
use geo::{Distance, Euclidean, Intersects, LineString, Polygon};

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BBox {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Footprint {
    pub corners: [Point; 4],
    pub bbox: BBox,
}

/// A potentially curved source edge represented in a projected metre CRS.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanningFootprint {
    pub vertices: Vec<Point>,
    pub bbox: BBox,
}

impl PlanningFootprint {
    fn from_vertices(vertices: Vec<Point>) -> Result<Self, String> {
        if vertices.len() < 4
            || vertices
                .iter()
                .any(|p| !p.x.is_finite() || !p.y.is_finite())
        {
            return Err("invalid planning footprint vertices".into());
        }
        let bbox = BBox {
            min_x: vertices.iter().map(|p| p.x).fold(f64::INFINITY, f64::min),
            min_y: vertices.iter().map(|p| p.y).fold(f64::INFINITY, f64::min),
            max_x: vertices
                .iter()
                .map(|p| p.x)
                .fold(f64::NEG_INFINITY, f64::max),
            max_y: vertices
                .iter()
                .map(|p| p.y)
                .fold(f64::NEG_INFINITY, f64::max),
        };
        Ok(Self { vertices, bbox })
    }

    pub fn intersects(&self, other: &Self) -> bool {
        if self.bbox.max_x < other.bbox.min_x
            || other.bbox.max_x < self.bbox.min_x
            || self.bbox.max_y < other.bbox.min_y
            || other.bbox.max_y < self.bbox.min_y
        {
            return false;
        }
        self.polygon().intersects(&other.polygon())
    }

    pub fn distance_meters(&self, other: &Self) -> f64 {
        Euclidean.distance(&self.polygon(), &other.polygon())
    }

    fn polygon(&self) -> Polygon<f64> {
        let mut coordinates: Vec<(f64, f64)> = self.vertices.iter().map(|p| (p.x, p.y)).collect();
        coordinates.push(coordinates[0]);
        Polygon::new(LineString::from(coordinates), vec![])
    }
}

/// Transform a footprint into the shared planning CRS. Transformed edges are
/// sampled and subdivided until midpoint deviation is at most 1 cm.
pub fn to_planning_footprint(
    native: &Footprint,
    source: &SpatialRef,
    target: &SpatialRef,
) -> Result<PlanningFootprint, String> {
    if source == target {
        return PlanningFootprint::from_vertices(native.corners.to_vec());
    }
    let transform =
        CoordTransform::new(source, target).map_err(|e| format!("create CRS transform: {e}"))?;
    let mut vertices = Vec::new();
    for edge in 0..4 {
        let start = native.corners[edge];
        let end = native.corners[(edge + 1) % 4];
        for segment in 0..16 {
            let t0 = f64::from(segment) / 16.0;
            let t1 = f64::from(segment + 1) / 16.0;
            let source_start = lerp(start, end, t0);
            let source_end = lerp(start, end, t1);
            let target_start = transform_point(&transform, source_start)?;
            let target_end = transform_point(&transform, source_end)?;
            if vertices.is_empty() {
                vertices.push(target_start);
            }
            subdivide(
                &transform,
                source_start,
                source_end,
                target_start,
                target_end,
                0,
                &mut vertices,
            )?;
        }
    }
    vertices.pop(); // Last point repeats the first point.
    PlanningFootprint::from_vertices(vertices)
}

fn lerp(a: Point, b: Point, fraction: f64) -> Point {
    Point {
        x: a.x + (b.x - a.x) * fraction,
        y: a.y + (b.y - a.y) * fraction,
    }
}

fn transform_point(transform: &CoordTransform, point: Point) -> Result<Point, String> {
    let mut x = [point.x];
    let mut y = [point.y];
    transform
        .transform_coords(&mut x, &mut y, &mut [])
        .map_err(|e| format!("transform footprint coordinate: {e}"))?;
    if !x[0].is_finite() || !y[0].is_finite() {
        return Err("transformed footprint has non-finite coordinate".into());
    }
    Ok(Point { x: x[0], y: y[0] })
}

fn subdivide(
    transform: &CoordTransform,
    source_start: Point,
    source_end: Point,
    target_start: Point,
    target_end: Point,
    depth: u8,
    vertices: &mut Vec<Point>,
) -> Result<(), String> {
    const TOLERANCE_METERS: f64 = 0.01;
    const MAX_DEPTH: u8 = 12;
    const MAX_VERTICES: usize = 4096;
    let source_mid = lerp(source_start, source_end, 0.5);
    let target_mid = transform_point(transform, source_mid)?;
    let chord_mid = lerp(target_start, target_end, 0.5);
    let deviation = (target_mid.x - chord_mid.x).hypot(target_mid.y - chord_mid.y);
    if deviation > TOLERANCE_METERS {
        if depth >= MAX_DEPTH || vertices.len() >= MAX_VERTICES {
            return Err("CRS transform curvature exceeds the 1 cm planning tolerance".into());
        }
        subdivide(
            transform,
            source_start,
            source_mid,
            target_start,
            target_mid,
            depth + 1,
            vertices,
        )?;
        subdivide(
            transform,
            source_mid,
            source_end,
            target_mid,
            target_end,
            depth + 1,
            vertices,
        )?;
    } else {
        if vertices.len() >= MAX_VERTICES {
            return Err("planning footprint exceeds vertex limit".into());
        }
        vertices.push(target_end);
    }
    Ok(())
}

impl Footprint {
    pub fn from_window(
        gt: [f64; 6],
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("footprint window must have positive dimensions".into());
        }
        if gt.iter().any(|value| !value.is_finite()) {
            return Err("non-finite GeoTransform".into());
        }
        let length_x = gt[1].hypot(gt[4]);
        let length_y = gt[2].hypot(gt[5]);
        let determinant = gt[1] * gt[5] - gt[2] * gt[4];
        if length_x == 0.0
            || length_y == 0.0
            || !determinant.is_finite()
            || determinant.abs() / length_x / length_y <= 1e-12
        {
            return Err("non-invertible GeoTransform".into());
        }
        let x0 = f64::from(x);
        let y0 = f64::from(y);
        let x1 = x0 + f64::from(width);
        let y1 = y0 + f64::from(height);
        let transform = |px: f64, py: f64| Point {
            x: gt[0] + px * gt[1] + py * gt[2],
            y: gt[3] + px * gt[4] + py * gt[5],
        };
        let corners = [
            transform(x0, y0),
            transform(x1, y0),
            transform(x1, y1),
            transform(x0, y1),
        ];
        if corners.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
            return Err("footprint coordinates overflow".into());
        }
        let bbox = BBox {
            min_x: corners.iter().map(|p| p.x).fold(f64::INFINITY, f64::min),
            min_y: corners.iter().map(|p| p.y).fold(f64::INFINITY, f64::min),
            max_x: corners
                .iter()
                .map(|p| p.x)
                .fold(f64::NEG_INFINITY, f64::max),
            max_y: corners
                .iter()
                .map(|p| p.y)
                .fold(f64::NEG_INFINITY, f64::max),
        };
        Ok(Self { corners, bbox })
    }

    /// Convex parallelogram intersection in a shared coordinate system.
    /// Touching boundaries count as intersection.
    pub fn intersects(&self, other: &Self) -> bool {
        if self.bbox.max_x < other.bbox.min_x
            || other.bbox.max_x < self.bbox.min_x
            || self.bbox.max_y < other.bbox.min_y
            || other.bbox.max_y < self.bbox.min_y
        {
            return false;
        }
        for polygon in [&self.corners, &other.corners] {
            for i in 0..4 {
                let start = polygon[i];
                let end = polygon[(i + 1) % 4];
                let axis = Point {
                    x: start.y - end.y,
                    y: end.x - start.x,
                };
                let (a_min, a_max) = project(&self.corners, axis);
                let (b_min, b_max) = project(&other.corners, axis);
                if a_max < b_min || b_max < a_min {
                    return false;
                }
            }
        }
        true
    }
}

fn project(corners: &[Point; 4], axis: Point) -> (f64, f64) {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for p in corners {
        let value = p.x * axis.x + p.y * axis.y;
        min = min.min(value);
        max = max.max(value);
    }
    (min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_footprint_uses_all_four_corners() {
        let f = Footprint::from_window([100.0, 2.0, 1.0, 200.0, -1.0, 2.0], 2, 3, 4, 5).unwrap();
        assert_eq!(f.corners[0], Point { x: 107.0, y: 204.0 });
        assert_eq!(f.corners[2], Point { x: 120.0, y: 210.0 });
        assert_eq!(
            f.bbox,
            BBox {
                min_x: 107.0,
                min_y: 200.0,
                max_x: 120.0,
                max_y: 214.0
            }
        );
    }

    #[test]
    fn overlap_separation_and_touching() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let a = Footprint::from_window(gt, 0, 0, 10, 10).unwrap();
        assert!(a.intersects(&Footprint::from_window(gt, 5, 5, 10, 10).unwrap()));
        assert!(a.intersects(&Footprint::from_window(gt, 10, 0, 10, 10).unwrap()));
        assert!(!a.intersects(&Footprint::from_window(gt, 11, 0, 10, 10).unwrap()));
        let rotated = Footprint::from_window([0.0, 1.0, 1.0, 0.0, -1.0, 1.0], 0, 0, 2, 2).unwrap();
        let within_bbox_not_polygon =
            Footprint::from_window([3.5, 0.1, 0.0, 1.5, 0.0, 0.1], 0, 0, 1, 1).unwrap();
        assert!(!rotated.intersects(&within_bbox_not_polygon));
    }

    #[test]
    fn invalid_transform_fails() {
        assert!(Footprint::from_window([0.0; 6], 0, 0, 10, 10).is_err());
        assert!(Footprint::from_window([0.0, 1.0, 2.0, 0.0, 2.0, 4.0], 0, 0, 10, 10).is_err());
        assert!(Footprint::from_window([f64::NAN, 1.0, 0.0, 0.0, 0.0, 1.0], 0, 0, 10, 10).is_err());
    }
}
