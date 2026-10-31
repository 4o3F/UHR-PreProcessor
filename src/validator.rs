//! Read-back validation of the delivered base dataset and its spatial isolation.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use arrow_array::{
    Array, BooleanArray, Float64Array, RecordBatch, StringArray, UInt32Array, UInt64Array,
};
use gdal::{
    Dataset, Metadata,
    raster::{GdalDataType, GdalType, RasterBand},
    spatial_ref::{AxisMappingStrategy, SpatialRef},
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rstar::{AABB, RTree, RTreeObject};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    config::LoadedConfig,
    discovery::{SceneMetadata, discover},
    geometry::{Footprint, PlanningFootprint, to_planning_footprint},
    gsd::GsdCalculator,
    label_cache::verified_cache_path,
    manifest,
    split_plan::{ExtractionTask, PlanSummary, Split, guard_in_meters},
    training_stats::{
        PatchAccumulator, PatchStatistics, Sample, TrainingStatistics, validate_report,
    },
};

const MAX_SPATIAL_INDEX_PATCHES: usize = 250_000;

#[derive(Debug, Serialize)]
pub struct ValidationSummary {
    pub completed_count: u64,
    pub rejected_nodata_count: u64,
    pub split_counts: [u64; 3],
    pub checked_cross_split_pairs: u64,
}

struct IndexedPatch {
    index: usize,
    envelope: AABB<[f64; 2]>,
}
impl RTreeObject for IndexedPatch {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

struct CheckedPatch {
    patch_id: String,
    split: Split,
    footprint: PlanningFootprint,
}

struct RasterPair<'a> {
    image: &'a Dataset,
    label: &'a Dataset,
}

pub fn validate_base(config: &LoadedConfig) -> Result<ValidationSummary, String> {
    crate::logging::stage("validate-base", "VALIDATION_FAILED", || {
        validate_base_inner(config)
    })
}

