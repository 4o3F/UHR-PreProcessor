use super::*;
use arrow_array::BooleanArray;

fn report(fixture: &Fixture) -> Value {
    serde_json::from_slice(
        &fs::read(fixture.0.join("output/metadata/training_stats.json")).unwrap(),
    )
    .unwrap()
}
fn float_image(fixture: &Fixture, name: &str, width: usize, bands: usize) -> Dataset {
    let mut image = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type::<f32, _>(fixture.0.join("images").join(name), width, 8, bands)
        .unwrap();
    image
        .set_geo_transform(&[500000., 1., 0.125, 1000000., 0.25, -1.])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32649).unwrap())
        .unwrap();
    image
}

#[test]
fn statistics_use_raw_common_valid_pixels_population_std_and_exclude_rejections() {
    let f = Fixture::new();
    let mut image = float_image(&f, "float.tif", 24, 2);
    let mut first = vec![0f32; 24 * 8];
    let mut second = vec![5f32; 24 * 8];
    for y in 0..8 {
        for x in 0..24 {
            first[y * 24 + x] = if x < 8 {
                x as f32
            } else if x < 16 {
                4.
            } else {
                -9999.
            };
            if x >= 16 {
                second[y * 24 + x] = -9999.;
            }
        }
    }
    first[1] = -9999.;
    second[2] = f32::NAN;
    first[3] = f32::INFINITY;
    for (index, values) in [(1, first), (2, second)] {
        let mut band = image.rasterband(index).unwrap();
        band.set_no_data_value(Some(-9999.)).unwrap();
        band.set_scale(2.).unwrap();
        band.set_offset(100.).unwrap();
        band.write((0, 0), (24, 8), &mut Buffer::new((24, 8), values))
            .unwrap();
    }
    image.rasterband(1).unwrap().create_mask_band(true).unwrap();
    let mut mask = vec![255u8; 24 * 8];
    mask[4] = 0;
    image
        .rasterband(1)
        .unwrap()
        .open_mask_band()
        .unwrap()
        .write((0, 0), (24, 8), &mut Buffer::new((24, 8), mask))
        .unwrap();
    image.flush_cache().unwrap();
    drop(image);
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let training = report(&f);
    let population = &training["per_scene"]["float"];
    assert_eq!(training["scope"], "completed_pretrain_base_patches");
    assert_eq!(training["algorithm_version"], "welford-chan-patch-order-v1");
    assert_eq!(training["value_domain"], "stored_raw_values");
    assert_eq!(training["scale_offset_applied"], false);
    assert_eq!(training["std_ddof"], 0);
    assert_eq!(training["global_train"], Value::Null);
    assert_eq!(population["patch_count"], 2);
    assert_eq!(population["valid_pixel_count"], 124);
    assert_eq!(population["excluded_pixel_count"], 4);
    assert_eq!(population["class_histogram"], Value::Null);
    assert_eq!(population["class_ratio"], Value::Null);
    let mean = 470f64 / 124.;
    let std = (2114f64 / 124. - mean * mean).sqrt();
    let band = &population["bands"][0];
    assert_eq!(band["count"], 124);
    assert!((band["mean"].as_f64().unwrap() - mean).abs() < 1e-12);
    assert!((band["std"].as_f64().unwrap() - std).abs() < 1e-12);
    assert_eq!(band["min"], 0.);
    assert_eq!(band["max"], 7.);
    assert_eq!(band["normalization_available"], true);
    let constant = &population["bands"][1];
    assert_eq!(constant["mean"], 5.);
    assert_eq!(constant["std"], 0.);
    assert_eq!(constant["constant"], true);
    assert_eq!(constant["normalization_available"], false);
    let batch = f.batch();
    let nodata = batch
        .column_by_name("image_nodata_ratio")
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(nodata.value(0), 3. / 64.);
    assert_eq!(strings(&batch, "status").value(2), "REJECTED");
    let stats: Value =
        serde_json::from_slice(&fs::read(f.0.join("output/metadata/stats.json")).unwrap()).unwrap();
    assert_eq!(
        stats["training_statistics"]["path"],
        "metadata/training_stats.json"
    );
    let split = &stats["per_split"]["pretrain"];
    assert_eq!(split["pixel_count"], 128);
    assert_eq!(split["base_patch_count"], 2);
    assert_eq!(split["augmented_patch_count"], 0);
    assert_eq!(split["augmentation_expansion_ratio"], 0.0);
    assert_eq!(
        split["nodata_ratio_distribution"],
        serde_json::json!([2, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(split["valid_ratio_distribution"], Value::Null);
    assert_eq!(split["class_ratio"], Value::Null);
    let before = snapshot(&f.0.join("output/pretrain/images"));
    let original = fs::read(f.0.join("output/metadata/training_stats.json")).unwrap();
    f.ok("pretrain");
    f.ok("validate-pretrain");
    assert_eq!(before, snapshot(&f.0.join("output/pretrain/images")));
    assert_eq!(
        original,
        fs::read(f.0.join("output/metadata/training_stats.json")).unwrap()
    );
}

#[test]
fn empty_statistics_are_explicit_without_changing_patch_acceptance() {
    let f = Fixture::new();
    let mut image = float_image(&f, "empty.tif", 8, 1);
    image
        .rasterband(1)
        .unwrap()
        .fill(f64::INFINITY, None)
        .unwrap();
    image.flush_cache().unwrap();
    drop(image);
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let training = report(&f);
    let population = &training["per_scene"]["empty"];
    assert_eq!(population["patch_count"], 1);
    assert_eq!(population["valid_pixel_count"], 0);
    assert_eq!(population["excluded_pixel_count"], 64);
    let band = &population["bands"][0];
    for name in ["mean", "std", "min", "max", "constant"] {
        assert_eq!(band[name], Value::Null, "{name}");
    }
    assert_eq!(band["count"], 0);
    assert_eq!(band["normalization_available"], false);
}

#[test]
fn declared_compatible_layout_is_pixel_weighted_and_default_is_per_scene() {
    let f = Fixture::new();
    for (name, width, value) in [("a.tif", 8, 1.), ("b.tif", 24, 3.)] {
        let mut image = float_image(&f, name, width, 2);
        image.rasterband(1).unwrap().fill(value, None).unwrap();
        image.rasterband(2).unwrap().fill(7., None).unwrap();
        image.flush_cache().unwrap();
    }
    let path = f.0.join("config.toml");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{original}\n[training_statistics]\nband_names=[\"red\",\"nir\"]\n"),
    )
    .unwrap();
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let training = report(&f);
    let global = &training["global_train"];
    assert_eq!(training["band_names"], serde_json::json!(["red", "nir"]));
    assert_eq!(training["global_unavailable_reason"], Value::Null);
    assert_eq!(global["patch_count"], 4);
    assert_eq!(global["valid_pixel_count"], 256);
    assert_eq!(global["class_histogram"], Value::Null);
    assert_eq!(global["bands"][0]["mean"], 2.5);
    assert!((global["bands"][0]["std"].as_f64().unwrap() - 0.75f64.sqrt()).abs() < 1e-12);
    assert_eq!(global["bands"][1]["constant"], true);
    fs::write(path, original).unwrap();
    f.fail("pretrain", "context mismatch");
}

#[test]
fn all_supervised_manifest_fields_and_gsd_definitions_are_aligned() {
    let f = Fixture::new();
    f.image("scene.tif", (16, 16), 4, false, false);
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let batch = f.batch();
    let supervised = uhr_preprocessor::manifest::schema().unwrap();
    assert_eq!(
        batch.schema().metadata()["uhr.manifest.schema_version"],
        "pretrain-2"
    );
    for (index, field) in supervised.fields().iter().enumerate() {
        assert_eq!(batch.schema().field(index).name(), field.name());
        assert_eq!(
            batch
                .schema()
                .field_with_name(field.name())
                .unwrap()
                .data_type(),
            field.data_type(),
            "{}",
            field.name()
        );
    }
    for (key, value) in supervised.metadata() {
        if key.starts_with("uhr.gsd.") {
            assert_eq!(&batch.schema().metadata()[key], value);
        }
    }
    for name in [
        "scene_group_id",
        "spatial_unit_id",
        "source_label_path",
        "label_path",
        "valid_pixel_count",
        "valid_ratio",
        "class_histogram",
        "parent_patch_id",
        "parent_patch_ids",
        "augmentation_type",
        "augmentation_params",
        "augmentation_source_footprint",
    ] {
        assert_eq!(
            batch.column_by_name(name).unwrap().null_count(),
            batch.num_rows(),
            "{name}"
        );
    }
    let synthetic = batch
        .column_by_name("synthetic")
        .unwrap()
        .as_any()
        .downcast_ref::<BooleanArray>()
        .unwrap();
    assert!((0..batch.num_rows()).all(|row| !synthetic.value(row)));
    for (name, expected) in [
        ("world_min_x", 500000.),
        ("world_max_x", 500009.),
        ("world_min_y", 999992.),
        ("world_max_y", 1000002.),
    ] {
        let values = batch
            .column_by_name(name)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(values.value(0), expected, "{name}");
    }
    let path = f.0.join("output/metadata/manifest.parquet");
    let original = fs::read(&path).unwrap();
    for name in ["world_min_x", "world_max_y"] {
        let mut columns = batch.columns().to_vec();
        columns[batch.schema().index_of(name).unwrap()] =
            Arc::new(Float64Array::from(vec![0.; batch.num_rows()]));
        let changed = RecordBatch::try_new(batch.schema(), columns).unwrap();
        let mut writer =
            ArrowWriter::try_new(fs::File::create(&path).unwrap(), batch.schema(), None).unwrap();
        writer.write(&changed).unwrap();
        writer.close().unwrap();
        f.fail("validate-pretrain", "manifest row mismatch");
        fs::write(&path, &original).unwrap();
    }
}

#[test]
fn altered_training_moments_counts_policies_and_reference_are_rejected() {
    let f = Fixture::new();
    f.image("scene.tif", (8, 8), 4, false, false);
    f.ok("pretrain");
    let path = f.0.join("output/metadata/training_stats.json");
    let original = fs::read(&path).unwrap();
    for field in ["mean", "std", "count", "normalization_available"] {
        let mut changed: Value = serde_json::from_slice(&original).unwrap();
        let band = &mut changed["per_scene"]["scene"]["bands"][0];
        band[field] = match field {
            "mean" => f64::from_bits(band[field].as_f64().unwrap().to_bits() + 1).into(),
            "std" => 1.0.into(),
            "count" => 63.into(),
            _ => true.into(),
        };
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        f.fail("validate-pretrain", "training_stats.json differs");
    }
    fs::write(&path, &original).unwrap();
    let stats_path = f.0.join("output/metadata/stats.json");
    let original_stats = fs::read(&stats_path).unwrap();
    let mut changed: Value = serde_json::from_slice(&original_stats).unwrap();
    changed["training_statistics"]["scope"] = "completed_train_base_patches".into();
    fs::write(&stats_path, serde_json::to_vec(&changed).unwrap()).unwrap();
    f.fail("validate-pretrain", "statistics mismatch");
    fs::write(stats_path, original_stats).unwrap();
    fs::remove_file(path).unwrap();
    f.fail("validate-pretrain", "missing training_stats.json");
    f.ok("pretrain");
    f.ok("validate-pretrain");
    assert_eq!(
        report(&f),
        serde_json::from_slice::<Value>(&original).unwrap()
    );
}

#[test]
fn registered_legacy_metadata_is_rebuilt_without_changing_tiffs_or_plan() {
    let f = Fixture::new();
    f.image("scene.tif", (16, 16), 4, false, false);
    f.ok("pretrain");
    let before = snapshot(&f.0.join("output/pretrain/images"));
    let plan = fs::read(f.0.join("work/pretrain-plan.jsonl")).unwrap();
    let expected = report(&f);
    let path = f.0.join("output/metadata/manifest.parquet");
    let batch = f.batch();
    let names = [
        "patch_id",
        "scene_id",
        "source_image_path",
        "source_fingerprint",
        "config_hash",
        "split",
        "pixel_x",
        "pixel_y",
        "width",
        "height",
        "band_count",
        "dtype",
        "band_metadata_json",
        "crs",
        "gsd_x_m",
        "gsd_y_m",
        "image_nodata_ratio",
        "image_path",
        "label_path",
        "status",
        "rejection_reason",
    ];
    let indices: Vec<_> = names
        .iter()
        .map(|name| batch.schema().index_of(name).unwrap())
        .collect();
    let legacy = batch.project(&indices).unwrap();
    let mut metadata = legacy.schema().metadata().clone();
    metadata.insert("uhr.manifest.schema_version", "pretrain-1");
    let schema = Arc::new(arrow_schema::Schema::new_with_metadata(
        legacy.schema().fields().clone(),
        metadata,
    ));
    let changed = RecordBatch::try_new(schema.clone(), legacy.columns().to_vec()).unwrap();
    let mut writer = ArrowWriter::try_new(fs::File::create(path).unwrap(), schema, None).unwrap();
    writer.write(&changed).unwrap();
    writer.close().unwrap();
    let metadata_path = f.0.join("output/metadata/dataset.json");
    let mut lineage: Value = serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
    for field in ["schema_version", "base_only", "source_fingerprints"] {
        lineage.as_object_mut().unwrap().remove(field);
    }
    fs::write(metadata_path, serde_json::to_vec(&lineage).unwrap()).unwrap();
    fs::remove_file(f.0.join("output/metadata/training_stats.json")).unwrap();
    f.fail("validate-pretrain", "rerun pretrain");
    f.ok("pretrain");
    f.ok("validate-pretrain");
    assert_eq!(before, snapshot(&f.0.join("output/pretrain/images")));
    assert_eq!(
        plan,
        fs::read(f.0.join("work/pretrain-plan.jsonl")).unwrap()
    );
    assert_eq!(expected, report(&f));
}

#[test]
fn named_layout_validation_and_empty_section_keep_original_policy_identity() {
    let f = Fixture::new();
    f.image("scene.tif", (8, 8), 4, false, false);
    f.ok("plan-pretrain");
    let plan = fs::read(f.0.join("work/pretrain-plan.jsonl")).unwrap();
    let path = f.0.join("config.toml");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{original}\n[training_statistics]\n")).unwrap();
    f.ok("pretrain");
    assert_eq!(
        plan,
        fs::read(f.0.join("work/pretrain-plan.jsonl")).unwrap()
    );
    for names in ["[]", "[\"red\",\"red\"]", "[\" red\"]"] {
        fs::write(
            &path,
            format!("{original}\n[training_statistics]\nband_names={names}\n"),
        )
        .unwrap();
        f.fail("plan-pretrain", "band_names must be");
    }
    fs::write(
        &path,
        format!("{original}\n[training_statistics]\nband_names=[\"red\",\"nir\"]\n"),
    )
    .unwrap();
    f.fail("plan-pretrain", "does not match source band count");
}
