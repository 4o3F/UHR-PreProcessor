//! Manifest GSD, independent read-back, and registered-output schema migration.

use super::{Fixture, fs};
use arrow_array::{Array, Float64Array, RecordBatch, StringArray, UInt32Array};
use gdal::{Dataset, DatasetOptions, GdalOpenFlags, raster::Buffer, spatial_ref::SpatialRef};
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use std::{collections::BTreeMap, path::Path, sync::Arc, time::SystemTime};

const LEGACY_CGCS2000: &str = r#"GEOGCS["GCS_CGCS_2000",DATUM["D_2000",SPHEROID["S_2000",6378137,298.257222101],TOWGS84[0,0,0,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AXIS["Latitude",NORTH],AXIS["Longitude",EAST]]"#;

fn success(fixture: &Fixture, command: &str) {
    let output = fixture.run(command);
    assert!(
        output.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

fn batches(path: &Path) -> Vec<RecordBatch> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(path).unwrap()).unwrap();
    let schema = builder.schema().clone();
    // Parquet's batch reader omits file-level schema metadata on returned batches.
    builder
        .build()
        .unwrap()
        .map(|batch| {
            RecordBatch::try_new(schema.clone(), batch.unwrap().columns().to_vec()).unwrap()
        })
        .collect()
}

fn write_batch(path: &Path, batch: &RecordBatch) {
    let mut writer =
        ArrowWriter::try_new(fs::File::create(path).unwrap(), batch.schema(), None).unwrap();
    writer.write(batch).unwrap();
    writer.close().unwrap();
}

fn reject_bad_gsd(fixture: &Fixture, path: &Path, batch: &RecordBatch, row: usize) {
    for name in ["gsd_x_m", "gsd_y_m"] {
        let old = batch
            .column_by_name(name)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, old.value(row) + 0.01] {
            let mut values = old.values().to_vec();
            values[row] = invalid;
            let mut columns = batch.columns().to_vec();
            columns[batch.schema().index_of(name).unwrap()] = Arc::new(Float64Array::from(values));
            let changed = RecordBatch::try_new(batch.schema(), columns).unwrap();
            write_batch(path, &changed);
            let output = fixture.run("validate-base");
            assert!(!output.status.success(), "{name}={invalid} must fail");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("manifest GSD mismatch"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

fn float(batch: &RecordBatch, name: &str, row: usize) -> f64 {
    let values = batch
        .column_by_name(name)
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert!(!values.is_null(row), "{name} must be present");
    values.value(row)
}

fn text<'a>(batch: &'a RecordBatch, name: &str) -> &'a StringArray {
    batch
        .column_by_name(name)
        .unwrap()
        .as_any()
        .downcast_ref()
        .unwrap()
}

fn pixels(batch: &RecordBatch, name: &str, row: usize) -> u32 {
    batch
        .column_by_name(name)
        .unwrap()
        .as_any()
        .downcast_ref::<UInt32Array>()
        .unwrap()
        .value(row)
}

fn snapshot_pairs(root: &Path, batch: &RecordBatch) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
    let mut result = BTreeMap::new();
    for name in ["image_path", "label_path"] {
        let paths = text(batch, name);
        for row in 0..batch.num_rows() {
            if paths.is_null(row) {
                continue;
            }
            let path = root.join(paths.value(row));
            result.insert(
                paths.value(row).to_owned(),
                (
                    fs::read(&path).unwrap(),
                    fs::metadata(&path).unwrap().modified().unwrap(),
                ),
            );
        }
    }
    result
}