fn validate_base_inner(config: &LoadedConfig) -> Result<ValidationSummary, String> {
    let _cache_guard = crate::budget::GdalCacheGuard::set(config.gdal_cache_bytes)?;
    let root = &config.output_root;
    let dataset: serde_json::Value = read_json(&root.join("metadata/dataset.json"))?;
    let stats: serde_json::Value = read_json(&root.join("metadata/stats.json"))?;
    let plan: PlanSummary = read_json(&config.work_root.join("plan.json"))?;
    let plan_path = config.work_root.join("extraction_plan.jsonl");
    if dataset["schema_version"] != 1
        || dataset["config_hash"] != config.config_hash
        || dataset["plan_sha256"] != plan.plan_sha256
        || plan.config_hash != config.config_hash
        || file_sha256(&plan_path)? != plan.plan_sha256
    {
        return Err("delivered dataset and immutable plan do not match".into());
    }
    let catalogue = discover(config)?;
    let fingerprints: Vec<_> = catalogue
        .scenes
        .iter()
        .map(|scene| (scene.scene_id.clone(), scene.source_fingerprint.clone()))
        .collect();
    if fingerprints != plan.source_fingerprints
        || dataset["source_fingerprints"]
            != serde_json::to_value(&fingerprints).map_err(|e| e.to_string())?
    {
        return Err("delivered dataset source fingerprints are stale".into());
    }
    let planning_crs = spatial_ref(&catalogue.planning_crs_wkt)?;
    let guard = guard_in_meters(config, &catalogue.scenes, &catalogue.planning_crs_wkt)?;
    let scenes: BTreeMap<_, _> = catalogue
        .scenes
        .iter()
        .map(|scene| (scene.scene_id.as_str(), scene))
        .collect();
    let assignments: BTreeMap<_, _> = plan
        .assignments
        .iter()
        .map(|item| (item.spatial_unit_id.as_str(), item.split))
        .collect();
    if assignments.len() != plan.assignments.len() {
        return Err("duplicate spatial unit assignment in delivered plan".into());
    }
    let manifest_path = root.join("metadata/manifest.parquet");
    let parquet = fs::File::open(&manifest_path)
        .map_err(|e| format!("open manifest {}: {e}", manifest_path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet)
        .map_err(|e| format!("read manifest metadata: {e}"))?;
    if builder.schema().as_ref() != manifest::schema()?.as_ref() {
        return Err("manifest schema mismatch: expected version 2 with GSD; rerun extract with the original configuration to rebuild registered output metadata".into());
    }
    let reader = builder
        .with_batch_size(1024)
        .build()
        .map_err(|e| format!("read manifest: {e}"))?;
    let plan_file = fs::File::open(&plan_path).map_err(|e| format!("open plan: {e}"))?;
    let mut plan_lines = BufReader::new(plan_file).lines();
    let mut current_scene = String::new();
    let mut source_image: Option<Dataset> = None;
    let mut source_label: Option<Dataset> = None;
    let mut gsd_calculator: Option<GsdCalculator> = None;
    let mut seen_ids = BTreeSet::new();
    let mut expected_files = BTreeSet::new();
    let mut checked = Vec::new();
    let mut summary = ValidationSummary {
        completed_count: 0,
        rejected_nodata_count: 0,
        split_counts: [0; 3],
        checked_cross_split_pairs: 0,
    };
    let mut class_histogram = vec![0u64; config.classes.len()];
    let mut per_split_histogram = [
        vec![0u64; config.classes.len()],
        vec![0u64; config.classes.len()],
        vec![0u64; config.classes.len()],
    ];
    let mut manifest_count = 0u64;
    let mut training_statistics = TrainingStatistics::new(config);
    for batch in reader {
        let batch = batch.map_err(|e| format!("read manifest batch: {e}"))?;
        for row in 0..batch.num_rows() {
            let line = plan_lines
                .next()
                .ok_or("manifest contains more rows than plan")?
                .map_err(|e| format!("read plan task: {e}"))?;
            let task: ExtractionTask =
                serde_json::from_str(&line).map_err(|e| format!("parse plan task: {e}"))?;
            crate::logging::context(
                tracing::error_span!("patch", scene_id = %task.scene_id, patch_id = %task.patch_id),
                "VALIDATION_PATCH_FAILED",
                || {
                    let id = string(&batch, "patch_id", row)?;
                    if id != task.patch_id || !seen_ids.insert(id.to_owned()) {
                        return Err(format!("manifest patch ID mismatch or duplicate: {id}"));
                    }
                    let scene = scenes
                        .get(task.scene_id.as_str())
                        .ok_or_else(|| format!("unknown scene in plan: {}", task.scene_id))?;
                    if assignments.get(task.spatial_unit_id.as_str()) != Some(&task.split) {
                        return Err(format!(
                            "delivered task split differs from unit assignment: {id}"
                        ));
                    }
                    check_manifest_lineage(&batch, row, &task, scene, config)?;
                    manifest_count += 1;
                    if task.scene_id != current_scene {
                        source_image = Some(
                            Dataset::open(&scene.image.path)
                                .map_err(|e| format!("open source image: {e}"))?,
                        );
                        let cache = verified_cache_path(config, scene)?;
                        source_label = Some(
                            Dataset::open(cache)
                                .map_err(|e| format!("open source label cache: {e}"))?,
                        );
                        let crs = source_image
                            .as_ref()
                            .expect("source opened")
                            .spatial_ref()
                            .map_err(|e| format!("GSD validation source CRS: {e}"))?;
                        gsd_calculator = Some(GsdCalculator::new(&crs)?);
                        current_scene.clone_from(&task.scene_id);
                    }
                    let source_ratio =
                        measure_nodata_ratio(source_image.as_ref().expect("source opened"), &task)?;
                    if (source_ratio - float(&batch, "image_nodata_ratio", row)?).abs() > 1e-12 {
                        return Err(format!("manifest nodata ratio mismatch: {id}"));
                    }
                    let status = string(&batch, "status", row)?;
                    if status == "REJECTED" {
                        if optional_string(&batch, "rejection_reason", row)?
                            != Some("REJECTED_IMAGE_NODATA")
                            || optional_string(&batch, "image_path", row)?.is_some()
                            || optional_string(&batch, "label_path", row)?.is_some()
                            || source_ratio <= config.max_nodata_ratio
                        {
                            return Err(format!("invalid nodata rejection record: {id}"));
                        }
                        check_manifest_gsd(
                            &batch,
                            row,
                            gsd_calculator.as_ref().expect("GSD calculator opened"),
                            source_image
                                .as_ref()
                                .expect("source opened")
                                .geo_transform()
                                .map_err(|e| format!("GSD source transform: {e}"))?,
                            [
                                f64::from(task.pixel_x) + f64::from(task.width) / 2.0,
                                f64::from(task.pixel_y) + f64::from(task.height) / 2.0,
                            ],
                        )?;
                        summary.rejected_nodata_count += 1;
                        return Ok(());
                    }
                    if status != "COMPLETED"
                        || optional_string(&batch, "rejection_reason", row)?.is_some()
                        || source_ratio > config.max_nodata_ratio
                    {
                        return Err(format!("invalid manifest status: {id}"));
                    }
                    let image_rel = optional_string(&batch, "image_path", row)?
                        .ok_or_else(|| format!("completed patch {id} has no image path"))?;
                    let label_rel = optional_string(&batch, "label_path", row)?
                        .ok_or_else(|| format!("completed patch {id} has no label path"))?;
                    if image_rel != task.output_image_path || label_rel != task.output_label_path {
                        return Err(format!("manifest output path mismatch: {id}"));
                    }
                    expected_files.insert(image_rel.to_owned());
                    expected_files.insert(label_rel.to_owned());
                    let image = Dataset::open(root.join(image_rel))
                        .map_err(|e| format!("open image patch {id}: {e}"))?;
                    let label = Dataset::open(root.join(label_rel))
                        .map_err(|e| format!("open label patch {id}: {e}"))?;
                    let source_image = source_image.as_ref().expect("source opened");
                    let source_label = source_label.as_ref().expect("label cache opened");
                    let (histogram, training) = validate_raster_pair(
                        config,
                        &task,
                        scene,
                        RasterPair {
                            image: source_image,
                            label: source_label,
                        },
                        RasterPair {
                            image: &image,
                            label: &label,
                        },
                        &batch,
                        row,
                    )?;
                    let (width, height) = image.raster_size();
                    check_manifest_gsd(
                        &batch,
                        row,
                        gsd_calculator.as_ref().expect("GSD calculator opened"),
                        image
                            .geo_transform()
                            .map_err(|e| format!("GSD patch transform: {e}"))?,
                        [width as f64 / 2.0, height as f64 / 2.0],
                    )?;
                    if let Some(training) = training {
                        training_statistics.merge(scene, &training)?;
                    }
                    for (class, count) in histogram.iter().enumerate() {
                        class_histogram[class] += count;
                        per_split_histogram[task.split.index()][class] += count;
                    }
                    let native = Footprint::from_window(
                        image
                            .geo_transform()
                            .map_err(|e| format!("patch transform: {e}"))?,
                        0,
                        0,
                        task.width,
                        task.height,
                    )?;
                    let source_crs = spatial_ref(
                        &image
                            .spatial_ref()
                            .map_err(|e| format!("patch CRS: {e}"))?
                            .to_wkt()
                            .map_err(|e| format!("patch CRS WKT: {e}"))?,
                    )?;
                    checked.push(CheckedPatch {
                        patch_id: id.to_owned(),
                        split: task.split,
                        footprint: to_planning_footprint(&native, &source_crs, &planning_crs)?,
                    });
                    if checked.len() > MAX_SPATIAL_INDEX_PATCHES {
                        return Err(format!(
                            "spatial validator exceeds {} patches; partitioned validation is TODO",
                            MAX_SPATIAL_INDEX_PATCHES
                        ));
                    }
                    summary.completed_count += 1;
                    summary.split_counts[task.split.index()] += 1;

                    tracing::debug!("patch validated");
                    Ok(())
                },
            )?;
            if manifest_count.is_multiple_of(1024) {
                tracing::info!(
                    processed = manifest_count,
                    total = plan.task_count,
                    "validation progress"
                );
            }
        }
    }
    if plan_lines.next().is_some() || manifest_count != plan.task_count {
        return Err("manifest row count does not match plan".into());
    }
    if stats["completed_count"] != summary.completed_count
        || stats["rejected_nodata_count"] != summary.rejected_nodata_count
        || stats["split_counts"]
            != serde_json::to_value(summary.split_counts).map_err(|e| e.to_string())?
        || stats["class_histogram"]
            != serde_json::to_value(&class_histogram).map_err(|e| e.to_string())?
    {
        return Err("stats.json does not match delivered manifest".into());
    }
    for (index, name) in ["train", "val", "test"].iter().enumerate() {
        if stats["per_split"][name]["class_histogram"]
            != serde_json::to_value(&per_split_histogram[index]).map_err(|e| e.to_string())?
            || stats["per_split"][name]["patch_count"] != summary.split_counts[index]
        {
            return Err(format!("stats.json {name} histogram or count mismatch"));
        }
    }
    let actual_training: serde_json::Value = read_json(&root.join("metadata/training_stats.json"))?;
    validate_report(
        &actual_training,
        &training_statistics.report(config, &plan.plan_sha256, &catalogue.scenes),
    )?;
    if stats["training_statistics"]
        != serde_json::json!({"path":"metadata/training_stats.json",
        "scope":"completed_train_base_patches","global_available":config.training_band_names.is_some()})
    {
        return Err("stats.json training statistics reference mismatch".into());
    }
    check_files(root, &expected_files)?;
    summary.checked_cross_split_pairs = check_spatial_leakage(&checked, guard)?;
    tracing::info!(
        validated = summary.completed_count,
        rejected_nodata = summary.rejected_nodata_count,
        checked_cross_split_pairs = summary.checked_cross_split_pairs,
        "validation summary"
    );
    Ok(summary)
}

fn check_manifest_lineage(
    batch: &RecordBatch,
    row: usize,
    task: &ExtractionTask,
    scene: &SceneMetadata,
    config: &LoadedConfig,
) -> Result<(), String> {
    let expected_split = match task.split {
        Split::Train => "train",
        Split::Val => "val",
        Split::Test => "test",
    };
    if string(batch, "scene_id", row)? != scene.scene_id
        || string(batch, "scene_group_id", row)? != task.scene_group_id
        || string(batch, "spatial_unit_id", row)? != task.spatial_unit_id
        || string(batch, "split", row)? != expected_split
        || integer(batch, "pixel_x", row)? != task.pixel_x
        || integer(batch, "pixel_y", row)? != task.pixel_y
        || integer(batch, "width", row)? != task.width
        || integer(batch, "height", row)? != task.height
        || string(batch, "source_image_path", row)? != scene.image.path.to_string_lossy()
        || string(batch, "source_label_path", row)? != scene.label.path.to_string_lossy()
        || string(batch, "config_hash", row)? != config.config_hash
        || string(batch, "source_fingerprint", row)? != scene.source_fingerprint
        || batch
            .column_by_name("synthetic")
            .ok_or("missing synthetic column")?
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or("synthetic type mismatch")?
            .value(row)
    {
        return Err(format!("manifest lineage mismatch: {}", task.patch_id));
    }
    for field in [
        "parent_patch_id",
        "parent_patch_ids",
        "augmentation_type",
        "augmentation_params",
        "augmentation_source_footprint",
    ] {
        if optional_string(batch, field, row)?.is_some() {
            return Err(format!(
                "base patch has synthetic lineage: {}",
                task.patch_id
            ));
        }
    }
    let histogram: Vec<u64> = serde_json::from_str(string(batch, "class_histogram", row)?)
        .map_err(|e| format!("manifest class histogram: {e}"))?;
    if histogram != task.class_histogram
        || uint64(batch, "valid_pixel_count", row)? != task.valid_pixel_count
        || float(batch, "valid_ratio", row)? != task.valid_ratio
        || string(batch, "crs", row)? != scene.crs_wkt
        || !same_bbox(batch, row, &task.world_bbox)?
    {
        return Err(format!(
            "manifest patch geometry or class count mismatch: {}",
            task.patch_id
        ));
    }
    Ok(())
}

fn validate_raster_pair(
    config: &LoadedConfig,
    task: &ExtractionTask,
    scene: &SceneMetadata,
    source: RasterPair<'_>,
    delivered: RasterPair<'_>,
    batch: &RecordBatch,
    row: usize,
) -> Result<(Vec<u64>, Option<PatchStatistics>), String> {
    let source_image = source.image;
    let source_label = source.label;
    let image = delivered.image;
    let label = delivered.label;
    let size = (task.width as usize, task.height as usize);
    if image.raster_size() != size
        || label.raster_size() != size
        || image.raster_count() != source_image.raster_count()
        || image.metadata_item("NODATA_VALUES", "")
            != source_image.metadata_item("NODATA_VALUES", "")
        || label.raster_count() != 1
    {
        return Err(format!(
            "patch shape or band count mismatch: {}",
            task.patch_id
        ));
    }
    let mut training = if task.split == Split::Train {
        let (_, invalid) = measure_validity(image, (0, 0), size)?;
        Some(PatchAccumulator::new(
            invalid,
            image.raster_count(),
            config.classes.len(),
        ))
    } else {
        None
    };
    let expected = offset_transform(scene.geotransform, task.pixel_x, task.pixel_y);
    let image_gt = image
        .geo_transform()
        .map_err(|e| format!("image patch transform: {e}"))?;
    let label_gt = label
        .geo_transform()
        .map_err(|e| format!("label patch transform: {e}"))?;
    for index in 0..6 {
        if (image_gt[index] - expected[index]).abs() > 1e-7
            || (label_gt[index] - image_gt[index]).abs() > 1e-7
        {
            return Err(format!("patch GeoTransform mismatch: {}", task.patch_id));
        }
    }
    let expected_crs = spatial_ref(&scene.crs_wkt)?;
    if image
        .spatial_ref()
        .map_err(|e| format!("image patch CRS: {e}"))?
        != expected_crs
        || label
            .spatial_ref()
            .map_err(|e| format!("label patch CRS: {e}"))?
            != expected_crs
    {
        return Err(format!("patch CRS mismatch: {}", task.patch_id));
    }
    for index in 1..=image.raster_count() {
        let source = source_image
            .rasterband(index)
            .map_err(|e| format!("source band: {e}"))?;
        let actual = image
            .rasterband(index)
            .map_err(|e| format!("patch band: {e}"))?;
        if source.band_type() != actual.band_type() || !same_band_nodata(&source, &actual) {
            return Err(format!("image band metadata mismatch: {}", task.patch_id));
        }
        if source.color_interpretation() != actual.color_interpretation()
            || source.scale() != actual.scale()
            || source.offset() != actual.offset()
        {
            return Err(format!(
                "image band presentation metadata mismatch: {}",
                task.patch_id
            ));
        }
        if !same_pixels(&source, &actual, task, training.as_mut(), index)? {
            return Err(format!("image pixel mismatch: {}", task.patch_id));
        }
        let flags = source
            .mask_flags()
            .map_err(|e| format!("source mask flags: {e}"))?;
        if !flags.is_all_valid() && !flags.is_nodata() && !flags.is_alpha() {
            let actual_flags = actual
                .mask_flags()
                .map_err(|e| format!("patch mask flags: {e}"))?;
            if !actual_flags.is_per_dataset()
                || !same_typed::<u8>(
                    &source
                        .open_mask_band()
                        .map_err(|e| format!("source mask: {e}"))?,
                    &actual
                        .open_mask_band()
                        .map_err(|e| format!("patch mask: {e}"))?,
                    task,
                    None,
                    0,
                )?
            {
                return Err(format!("image mask mismatch: {}", task.patch_id));
            }
        }
    }
    let source = source_label
        .rasterband(1)
        .map_err(|e| format!("source label band: {e}"))?;
    let actual = label
        .rasterband(1)
        .map_err(|e| format!("label band: {e}"))?;
    if source.band_type() != actual.band_type() || !same_pixels(&source, &actual, task, None, 0)? {
        return Err(format!("label pixel or dtype mismatch: {}", task.patch_id));
    }
    let values = actual
        .read_as::<u16>((0, 0), size, size, None)
        .inspect(crate::logging::raster_read)
        .map_err(|e| crate::logging::gdal_read_error(format!("read delivered label: {e}")))?;
    if let Some(training) = &mut training {
        training.observe(1, values.data(), true)?;
    }
    let mut histogram = vec![0u64; config.classes.len()];
    for id in values.data() {
        let count = histogram
            .get_mut(*id as usize)
            .ok_or_else(|| format!("invalid class ID {} in {}", id, task.patch_id))?;
        *count += 1;
    }
    let valid: u64 = config
        .valid_class_ids
        .iter()
        .map(|id| histogram[*id as usize])
        .sum();
    let manifest_hist: Vec<u64> = serde_json::from_str(string(batch, "class_histogram", row)?)
        .map_err(|e| format!("manifest histogram: {e}"))?;
    if histogram != manifest_hist
        || valid != uint64(batch, "valid_pixel_count", row)?
        || valid as f64 / (size.0 * size.1) as f64 != float(batch, "valid_ratio", row)?
    {
        return Err(format!(
            "delivered label class statistics mismatch: {}",
            task.patch_id
        ));
    }
    let actual_footprint = Footprint::from_window(image_gt, 0, 0, task.width, task.height)?;
    if !same_bbox(batch, row, &actual_footprint.bbox)? {
        return Err(format!(
            "manifest world footprint mismatch: {}",
            task.patch_id
        ));
    }
    Ok((histogram, training.map(|s| s.statistics)))
}

fn check_manifest_gsd(
    batch: &RecordBatch,
    row: usize,
    calculator: &GsdCalculator,
    transform: [f64; 6],
    center: [f64; 2],
) -> Result<(), String> {
    let expected = calculator.at_center(transform, center)?;
    for (name, value) in [("gsd_x_m", expected.x_m), ("gsd_y_m", expected.y_m)] {
        let actual = float(batch, name, row)?;
        // Source-window and output-local affine arithmetic may round differently.
        let tolerance = 1e-6_f64.max(value * 1e-8);
        if !actual.is_finite() || actual <= 0.0 || (actual - value).abs() > tolerance {
            return Err(format!(
                "manifest GSD mismatch: {} {name}: actual={actual}, expected={value}",
                string(batch, "patch_id", row)?
            ));
        }
    }
    Ok(())
}

fn offset_transform(mut gt: [f64; 6], x: u32, y: u32) -> [f64; 6] {
    gt[0] += f64::from(x) * gt[1] + f64::from(y) * gt[2];
    gt[3] += f64::from(x) * gt[4] + f64::from(y) * gt[5];
    gt
}

fn measure_nodata_ratio(source: &Dataset, task: &ExtractionTask) -> Result<f64, String> {
    measure_validity(
        source,
        (task.pixel_x as isize, task.pixel_y as isize),
        (task.width as usize, task.height as usize),
    )
    .map(|(ratio, _)| ratio)
}

fn measure_validity(
    source: &Dataset,
    origin: (isize, isize),
    size: (usize, usize),
) -> Result<(f64, Vec<bool>), String> {
    let mut invalid = vec![false; size.0 * size.1];
    let mut nonfinite = vec![false; size.0 * size.1];
    for index in 1..=source.raster_count() {
        let band = source
            .rasterband(index)
            .map_err(|e| format!("source band {index}: {e}"))?;
        if !band
            .mask_flags()
            .map_err(|e| format!("mask flags: {e}"))?
            .is_all_valid()
        {
            let mask = band
                .open_mask_band()
                .map_err(|e| format!("open mask: {e}"))?
                .read_as::<u8>(origin, size, size, None)
                .inspect(crate::logging::raster_read)
                .map_err(|e| crate::logging::gdal_read_error(format!("read mask: {e}")))?;
            for (dst, value) in invalid.iter_mut().zip(mask.data()) {
                *dst |= *value == 0;
            }
        }
        match band.band_type() {
            #[cfg(gdal_has_int64)]
            GdalDataType::UInt64 => {
                if let Some(nodata) = band.no_data_value_u64() {
                    let values = band
                        .read_as::<u64>(origin, size, size, None)
                        .inspect(crate::logging::raster_read)
                        .map_err(|e| {
                            crate::logging::gdal_read_error(format!("read UInt64 nodata: {e}"))
                        })?;
                    for (dst, value) in invalid.iter_mut().zip(values.data()) {
                        *dst |= *value == nodata;
                    }
                }
            }
            #[cfg(gdal_has_int64)]
            GdalDataType::Int64 => {
                if let Some(nodata) = band.no_data_value_i64() {
                    let values = band
                        .read_as::<i64>(origin, size, size, None)
                        .inspect(crate::logging::raster_read)
                        .map_err(|e| {
                            crate::logging::gdal_read_error(format!("read Int64 nodata: {e}"))
                        })?;
                    for (dst, value) in invalid.iter_mut().zip(values.data()) {
                        *dst |= *value == nodata;
                    }
                }
            }
            _ if band.no_data_value().is_some() || band.band_type().is_floating() => {
                let nodata = band.no_data_value();
                let values = band
                    .read_as::<f64>(origin, size, size, None)
                    .inspect(crate::logging::raster_read)
                    .map_err(|e| crate::logging::gdal_read_error(format!("read nodata: {e}")))?;
                for ((dst, nonfinite), value) in
                    invalid.iter_mut().zip(&mut nonfinite).zip(values.data())
                {
                    *dst |= value.is_nan() || nodata.is_some_and(|nd| *value == nd);
                    *nonfinite |= !value.is_finite();
                }
            }
            _ => {}
        }
    }
    let ratio = invalid.iter().filter(|item| **item).count() as f64 / invalid.len() as f64;
    for (invalid, nonfinite) in invalid.iter_mut().zip(nonfinite) {
        *invalid |= nonfinite;
    }
    Ok((ratio, invalid))
}

fn same_band_nodata(source: &RasterBand<'_>, actual: &RasterBand<'_>) -> bool {
    match source.band_type() {
        #[cfg(gdal_has_int64)]
        GdalDataType::UInt64 => source.no_data_value_u64() == actual.no_data_value_u64(),
        #[cfg(gdal_has_int64)]
        GdalDataType::Int64 => source.no_data_value_i64() == actual.no_data_value_i64(),
        _ => match (source.no_data_value(), actual.no_data_value()) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
            _ => false,
        },
    }
}

