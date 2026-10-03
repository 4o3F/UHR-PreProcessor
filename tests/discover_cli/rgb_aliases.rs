//! Source-named regression tests for the many-RGB-to-one-class contract.
use super::{Fixture, Value, fs};
use uhr_preprocessor::{
    config::LoadedConfig, discovery::discover, label_cache::verified_cache_path,
};

const ICE_COLORS: [[u8; 3]; 6] = [
    [0, 255, 255],
    [0, 0, 255],
    [255, 255, 255],
    [255, 0, 255],
    [255, 255, 0],
    [255, 0, 0],
];
const ALIASES: &str = "[[0, 0, 255], [255, 255, 255], [255, 0, 255], [255, 255, 0], [255, 0, 0]]";
const REORDERED: &str = "[[255, 0, 0], [255, 255, 0], [255, 0, 255], [255, 255, 255], [0, 0, 255]]";

fn policy(fixture: &Fixture) -> String {
    let original = fixture.configure_small_patches();
    let template = include_str!("../../examples/gfice-three-class.toml");
    let classes = &template[template.find("[classes]").unwrap()..template.find("[patch]").unwrap()];
    let source = format!(
        "{}{}{}",
        &original[..original.find("[classes]").unwrap()],
        classes,
        &original[original.find("[patch]").unwrap()..]
    )
    .replace("min_valid_ratio = 0.5", "min_valid_ratio = 0.25");
    fs::write(fixture.0.join("config.toml"), &source).unwrap();
    source
}

fn rgb(x: usize, y: usize) -> [u8; 3] {
    let cell = (y % 8) * 8 + x % 8;
    match cell {
        0..48 => [0, 0, 0],
        48..50 => [0, 255, 0],
        _ => ICE_COLORS[(cell - 50) % 6],
    }
}

fn class(x: usize, y: usize) -> u8 {
    match (y % 8) * 8 + x % 8 {
        0..48 => 0,
        48..50 => 1,
        _ => 2,
    }
}

fn pixels(size: usize, rgba: bool) -> Vec<u8> {
    (0..size * size)
        .flat_map(|i| {
            let mut pixel = rgb(i % size, i / size).to_vec();
            if rgba {
                pixel.push([0, 1, 254, 255][(i % size + i / size) % 4]);
            }
            pixel
        })
        .collect()
}

fn write_plain(fixture: &Fixture, size: usize, rgba: bool) {
    let mut encoder = png::Encoder::new(
        fs::File::create(fixture.0.join("labels/scene.png")).unwrap(),
        size as u32,
        size as u32,
    );
    encoder.set_color(if rgba {
        png::ColorType::Rgba
    } else {
        png::ColorType::Rgb
    });
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels(size, rgba))
        .unwrap();
}

fn success(fixture: &Fixture, command: &str) -> std::process::Output {
    let result = fixture.run(command);
    assert!(
        result.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stdout.is_empty());
    result
}

fn json(fixture: &Fixture, path: &str) -> Value {
    serde_json::from_slice(&fs::read(fixture.0.join(path)).unwrap()).unwrap()
}

