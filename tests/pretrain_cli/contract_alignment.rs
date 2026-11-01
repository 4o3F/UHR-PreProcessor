use super::*;

#[test]
fn identical_delivered_pixels_have_identical_supervised_and_pretraining_band_statistics() {
    let fixture = Fixture::new();
    let labels = fixture.0.join("labels");
    fs::create_dir(&labels).unwrap();
    for index in 0..3 {
        let name = format!("scene_{index}");
        let mut image = DriverManager::get_driver_by_name("GTiff")
            .unwrap()
            .create_with_band_type::<f32, _>(
                fixture.0.join("images").join(format!("{name}.tif")),
                16,
                16,
                2,
            )
            .unwrap();
        image
            .set_geo_transform(&[
                500000. + index as f64 * 10000.,
                1.,
                0.125,
                1000000.,
                0.25,
                -1.,
            ])
            .unwrap();
        image
            .set_spatial_ref(&SpatialRef::from_epsg(32649).unwrap())
            .unwrap();
        for band_index in 1..=2 {
            let mut values: Vec<f32> = (0..256)
                .map(|p| (p % 17) as f32 + index as f32 * 3. + band_index as f32)
                .collect();
            if band_index == 1 {
                values[0] = 0.;
                values[1] = -9999.;
                values[3] = f32::INFINITY;
            } else {
                values[2] = f32::NAN;
            }
            let mut band = image.rasterband(band_index).unwrap();
            band.set_no_data_value(Some(-9999.)).unwrap();
            band.set_scale(2.).unwrap();
            band.set_offset(100.).unwrap();
            band.write((0, 0), (16, 16), &mut Buffer::new((16, 16), values))
                .unwrap();
        }
        image.flush_cache().unwrap();
        drop(image);
        let mut encoder = png::Encoder::new(
            fs::File::create(labels.join(format!("{name}.png"))).unwrap(),
            16,
            16,
        );
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[255, 0, 0].repeat(256))
            .unwrap();
    }
    let config = fixture.0.join("supervised.toml");
    fs::write(
        &config,
        r#"
[input]
images_dir="images"
labels_dir="labels"
[classes]
valid_classes=["ice"]
mapping=[{id=0,name="background",rgb=[0,0,0]},{id=1,name="ice",rgb=[255,0,0]}]
[patch]
width=8
height=8
stride_x=8
stride_y=8
min_valid_ratio=0.0
[spatial]
mode="spatial_unit"
unit_width=16
unit_height=16
[split]
train_ratio=0.34
val_ratio=0.33
test_ratio=0.33
seed=7
guard_distance={value=0.0,unit="meters"}
[image_filter]
max_nodata_ratio=0.1
[augmentation]
mode="none"
[output]
root="supervised"
[work]
root="supervised-work"
[performance]
workers=1
memory_budget=512
gdal_cache_mb=8
"#,
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
        .args(["run", "--config"])
        .arg(&config)
        .env("OTEL_SDK_DISABLED", "true")
        .env("GDAL_PAM_ENABLED", "NO")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    fixture.ok("pretrain");
    fixture.ok("validate-pretrain");
    let supervised: Value = serde_json::from_slice(
        &fs::read(fixture.0.join("supervised/metadata/training_stats.json")).unwrap(),
    )
    .unwrap();
    let pretraining: Value = serde_json::from_slice(
        &fs::read(fixture.0.join("output/metadata/training_stats.json")).unwrap(),
    )
    .unwrap();
    assert!(!supervised["per_scene"].as_object().unwrap().is_empty());
    for name in [
        "schema_version",
        "algorithm_version",
        "std_ddof",
        "band_index_base",
        "value_domain",
        "scale_offset_applied",
        "pixel_policy",
        "precision",
        "band_names",
        "global_train",
        "global_unavailable_reason",
    ] {
        assert_eq!(supervised[name], pretraining[name], "{name}");
    }
    for (scene, population) in supervised["per_scene"].as_object().unwrap() {
        let actual = &pretraining["per_scene"][scene];
        for name in [
            "patch_count",
            "valid_pixel_count",
            "excluded_pixel_count",
            "band_dtypes",
            "bands",
        ] {
            assert_eq!(population[name], actual[name], "{scene}: {name}");
        }
        assert!(population["class_histogram"].is_array());
        assert_eq!(actual["class_histogram"], Value::Null);
    }
    let supervised_counts: Value = serde_json::from_slice(
        &fs::read(fixture.0.join("supervised/metadata/stats.json")).unwrap(),
    )
    .unwrap();
    let pretraining_counts: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("output/metadata/stats.json")).unwrap())
            .unwrap();
    assert_eq!(
        supervised_counts["per_split"]["train"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        pretraining_counts["per_split"]["pretrain"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        supervised_counts["ratio_distribution_bins"],
        pretraining_counts["ratio_distribution_bins"]
    );
}