fn same_pixels(
    source: &RasterBand<'_>,
    actual: &RasterBand<'_>,
    task: &ExtractionTask,
    statistics: Option<&mut PatchAccumulator>,
    index: usize,
) -> Result<bool, String> {
    match source.band_type() {
        GdalDataType::UInt8 => same_typed::<u8>(source, actual, task, statistics, index),
        #[cfg(gdal_has_int8)]
        GdalDataType::Int8 => same_typed::<i8>(source, actual, task, statistics, index),
        GdalDataType::UInt16 => same_typed::<u16>(source, actual, task, statistics, index),
        GdalDataType::Int16 => same_typed::<i16>(source, actual, task, statistics, index),
        GdalDataType::UInt32 => same_typed::<u32>(source, actual, task, statistics, index),
        GdalDataType::Int32 => same_typed::<i32>(source, actual, task, statistics, index),
        #[cfg(gdal_has_int64)]
        GdalDataType::UInt64 => same_typed::<u64>(source, actual, task, statistics, index),
        #[cfg(gdal_has_int64)]
        GdalDataType::Int64 => same_typed::<i64>(source, actual, task, statistics, index),
        GdalDataType::Float32 => same_typed::<f32>(source, actual, task, statistics, index),
        GdalDataType::Float64 => same_typed::<f64>(source, actual, task, statistics, index),
        other => Err(format!("unsupported validator dtype: {other}")),
    }
}