#[test]
fn prepare_labels_maps_all_eight_rgb_colors_in_plain_and_adam7_rgb_and_rgba() {
    let fixture = Fixture::new();
    let source = policy(&fixture);
    let cache_path = fixture.0.join(".work/labels/scene.class.tif");
    let stamp_path = fixture.0.join(".work/labels/scene.class.json");
    let mut baseline = None;
    for variant in 0..4 {
        fs::write(fixture.0.join("config.toml"), &source).unwrap();
        match variant {
            0 | 1 => write_plain(&fixture, 16, variant == 1),
            2 => fs::write(
                fixture.0.join("labels/scene.png"),
                include_bytes!("../fixtures/interlaced_rgb_aliases_16x16.png"),
            )
            .unwrap(),
            _ => fs::write(
                fixture.0.join("labels/scene.png"),
                include_bytes!("../fixtures/interlaced_rgba_aliases_16x16.png"),
            )
            .unwrap(),
        }
        success(&fixture, "prepare-labels");
        let cache = gdal::Dataset::open(&cache_path).unwrap();
        assert_eq!(
            cache.rasterband(1).unwrap().band_type(),
            gdal::raster::GdalDataType::UInt8
        );
        assert_eq!(
            cache.geo_transform().unwrap(),
            [500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0]
        );
        assert_eq!(cache.spatial_ref().unwrap().auth_code().unwrap(), 32633);
        let values = cache
            .rasterband(1)
            .unwrap()
            .read_as::<u8>((0, 0), (16, 16), (16, 16), None)
            .unwrap();
        assert_eq!(
            values.data(),
            &(0..256).map(|i| class(i % 16, i / 16)).collect::<Vec<_>>()
        );
        drop(cache);
        let bytes = fs::read(&cache_path).unwrap();
        if let Some(baseline) = &baseline {
            assert_eq!(&bytes, baseline);
        } else {
            baseline = Some(bytes.clone());
        }
        let stamp = fs::read(&stamp_path).unwrap();
        let reused = success(&fixture, "prepare-labels");
        assert!(String::from_utf8_lossy(&reused.stderr).contains("labels_reused=1"));

        // Removing red's alias must reject that exact RGB even with alpha=0,
        // and must not publish a stamp or partial cache for the changed mapping.
        fs::write(
            fixture.0.join("config.toml"),
            source.replace(", [255, 0, 0]]", "]"),
        )
        .unwrap();
        let failed = fixture.run("prepare-labels");
        assert_eq!(failed.status.code(), Some(1));
        let errors = String::from_utf8_lossy(&failed.stderr);
        assert!(errors.contains("unknown RGB"), "{errors}");
        assert!(errors.contains("[255, 0, 0]: 8"), "{errors}");
        assert_eq!(fs::read(&cache_path).unwrap(), bytes);
        assert_eq!(fs::read(&stamp_path).unwrap(), stamp);
        assert!(
            fs::read_dir(fixture.0.join(".work/labels"))
                .unwrap()
                .all(|e| !e.unwrap().file_name().to_string_lossy().contains(".tmp-"))
        );
    }
}

