//! Ground sampling distances on the source CRS ellipsoid, without raster resampling.

use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use geographiclib_rs::{Geodesic, InverseGeodesic};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Gsd {
    pub x_m: f64,
    pub y_m: f64,
}

/// One worker-local coordinate transform and ellipsoid for the current scene.
#[derive(Debug)]
pub(crate) struct GsdCalculator {
    transform: CoordTransform,
    geodesic: Geodesic,
    angular_to_degrees: f64,
}

impl GsdCalculator {
    pub fn new(source: &SpatialRef) -> Result<Self, String> {
        let mut source = source.clone();
        if !source.is_geographic() && !source.is_projected() {
            return Err("GSD requires a geographic or projected source CRS".into());
        }
        source.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let mut geographic = source
            .geog_cs()
            .map_err(|e| format!("GSD source geographic CRS: {e}"))?;
        geographic.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let a = geographic
            .semi_major()
            .map_err(|e| format!("GSD ellipsoid semi-major axis: {e}"))?;
        let b = geographic
            .semi_minor()
            .map_err(|e| format!("GSD ellipsoid semi-minor axis: {e}"))?;
        let angular_to_degrees = geographic.angular_units().to_degrees();
        if !a.is_finite()
            || !b.is_finite()
            || a <= 0.0
            || b <= 0.0
            || !angular_to_degrees.is_finite()
            || angular_to_degrees <= 0.0
        {
            return Err("invalid GSD ellipsoid or angular units".into());
        }
        let transform = CoordTransform::new(&source, &geographic)
            .map_err(|e| format!("create GSD coordinate transform: {e}"))?;
        Ok(Self {
            transform,
            geodesic: Geodesic::new(a, (a - b) / a),
            angular_to_degrees,
        })
    }

    /// `center` uses continuous pixel coordinates measured from the outer corner.
    /// Each endpoint pair spans one column or row, symmetrically about that center.
    pub fn at_center(&self, gt: [f64; 6], center: [f64; 2]) -> Result<Gsd, String> {
        if gt.iter().chain(center.iter()).any(|v| !v.is_finite())
            || gt[1] * gt[5] - gt[2] * gt[4] == 0.0
        {
            return Err("invalid or degenerate GSD affine transform".into());
        }
        let [column, row] = center;
        let pixels = [
            [column - 0.5, row],
            [column + 0.5, row],
            [column, row - 0.5],
            [column, row + 0.5],
        ];
        let mut lon = pixels.map(|[x, y]| gt[0] + x * gt[1] + y * gt[2]);
        let mut lat = pixels.map(|[x, y]| gt[3] + x * gt[4] + y * gt[5]);
        self.transform
            .transform_coords(&mut lon, &mut lat, &mut [])
            .map_err(|e| format!("transform GSD sample points: {e}"))?;
        for index in 0..4 {
            lon[index] *= self.angular_to_degrees;
            lat[index] *= self.angular_to_degrees;
            if !lon[index].is_finite() || !lat[index].is_finite() || lat[index].abs() > 90.0 {
                return Err("invalid GSD geographic sample point".into());
            }
        }
        let x_m: f64 = self.geodesic.inverse(lat[0], lon[0], lat[1], lon[1]);
        let y_m: f64 = self.geodesic.inverse(lat[2], lon[2], lat[3], lon[3]);
        if !x_m.is_finite() || !y_m.is_finite() || x_m <= 0.0 || y_m <= 0.0 {
            return Err("GSD distances must be finite and positive".into());
        }
        Ok(Gsd { x_m, y_m })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY_CGCS2000: &str = r#"GEOGCS["GCS_CGCS_2000",DATUM["D_2000",SPHEROID["S_2000",6378137,298.257222101],TOWGS84[0,0,0,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#;

    fn close(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() < tolerance,
            "actual={actual}, expected={expected}, tolerance={tolerance}"
        );
    }

    #[test]
    fn cgcs2000_wkts_match_ellipsoid_curvature_and_vary_with_latitude() {
        let canonical = GsdCalculator::new(&SpatialRef::from_epsg(4490).unwrap()).unwrap();
        let legacy = GsdCalculator::new(&SpatialRef::from_wkt(LEGACY_CGCS2000).unwrap()).unwrap();
        let mut previous_x = f64::INFINITY;
        for latitude in [38.5_f64, 40.0, 40.8, 41.0] {
            let gt = [108.0, 8e-6, 0.0, latitude, 0.0, -8e-6];
            let gsd = canonical.at_center(gt, [0.0, 0.0]).unwrap();
            let other = legacy.at_center(gt, [0.0, 0.0]).unwrap();
            close(gsd.x_m, other.x_m, 1e-8);
            close(gsd.y_m, other.y_m, 1e-8);
            // Independent local curvature formula; its one-pixel approximation
            // differs from the geodesic by far less than one micrometre here.
            let a = 6_378_137.0;
            let f = 1.0 / 298.257_222_101;
            let e2 = f * (2.0 - f);
            let phi = latitude.to_radians();
            let d = 1.0 - e2 * phi.sin().powi(2);
            let step = 8e-6_f64.to_radians();
            close(gsd.x_m, a / d.sqrt() * phi.cos() * step, 1e-6);
            close(gsd.y_m, a * (1.0 - e2) / d.powf(1.5) * step, 1e-6);
            assert!(gsd.x_m < previous_x);
            previous_x = gsd.x_m;
        }
    }