trait SameValue: GdalType + Sample {
    fn same(self, other: Self) -> bool;
}
macro_rules! integer_same { ($($t:ty),*) => { $(impl SameValue for $t {
    fn same(self, other: Self) -> bool { self == other }
})* }; }
integer_same!(u8, u16, i16, u32, i32);
#[cfg(gdal_has_int8)]
integer_same!(i8);
#[cfg(gdal_has_int64)]
integer_same!(u64, i64);
impl SameValue for f32 {
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}
impl SameValue for f64 {
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}

fn same_typed<T: SameValue>(
    source: &RasterBand<'_>,
    actual: &RasterBand<'_>,
    task: &ExtractionTask,
    statistics: Option<&mut PatchAccumulator>,
    index: usize,
) -> Result<bool, String> {
    let size = (task.width as usize, task.height as usize);
    let expected = source
        .read_as::<T>(
            (task.pixel_x as isize, task.pixel_y as isize),
            size,
            size,
            None,
        )
        .inspect(crate::logging::raster_read)
        .map_err(|e| {
            crate::logging::gdal_read_error(format!("read source validation window: {e}"))
        })?;
    let got = actual
        .read_as::<T>((0, 0), size, size, None)
        .inspect(crate::logging::raster_read)
        .map_err(|e| {
            crate::logging::gdal_read_error(format!("read output validation window: {e}"))
        })?;
    if let Some(statistics) = statistics {
        statistics.observe(index, got.data(), false)?;
    }
    Ok(expected
        .data()
        .iter()
        .zip(got.data())
        .all(|(a, b)| a.same(*b)))
}