#[test]
fn rgb_aliases_merge_histograms_at_threshold_equality_through_dry_run_and_run() {
    use arrow_array::{Float64Array, StringArray};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let fixture = Fixture::with_size(64);
    policy(&fixture);
    write_plain(&fixture, 64, true);
    success(&fixture, "dry-run");
    assert!(!fixture.0.join("output").exists());
    let report = json(&fixture, ".work/metadata/stats.json");
    let plan = json(&fixture, ".work/plan.json");
    assert_eq!(report["candidate_count"], 64);
    assert_eq!(
        report["candidate_class_histogram"],
        serde_json::json!([3072, 128, 896])
    );
    let count = plan["task_count"].as_u64().unwrap();
    assert_eq!(
        report["planned_class_histogram"],
        serde_json::json!([count * 48, count * 2, count * 14])
    );
    assert!(
        plan["split_counts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|count| count.as_u64().unwrap() > 0)
    );
    let candidates = fs::read_to_string(fixture.0.join(".work/candidates.jsonl")).unwrap();
    for line in candidates.lines() {
        let candidate: Value = serde_json::from_str(line).unwrap();
        assert_eq!(candidate["class_histogram"], serde_json::json!([48, 2, 14]));
        assert_eq!(candidate["valid_pixel_count"], 16);
        assert_eq!(candidate["valid_ratio"], 0.25);
        assert_eq!(candidate["status"], "ACCEPTED");
    }
    success(&fixture, "run");
    success(&fixture, "validate-base");
    let stats = json(&fixture, "output/metadata/stats.json");
    assert_eq!(
        stats["class_histogram"],
        serde_json::json!([count * 48, count * 2, count * 14])
    );
    let metadata = json(&fixture, "output/metadata/classes.json");
    let config = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    assert_eq!(
        metadata["classes"],
        serde_json::to_value(&config.classes).unwrap()
    );
    assert_eq!(metadata["valid_class_ids"], serde_json::json!([1, 2]));
    assert_eq!(metadata["classes"].as_array().unwrap().len(), 3);
    assert_eq!(
        metadata["classes"][2]["rgb"],
        serde_json::json!([0, 255, 255])
    );
    assert_eq!(
        metadata["classes"][2]["rgb_aliases"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    let reader = ParquetRecordBatchReaderBuilder::try_new(
        fs::File::open(fixture.0.join("output/metadata/manifest.parquet")).unwrap(),
    )
    .unwrap()
    .build()
    .unwrap();
    let mut rows = 0;
    for batch in reader {
        let batch = batch.unwrap();
        let histograms = batch
            .column_by_name("class_histogram")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let ratios = batch
            .column_by_name("valid_ratio")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let paths = batch
            .column_by_name("label_path")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        for row in 0..batch.num_rows() {
            assert_eq!(
                serde_json::from_str::<Value>(histograms.value(row)).unwrap(),
                serde_json::json!([48, 2, 14])
            );
            assert_eq!(ratios.value(row), 0.25);
            let label =
                gdal::Dataset::open(fixture.0.join("output").join(paths.value(row))).unwrap();
            let values = label
                .rasterband(1)
                .unwrap()
                .read_as::<u8>((0, 0), (8, 8), (8, 8), None)
                .unwrap();
            assert_eq!(
                values.data(),
                &(0..64).map(|i| class(i % 8, i / 8)).collect::<Vec<_>>()
            );
            rows += 1;
        }
    }
    assert_eq!(rows, count);
}

#[test]
fn rgb_alias_order_reuses_cache_and_plan_but_mapping_edits_reject_stale_artifacts() {
    let fixture = Fixture::with_size(64);
    let source = policy(&fixture);
    write_plain(&fixture, 64, false);
    success(&fixture, "run");
    let original = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    let plan_bytes = fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    let stamp_bytes = fs::read(fixture.0.join(".work/labels/scene.class.json")).unwrap();
    let cache_bytes = fs::read(fixture.0.join(".work/labels/scene.class.tif")).unwrap();
    fs::write(
        fixture.0.join("config.toml"),
        source.replace(ALIASES, REORDERED),
    )
    .unwrap();
    let reordered = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    assert_eq!(original.config_hash, reordered.config_hash);
    let output = success(&fixture, "prepare-labels");
    assert!(String::from_utf8_lossy(&output.stderr).contains("labels_reused=1"));
    success(&fixture, "extract"); // Registered output recovery under the same policy.
    success(&fixture, "validate-base");
    assert_eq!(
        fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
        plan_bytes
    );
    assert_eq!(
        fs::read(fixture.0.join(".work/labels/scene.class.json")).unwrap(),
        stamp_bytes
    );
    assert_eq!(
        fs::read(fixture.0.join(".work/labels/scene.class.tif")).unwrap(),
        cache_bytes
    );

    // Reassign red from ice to land: canonical IDs stay unchanged but pixels differ.
    let changed = source.replace(", [255, 0, 0]]", "]").replace(
        "rgb = [0, 0, 0]",
        "rgb = [0, 0, 0], rgb_aliases = [[255, 0, 0]]",
    );
    fs::write(fixture.0.join("config.toml"), &changed).unwrap();
    let changed = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    assert_ne!(changed.config_hash, original.config_hash);
    let catalogue = discover(&changed).unwrap();
    assert!(
        verified_cache_path(&changed, &catalogue.scenes[0])
            .unwrap_err()
            .contains("stale")
    );
    for command in ["plan", "extract", "validate-base"] {
        assert_eq!(
            fixture.run(command).status.code(),
            Some(1),
            "{command} must reject stale policy"
        );
    }
    assert_eq!(
        fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
        plan_bytes
    );
    let written = success(&fixture, "prepare-labels");
    assert!(String::from_utf8_lossy(&written.stderr).contains("labels_written=1"));
    let stamp = json(&fixture, ".work/labels/scene.class.json");
    assert_eq!(stamp["config_hash"], changed.config_hash);
    let cache = gdal::Dataset::open(fixture.0.join(".work/labels/scene.class.tif")).unwrap();
    let values = cache
        .rasterband(1)
        .unwrap()
        .read_as::<u8>((0, 0), (64, 64), (64, 64), None)
        .unwrap();
    for (i, value) in values.data().iter().enumerate() {
        assert_eq!(
            *value,
            if rgb(i % 64, i / 64) == [255, 0, 0] {
                0
            } else {
                class(i % 64, i / 64)
            }
        );
    }
}