    #[test]
    fn rotated_geographic_grid_uses_full_affine_and_patch_location() {
        let calc = GsdCalculator::new(&SpatialRef::from_epsg(4490).unwrap()).unwrap();
        let gt = [108.0, 6e-6, 3e-6, 41.0, 4e-6, -7e-6];
        let first = calc.at_center(gt, [256.0, 256.0]).unwrap();
        let second = calc.at_center(gt, [256.0, 30_256.0]).unwrap();
        assert!(second.x_m > first.x_m);
        let mut shifted = gt;
        shifted[0] += 512.0 * gt[1] + 1024.0 * gt[2];
        shifted[3] += 512.0 * gt[4] + 1024.0 * gt[5];
        let source = calc.at_center(gt, [768.0, 1280.0]).unwrap();
        let patch = calc.at_center(shifted, [256.0, 256.0]).unwrap();
        close(source.x_m, patch.x_m, 1e-7);
        close(source.y_m, patch.y_m, 1e-7);
        let geod = Geodesic::new(6_378_137.0, 1.0 / 298.257_222_101);
        let longitude = gt[0] + 256.0 * (gt[1] + gt[2]);
        let latitude = gt[3] + 256.0 * (gt[4] + gt[5]);
        let expected: f64 = geod.inverse(
            latitude - gt[4] / 2.0,
            longitude - gt[1] / 2.0,
            latitude + gt[4] / 2.0,
            longitude + gt[1] / 2.0,
        );
        close(first.x_m, expected, 1e-7);
    }

    #[test]
    fn projected_spacing_includes_scale_factor_and_non_metre_units() {
        let metre = SpatialRef::from_definition(
            "+proj=tmerc +lat_0=0 +lon_0=108 +k=0.9996 +x_0=0 +y_0=0 +ellps=GRS80 +units=m +type=crs",
        ).unwrap();
        let feet = SpatialRef::from_definition(
            "+proj=tmerc +lat_0=0 +lon_0=108 +k=0.9996 +x_0=0 +y_0=0 +ellps=GRS80 +units=ft +type=crs",
        ).unwrap();
        let m = GsdCalculator::new(&metre).unwrap();
        let ft = GsdCalculator::new(&feet).unwrap();
        let gt = [0.0, 0.6, 0.3, 0.0, 0.8, -0.4];
        let actual = m.at_center(gt, [0.0, 0.0]).unwrap();
        close(actual.x_m, 1.0 / 0.9996, 1e-7);
        close(actual.y_m, 0.5 / 0.9996, 1e-7);
        let equivalent = ft.at_center(gt.map(|v| v / 0.3048), [0.0, 0.0]).unwrap();
        close(actual.x_m, equivalent.x_m, 1e-7);
        close(actual.y_m, equivalent.y_m, 1e-7);
    }

    #[test]
    fn non_degree_angular_units_and_non_wgs84_ellipsoid_are_used() {
        let sphere = SpatialRef::from_wkt(
            r#"GEOGCS["sphere grads",DATUM["sphere",SPHEROID["sphere",6371000,0]],PRIMEM["Greenwich",0],UNIT["grad",0.015707963267948967]]"#,
        ).unwrap();
        let calc = GsdCalculator::new(&sphere).unwrap();
        let gsd = calc
            .at_center([0.0, 1e-5, 0.0, 0.0, 0.0, -2e-5], [0.0, 0.0])
            .unwrap();
        close(
            gsd.x_m,
            6_371_000.0 * 1e-5 * std::f64::consts::PI / 200.0,
            1e-7,
        );
        close(gsd.y_m, gsd.x_m * 2.0, 1e-7);
    }

    #[test]
    fn invalid_geometry_and_unsupported_crs_fail() {
        let calc = GsdCalculator::new(&SpatialRef::from_epsg(4490).unwrap()).unwrap();
        for gt in [
            [0.0; 6],
            [0.0, f64::NAN, 0.0, 40.0, 0.0, -8e-6],
            [0.0, 8e-6, 0.0, 100.0, 0.0, -8e-6],
            [0.0, 8e-6, 0.0, 90.0, 0.0, -8e-6],
        ] {
            assert!(calc.at_center(gt, [0.0, 0.0]).is_err(), "{gt:?}");
        }
        let gt = [108.0, 8e-6, 0.0, 40.0, 0.0, -8e-6];
        assert!(calc.at_center(gt, [f64::INFINITY, 0.0]).is_err());
        let local = SpatialRef::from_wkt(r#"LOCAL_CS["local",UNIT["metre",1]]"#).unwrap();
        assert!(GsdCalculator::new(&local).is_err());
    }
}