fn check_files(root: &Path, expected: &BTreeSet<String>) -> Result<(), String> {
    let mut found = BTreeSet::new();
    for split in ["train", "val", "test"] {
        for kind in ["images", "labels"] {
            let directory = root.join(split).join(kind);
            for entry in fs::read_dir(&directory)
                .map_err(|e| format!("list {}: {e}", directory.display()))?
            {
                let entry = entry.map_err(|e| format!("list output file: {e}"))?;
                if !entry
                    .file_type()
                    .map_err(|e| format!("output type: {e}"))?
                    .is_file()
                {
                    return Err(format!(
                        "unexpected output directory or link: {}",
                        entry.path().display()
                    ));
                }
                found.insert(format!(
                    "{split}/{kind}/{}",
                    entry.file_name().to_string_lossy()
                ));
            }
        }
    }
    if &found != expected {
        return Err("delivered patch file set differs from manifest".into());
    }
    Ok(())
}

fn check_spatial_leakage(patches: &[CheckedPatch], guard: f64) -> Result<u64, String> {
    let tree = RTree::bulk_load(
        patches
            .iter()
            .enumerate()
            .map(|(index, patch)| IndexedPatch {
                index,
                envelope: envelope(&patch.footprint, 0.0),
            })
            .collect(),
    );
    let mut compared = 0u64;
    for (index, patch) in patches.iter().enumerate() {
        for candidate in tree.locate_in_envelope_intersecting(&envelope(&patch.footprint, guard)) {
            if candidate.index <= index {
                continue;
            }
            let other = &patches[candidate.index];
            if other.split == patch.split {
                continue;
            }
            compared += 1;
            if patch.footprint.intersects(&other.footprint)
                || patch.footprint.distance_meters(&other.footprint) < guard
            {
                tracing::error!(error_code = "SPATIAL_LEAKAGE", patch_id = %patch.patch_id,
                    other_patch_id = %other.patch_id, guard_meters = guard,
                    "cross-split spatial leakage");
                return Err(format!(
                    "cross-split spatial leakage: {} and {}",
                    patch.patch_id, other.patch_id
                ));
            }
        }
    }
    Ok(compared)
}