#[test]
fn geographic_gsd_matches_local_curvature_and_survives_parallel_recovery_without_pixel_changes() {
    for legacy in [false, true] {
        let fixture = Fixture::with_size(64);
        let policy = fixture.configure_small_patches().replace(
            "[spatial]\n", "[spatial]\nplanning_crs = \"+proj=tmerc +lat_0=40.8 +lon_0=108 +ellps=GRS80 +units=m\"\n",
        );
        fs::write(fixture.0.join("config.toml"), &policy).unwrap();
        fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
        let source_path = fixture.0.join("images/scene.tif");
        let mut source = Dataset::open_ex(
            &source_path,
            DatasetOptions {
                open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        let gt = [108.0, 8e-6, 0.0, 40.8, 0.0, -8e-6];
        source.set_geo_transform(&gt).unwrap();
        let crs = if legacy {
            SpatialRef::from_wkt(LEGACY_CGCS2000).unwrap()
        } else {
            SpatialRef::from_epsg(4490).unwrap()
        };
        source.set_spatial_ref(&crs).unwrap();
        let mut values = vec![100u16; 64 * 64];
        for y in 0..8 {
            for x in 0..8 {
                values[y * 64 + x] = 0;
            }
        }
        for band in 1..=3 {
            let mut band = source.rasterband(band).unwrap();
            band.set_no_data_value(Some(0.0)).unwrap();
            band.write((0, 0), (64, 64), &mut Buffer::new((64, 64), values.clone()))
                .unwrap();
        }
        drop(source);
        let source_bytes = fs::read(&source_path).unwrap();
        success(&fixture, "run");
        let root = fixture.0.join("output");
        let path = root.join("metadata/manifest.parquet");
        let all = batches(&path);
        assert_eq!(all.len(), 1);
        let batch = &all[0];
        let schema = batch.schema();
        assert_eq!(schema.metadata()["uhr.manifest.schema_version"], "2");
        assert_eq!(
            schema.metadata()["uhr.gsd.method"],
            "ellipsoidal_geodesic_at_patch_center"
        );
        assert_eq!(schema.metadata()["uhr.gsd.algorithm_version"], "1");
        assert_eq!(schema.metadata()["uhr.gsd.unit"], "m/pixel");
        for name in ["gsd_x_m", "gsd_y_m"] {
            assert!(!schema.field_with_name(name).unwrap().is_nullable());
        }
        let mut rejected = 0;
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let source = Dataset::open(&source_path).unwrap();
        for row in 0..batch.num_rows() {
            let x = pixels(batch, "pixel_x", row);
            let y = pixels(batch, "pixel_y", row);
            let latitude = gt[3] + (f64::from(y) + 4.0) * gt[5];
            let phi = latitude.to_radians();
            let a = 6_378_137.0;
            let f = 1.0 / 298.257_222_101;
            let e2 = f * (2.0 - f);
            let d = 1.0 - e2 * phi.sin().powi(2);
            let expected_x = a / d.sqrt() * phi.cos() * 8e-6_f64.to_radians();
            let expected_y = a * (1.0 - e2) / d.powf(1.5) * 8e-6_f64.to_radians();
            let gx = float(batch, "gsd_x_m", row);
            let gy = float(batch, "gsd_y_m", row);
            assert!(
                (gx - expected_x).abs() < 1e-6,
                "row {row}: {gx} != {expected_x}"
            );
            assert!(
                (gy - expected_y).abs() < 1e-6,
                "row {row}: {gy} != {expected_y}"
            );
            min_x = min_x.min(gx);
            max_x = max_x.max(gx);
            if text(batch, "status").value(row) == "REJECTED" {
                rejected += 1;
                assert_eq!((x, y), (0, 0));
                continue;
            }
            let patch = Dataset::open(root.join(text(batch, "image_path").value(row))).unwrap();
            assert_eq!(patch.spatial_ref().unwrap(), source.spatial_ref().unwrap());
            for band in 1..=3 {
                let original = source
                    .rasterband(band)
                    .unwrap()
                    .read_as::<u16>((x as isize, y as isize), (8, 8), (8, 8), None)
                    .unwrap();
                let actual = patch
                    .rasterband(band)
                    .unwrap()
                    .read_as::<u16>((0, 0), (8, 8), (8, 8), None)
                    .unwrap();
                assert_eq!(actual.data(), original.data());
            }
        }
        assert_eq!(rejected, 1);
        assert!(max_x - min_x > 1e-6, "GSD must use each patch's latitude");
        let pairs = snapshot_pairs(&root, batch);
        let manifest = fs::read(&path).unwrap();
        if !legacy {
            let rejected_row = (0..batch.num_rows())
                .find(|row| text(batch, "status").value(*row) == "REJECTED")
                .unwrap();
            reject_bad_gsd(&fixture, &path, batch, rejected_row);
            fs::write(&path, &manifest).unwrap();
        }
        let plan = fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
        let stats = fs::read(root.join("metadata/training_stats.json")).unwrap();
        fs::write(
            fixture.0.join("config.toml"),
            format!("{policy}\n[performance]\nworkers=4\n"),
        )
        .unwrap();
        success(&fixture, "extract");
        success(&fixture, "validate-base");
        assert_eq!(fs::read(&path).unwrap(), manifest);
        assert_eq!(snapshot_pairs(&root, batch), pairs);
        assert_eq!(
            fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
            plan
        );
        assert_eq!(
            fs::read(root.join("metadata/training_stats.json")).unwrap(),
            stats
        );
        assert_eq!(fs::read(&source_path).unwrap(), source_bytes);
    }
}

#[test]
fn validator_rejects_tampered_gsd_and_legacy_manifest_is_rebuilt_without_rewriting_tiffs() {
    let fixture = super::recovery_fixture();
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    let root = fixture.0.join("output");
    let path = root.join("metadata/manifest.parquet");
    let all = batches(&path);
    assert_eq!(all.len(), 1);
    let batch = &all[0];
    let pairs = snapshot_pairs(&root, batch);
    let original = fs::read(&path).unwrap();
    reject_bad_gsd(&fixture, &path, batch, 0);
    let mut metadata = batch.schema().metadata().clone();
    metadata.insert("uhr.gsd.method", "projected_grid_spacing");
    let schema = Arc::new(batch.schema().as_ref().clone().with_metadata(metadata));
    let changed = RecordBatch::try_new(schema, batch.columns().to_vec()).unwrap();
    write_batch(&path, &changed);
    let output = fixture.run("validate-base");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("manifest schema mismatch"));
    let indices = batch
        .schema()
        .fields()
        .iter()
        .enumerate()
        .filter_map(|(i, f)| (!matches!(f.name().as_str(), "gsd_x_m" | "gsd_y_m")).then_some(i))
        .collect::<Vec<_>>();
    let legacy = batch.project(&indices).unwrap();
    let schema = Arc::new(
        legacy
            .schema()
            .as_ref()
            .clone()
            .with_metadata(arrow_schema::Metadata::default()),
    );
    let legacy = RecordBatch::try_new(schema, legacy.columns().to_vec()).unwrap();
    write_batch(&path, &legacy);
    let output = fixture.run("validate-base");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("manifest schema mismatch"));
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(snapshot_pairs(&root, batch), pairs);
}
