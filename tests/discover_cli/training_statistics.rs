use super::*;
use gdal::{Dataset, raster::Buffer};
use serde_json::json;
use uhr_preprocessor::split_plan::{ExtractionTask, Split};

fn success(fixture: &Fixture, command: &str) {
    let output = fixture.run(command);
    assert!(
        output.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture(all_invalid: bool) -> (Fixture, String) {
    let fixture = Fixture::with_size(128);
    let mut labels = Vec::with_capacity(128 * 128 * 3);
    for i in 0..128 * 128 {
        labels.extend(if i % 2 == 0 { [0, 0, 0] } else { [255, 0, 0] });
    }
    fixture.write_label_with_size(128, &labels);
    let policy = fixture.configure_small_patches();
    let policy =
        format!("{policy}\n[training_statistics]\nband_names=[\"red\",\"nir\",\"swir\"]\n");
    let policy = if all_invalid {
        policy.replace("max_nodata_ratio = 0.1", "max_nodata_ratio = 1.0")
    } else {
        policy
    };
    fs::write(fixture.0.join("config.toml"), &policy).unwrap();
    let mut image = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type::<f32, _>(fixture.0.join("images/scene.tif"), 128, 128, 3)
        .unwrap();
    image
        .set_geo_transform(&[500000., 1., 0., 1000000., 0., -1.])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    for index in 1..=3 {
        let pixels: Vec<f32> = (0..128 * 128)
            .map(|i| {
                let x = i % 128;
                let y = i / 128;
                let local = (y % 8) * 8 + x % 8;
                let value = local as f32 + (x / 32) as f32 * 1000.;
                if all_invalid || (x / 8 == 1 && y / 8 == 1) {
                    -9999.
                } else {
                    match (index, local) {
                        (1, 0) => -9999.,
                        (1, 2) => f32::INFINITY,
                        (3, 1) => f32::NAN,
                        (1, _) => value,
                        (2, _) => 7.,
                        _ => -value,
                    }
                }
            })
            .collect();
        let mut band = image.rasterband(index).unwrap();
        band.set_no_data_value(Some(-9999.)).unwrap();
        // Stored values, not physical scale/offset values, define the statistics.
        band.set_scale(0.5).unwrap();
        band.set_offset(12.).unwrap();
        band.write((0, 0), (128, 128), &mut Buffer::new((128, 128), pixels))
            .unwrap();
    }
    image.rasterband(1).unwrap().create_mask_band(true).unwrap();
    let masks: Vec<u8> = (0..128 * 128)
        .map(|i| {
            let local = ((i / 128) % 8) * 8 + (i % 128) % 8;
            if local == 3 { 0 } else { 255 }
        })
        .collect();
    image
        .rasterband(1)
        .unwrap()
        .open_mask_band()
        .unwrap()
        .write((0, 0), (128, 128), &mut Buffer::new((128, 128), masks))
        .unwrap();
    image.close().unwrap();
    (fixture, policy)
}

fn report(fixture: &Fixture) -> Value {
    serde_json::from_slice(
        &fs::read(fixture.0.join("output/metadata/training_stats.json")).unwrap(),
    )
    .unwrap()
}

#[test]
fn train_statistics_match_independent_pixels_across_workers_recovery_and_tampering() {
    let (fixture, policy) = fixture(false);
    success(&fixture, "dry-run");
    assert!(!fixture.0.join("output").exists());
    let dry: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap())
            .unwrap();
    assert_eq!(dry["training_statistics"]["status"], "not_computed");
    let tasks: Vec<ExtractionTask> = recovery_tasks(&fixture);
    let mut baseline = None;
    for workers in [1, 2, 4] {
        fs::write(
            fixture.0.join("config.toml"),
            format!("{policy}\n[performance]\nworkers={workers}\n"),
        )
        .unwrap();
        success(&fixture, "extract");
        success(&fixture, "validate-base");
        let stats_path = fixture.0.join("output/metadata/training_stats.json");
        let bytes = fs::read(&stats_path).unwrap();
        if let Some(baseline) = &baseline {
            assert_eq!(&bytes, baseline);
        } else {
            baseline = Some(bytes.clone());
        }
        let actual = report(&fixture);
        let manifest = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(fixture.0.join("output/metadata/manifest.parquet")).unwrap(),
        )
        .unwrap()
        .build()
        .unwrap();
        let mut expected = Vec::new();
        let mut train_patches = 0u64;
        let mut rejected_train = 0;
        let mut val_test_means = Vec::new();
        for batch in manifest {
            use arrow_array::{Array, StringArray};
            let batch = batch.unwrap();
            let ids = batch
                .column_by_name("patch_id")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let statuses = batch
                .column_by_name("status")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                let task = tasks.iter().find(|t| t.patch_id == ids.value(row)).unwrap();
                if statuses.value(row) == "REJECTED" {
                    if task.split == Split::Train {
                        rejected_train += 1;
                    }
                    continue;
                }
                if task.split != Split::Train {
                    val_test_means.push(33.5 + (task.pixel_x / 32) as f64 * 1000.);
                    continue;
                }
                train_patches += 1;
                // Every delivered window has the same four excluded positions:
                // band nodata, NaN, infinity, and the explicit dataset mask.
                for i in 4..64 {
                    expected.push(i as f64 + (task.pixel_x / 32) as f64 * 1000.);
                }
            }
        }
        assert!(train_patches > 0 && rejected_train > 0 && !val_test_means.is_empty());
        let mean = expected.iter().sum::<f64>() / expected.len() as f64;
        let variance =
            expected.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / expected.len() as f64;
        let global = &actual["global_train"];
        assert_eq!(global["patch_count"], train_patches);
        assert_eq!(global["valid_pixel_count"], train_patches * 60);
        assert_eq!(global["excluded_pixel_count"], train_patches * 4);
        assert_eq!(
            global["class_histogram"],
            json!([train_patches * 30, train_patches * 30])
        );
        assert!((global["bands"][0]["mean"].as_f64().unwrap() - mean).abs() < 1e-10);
        assert!((global["bands"][0]["std"].as_f64().unwrap() - variance.sqrt()).abs() < 1e-10);
        assert_eq!(global["bands"][1]["mean"], 7.);
        assert_eq!(global["bands"][1]["std"], 0.);
        assert_eq!(global["bands"][1]["normalization_available"], false);
        assert!((global["bands"][2]["mean"].as_f64().unwrap() + mean).abs() < 1e-10);
        assert_eq!(actual["scale_offset_applied"], false);
        assert_eq!(actual["band_names"], json!(["red", "nir", "swir"]));
        assert_ne!(
            val_test_means.iter().sum::<f64>() / val_test_means.len() as f64,
            mean
        );

        let first = tasks
            .iter()
            .find(|t| {
                t.split == Split::Train
                    && fixture.0.join("output").join(&t.output_image_path).exists()
            })
            .unwrap();
        let path = fixture.0.join("output").join(&first.output_image_path);
        let when = fs::metadata(&path).unwrap().modified().unwrap();
        // An old registered dataset without statistics is upgraded by verification,
        // not by rewriting its already valid pixel pairs.
        fs::remove_file(&stats_path).unwrap();
        assert!(!fixture.run("validate-base").status.success());
        success(&fixture, "extract");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), when);
        assert_eq!(fs::read(&stats_path).unwrap(), bytes);
        success(&fixture, "validate-base");
        for field in ["mean", "std", "count"] {
            let mut changed = actual.clone();
            changed["global_train"]["bands"][0][field] = if field == "count" {
                json!(0)
            } else if field == "mean" {
                let mean = global["bands"][0]["mean"].as_f64().unwrap();
                json!(f64::from_bits(mean.to_bits() + 1))
            } else {
                json!(12345.)
            };
            fs::write(&stats_path, serde_json::to_vec(&changed).unwrap()).unwrap();
            let failed = fixture.run("validate-base");
            assert!(!failed.status.success());
            assert!(String::from_utf8_lossy(&failed.stderr).contains("training_stats.json"));
        }
        fs::write(&stats_path, &bytes).unwrap();
        let connection = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
        let registered: i64 = connection
            .query_row(
                "SELECT count(*) FROM artifacts WHERE name='training_stats.json'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(registered > 0);
        fs::remove_dir_all(fixture.0.join("output")).unwrap();
    }
}