fn envelope(footprint: &PlanningFootprint, expand: f64) -> AABB<[f64; 2]> {
    AABB::from_corners(
        [footprint.bbox.min_x - expand, footprint.bbox.min_y - expand],
        [footprint.bbox.max_x + expand, footprint.bbox.max_y + expand],
    )
}

fn same_bbox(
    batch: &RecordBatch,
    row: usize,
    bbox: &crate::geometry::BBox,
) -> Result<bool, String> {
    Ok(
        (float(batch, "world_min_x", row)? - bbox.min_x).abs() <= 1e-7
            && (float(batch, "world_min_y", row)? - bbox.min_y).abs() <= 1e-7
            && (float(batch, "world_max_x", row)? - bbox.max_x).abs() <= 1e-7
            && (float(batch, "world_max_y", row)? - bbox.max_y).abs() <= 1e-7,
    )
}

fn string<'a>(batch: &'a RecordBatch, name: &str, row: usize) -> Result<&'a str, String> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing manifest column: {name}"))?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| format!("invalid manifest type: {name}"))?;
    if array.is_null(row) {
        return Err(format!("null required manifest field: {name}"));
    }
    Ok(array.value(row))
}
fn optional_string<'a>(
    batch: &'a RecordBatch,
    name: &str,
    row: usize,
) -> Result<Option<&'a str>, String> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing manifest column: {name}"))?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| format!("invalid manifest type: {name}"))?;
    Ok((!array.is_null(row)).then(|| array.value(row)))
}
fn integer(batch: &RecordBatch, name: &str, row: usize) -> Result<u32, String> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing manifest column: {name}"))?
        .as_any()
        .downcast_ref::<UInt32Array>()
        .ok_or_else(|| format!("invalid manifest type: {name}"))?;
    Ok(array.value(row))
}
fn uint64(batch: &RecordBatch, name: &str, row: usize) -> Result<u64, String> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing manifest column: {name}"))?
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| format!("invalid manifest type: {name}"))?;
    Ok(array.value(row))
}
fn float(batch: &RecordBatch, name: &str, row: usize) -> Result<f64, String> {
    let array = batch
        .column_by_name(name)
        .ok_or_else(|| format!("missing manifest column: {name}"))?
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| format!("invalid manifest type: {name}"))?;
    Ok(array.value(row))
}
fn spatial_ref(wkt: &str) -> Result<SpatialRef, String> {
    let mut crs = SpatialRef::from_wkt(wkt).map_err(|e| format!("parse validation CRS: {e}"))?;
    crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    Ok(crs)
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
}
fn file_sha256(path: &Path) -> Result<String, String> {
    let mut source = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = source
            .read(&mut buffer)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(id: &str, split: Split, x: u32) -> CheckedPatch {
        let crs = SpatialRef::from_epsg(32633).unwrap();
        let native =
            Footprint::from_window([500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0], x, 0, 10, 10)
                .unwrap();
        CheckedPatch {
            patch_id: id.into(),
            split,
            footprint: to_planning_footprint(&native, &crs, &crs).unwrap(),
        }
    }

    #[test]
    fn independent_spatial_check_rejects_overlap_and_guard_violation() {
        assert!(
            check_spatial_leakage(
                &[patch("a", Split::Train, 0), patch("b", Split::Val, 9)],
                0.0
            )
            .is_err()
        );
        assert!(
            check_spatial_leakage(
                &[patch("a", Split::Train, 0), patch("b", Split::Val, 13)],
                4.0
            )
            .is_err()
        );
        assert!(
            check_spatial_leakage(
                &[patch("a", Split::Train, 0), patch("b", Split::Val, 13)],
                3.0
            )
            .is_ok()
        );
        assert!(
            check_spatial_leakage(
                &[patch("a", Split::Train, 0), patch("b", Split::Train, 9)],
                4.0
            )
            .is_ok()
        );
    }
}