#[test]
fn shared_layout_merges_scenes_and_val_test_changes_do_not_affect_fitted_parameters() {
    let (fixture, policy) = fixture(false);
    for suffix in ["tif", "tif.msk"] {
        fs::copy(
            fixture.0.join(format!("images/scene.{suffix}")),
            fixture.0.join(format!("images/second.{suffix}")),
        )
        .unwrap();
    }
    fs::copy(
        fixture.0.join("labels/scene.png"),
        fixture.0.join("labels/second.png"),
    )
    .unwrap();
    let mut second = Dataset::open_ex(
        fixture.0.join("images/second.tif"),
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )
    .unwrap();
    second
        .set_geo_transform(&[500256., 1., 0., 1000000., 0., -1.])
        .unwrap();
    let mut band = second.rasterband(2).unwrap();
    band.write(
        (0, 0),
        (128, 128),
        &mut Buffer::new((128, 128), vec![107f32; 128 * 128]),
    )
    .unwrap();
    second.close().unwrap();
    success(&fixture, "run");
    let original = report(&fixture);
    let scenes = original["per_scene"].as_object().unwrap();
    assert_eq!(scenes.len(), 2);
    let global = &original["global_train"];
    let total = scenes
        .values()
        .map(|s| s["valid_pixel_count"].as_u64().unwrap())
        .sum::<u64>();
    assert_eq!(global["valid_pixel_count"], total);
    let mean = scenes
        .values()
        .map(|s| {
            s["bands"][1]["mean"].as_f64().unwrap()
                * s["valid_pixel_count"].as_u64().unwrap() as f64
        })
        .sum::<f64>()
        / total as f64;
    let variance = scenes
        .values()
        .map(|s| {
            let band = &s["bands"][1];
            (band["std"].as_f64().unwrap().powi(2)
                + (band["mean"].as_f64().unwrap() - mean).powi(2))
                * s["valid_pixel_count"].as_u64().unwrap() as f64
        })
        .sum::<f64>()
        / total as f64;
    assert!((global["bands"][1]["mean"].as_f64().unwrap() - mean).abs() < 1e-10);
    assert!((global["bands"][1]["std"].as_f64().unwrap() - variance.sqrt()).abs() < 1e-10);
    assert!(global["bands"][1]["std"].as_f64().unwrap() > 0.);

    let tasks = recovery_tasks(&fixture);
    for task in tasks.iter().filter(|t| t.split != Split::Train) {
        let source = Dataset::open_ex(
            fixture.0.join(format!("images/{}.tif", task.scene_id)),
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
                ..Default::default()
            },
        )
        .unwrap();
        for index in 1..=3 {
            source
                .rasterband(index)
                .unwrap()
                .write(
                    (task.pixel_x as isize, task.pixel_y as isize),
                    (8, 8),
                    &mut Buffer::new((8, 8), vec![55555f32; 64]),
                )
                .unwrap();
        }
        source.close().unwrap();
    }
    // The previous dataset is preserved. Changed source identity requires fresh
    // work/output paths instead of adopting its registered checkpoint.
    let fresh = format!(
        "{}\n[work]\nroot=\".work-fresh\"\n",
        policy.replace("root = \"output\"", "root = \"output-fresh\"")
    );
    fs::write(fixture.0.join("config.toml"), fresh).unwrap();
    success(&fixture, "run");
    let after: Value = serde_json::from_slice(
        &fs::read(fixture.0.join("output-fresh/metadata/training_stats.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(after["global_train"], original["global_train"]);
    for (name, scene) in scenes {
        assert_eq!(after["per_scene"][name]["bands"], scene["bands"]);
        assert_eq!(
            after["per_scene"][name]["class_histogram"],
            scene["class_histogram"]
        );
    }
}

#[test]
fn empty_effective_training_pixels_have_null_statistics_not_nan_or_fake_defaults() {
    let (fixture, _) = fixture(true);
    success(&fixture, "run");
    let actual = report(&fixture);
    assert!(actual["global_train"]["patch_count"].as_u64().unwrap() > 0);
    assert_eq!(actual["global_train"]["valid_pixel_count"], 0);
    assert_eq!(actual["global_train"]["class_histogram"], json!([0, 0]));
    for band in actual["global_train"]["bands"].as_array().unwrap() {
        for field in ["mean", "std", "min", "max", "constant"] {
            assert!(band[field].is_null());
        }
        assert_eq!(band["normalization_available"], false);
    }
}

#[test]
fn declared_layout_mismatch_fails_before_label_preparation() {
    let (fixture, policy) = fixture(false);
    fs::write(
        fixture.0.join("config.toml"),
        policy.replace("[\"red\",\"nir\",\"swir\"]", "[\"red\",\"nir\"]"),
    )
    .unwrap();
    success(&fixture, "check-config");
    let failed = fixture.run("run");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("band_names declares"));
    assert!(!fixture.0.join(".work/labels").exists());
    assert!(!fixture.0.join("output").exists());
}

#[test]
fn dataset_nodata_tuple_is_preserved_and_excluded_from_training_statistics() {
    use gdal::Metadata;
    let fixture = Fixture::with_size(128);
    fixture.configure_small_patches();
    fixture.write_label_with_size(128, &[255, 0, 0].repeat(128 * 128));
    let mut image = Dataset::open_ex(
        fixture.0.join("images/scene.tif"),
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )
    .unwrap();
    for index in 1..=3 {
        let values: Vec<u16> = (0..128 * 128)
            .map(|i| if i % 8 == 0 { 9 } else { 100 + index as u16 })
            .collect();
        image
            .rasterband(index)
            .unwrap()
            .write((0, 0), (128, 128), &mut Buffer::new((128, 128), values))
            .unwrap();
    }
    image
        .set_metadata_item("NODATA_VALUES", "9 9 9", "")
        .unwrap();
    image.close().unwrap();
    // One eighth of each patch is invalid, but this explicit policy accepts it.
    let policy = fs::read_to_string(fixture.0.join("config.toml"))
        .unwrap()
        .replace("max_nodata_ratio = 0.1", "max_nodata_ratio = 0.2");
    fs::write(fixture.0.join("config.toml"), policy).unwrap();
    success(&fixture, "run");
    let actual = report(&fixture);
    let scene = &actual["per_scene"]["scene"];
    let patches = scene["patch_count"].as_u64().unwrap();
    assert_eq!(scene["valid_pixel_count"], patches * 56);
    assert_eq!(scene["excluded_pixel_count"], patches * 8);
    for (i, band) in scene["bands"].as_array().unwrap().iter().enumerate() {
        assert_eq!(band["mean"], (101 + i) as f64);
        assert_eq!(band["std"], 0.);
    }
    for task in recovery_tasks(&fixture) {
        let image = Dataset::open(fixture.0.join("output").join(task.output_image_path)).unwrap();
        assert_eq!(
            image.metadata_item("NODATA_VALUES", "").as_deref(),
            Some("9 9 9")
        );
    }
    success(&fixture, "extract");
    success(&fixture, "validate-base");
    assert_eq!(report(&fixture), actual);
}

#[test]
fn no_declared_layout_keeps_scene_statistics_but_does_not_invent_global_channels() {
    let (fixture, policy) = fixture(false);
    let policy = policy.replace(
        "\n[training_statistics]\nband_names=[\"red\",\"nir\",\"swir\"]\n",
        "",
    );
    fs::write(fixture.0.join("config.toml"), policy).unwrap();
    success(&fixture, "run");
    let actual = report(&fixture);
    assert!(actual["global_train"].is_null());
    assert!(actual["band_names"].is_null());
    assert_eq!(
        actual["per_scene"]["scene"]["band_dtypes"],
        json!(["Float32", "Float32", "Float32"])
    );
    assert!(
        actual["per_scene"]["scene"]["bands"][0]["count"]
            .as_u64()
            .unwrap()
            > 0
    );
    let image = Dataset::open(fixture.0.join("images/scene.tif")).unwrap();
    assert_eq!(image.raster_count(), 3);
}
