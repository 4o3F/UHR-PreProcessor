//! Window-only extraction from a verified immutable plan, with worker-local handles.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use gdal::{
    Dataset, DriverManager, Metadata,
    raster::{Buffer, GdalDataType, GdalType, RasterCreationOptions},
    spatial_ref::SpatialRef,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    budget::{ExtractionBudget, GdalCacheGuard},
    config::LoadedConfig,
    discovery::{SceneMetadata, discover},
    gsd::GsdCalculator,
    label_cache::verified_cache_path,
    manifest::{ManifestRow, ManifestWriter},
    retry::PatchError,
    split_plan::{ExtractionTask, PlanSummary, RejectionRecord, Split},
    state_store::TaskLedger,
    training_stats::{PatchAccumulator, PatchStatistics, Sample, TrainingStatistics},
};

#[derive(Debug, Serialize)]
pub struct ExtractionSummary {
    pub schema_version: u32,
    pub config_hash: String,
    pub plan_sha256: String,
    pub planned_count: u64,
    pub completed_count: u64,
    pub rejected_nodata_count: u64,
    pub split_counts: [u64; 3],
    pub class_histogram: Vec<u64>,
}

#[derive(Debug, Serialize)]
struct SplitStatistics {
    patch_count: u64,
    pixel_count: u64,
    class_histogram: Vec<u64>,
    class_ratio: Vec<f64>,
    valid_ratio_distribution: [u64; 10],
    nodata_ratio_distribution: [u64; 10],
    base_patch_count: u64,
    augmented_patch_count: u64,
    augmentation_expansion_ratio: f64,
}

impl SplitStatistics {
    fn new(class_count: usize) -> Self {
        Self {
            patch_count: 0,
            pixel_count: 0,
            class_histogram: vec![0; class_count],
            class_ratio: vec![0.0; class_count],
            valid_ratio_distribution: [0; 10],
            nodata_ratio_distribution: [0; 10],
            base_patch_count: 0,
            augmented_patch_count: 0,
            augmentation_expansion_ratio: 0.0,
        }
    }

    fn add(&mut self, task: &ExtractionTask, nodata_ratio: f64) {
        self.patch_count += 1;
        self.base_patch_count += 1;
        self.pixel_count += u64::from(task.width) * u64::from(task.height);
        for (destination, count) in self.class_histogram.iter_mut().zip(&task.class_histogram) {
            *destination += count;
        }
        self.valid_ratio_distribution[ratio_bucket(task.valid_ratio)] += 1;
        self.nodata_ratio_distribution[ratio_bucket(nodata_ratio)] += 1;
    }

    fn finish(&mut self) {
        if self.pixel_count > 0 {
            self.class_ratio = self
                .class_histogram
                .iter()
                .map(|count| *count as f64 / self.pixel_count as f64)
                .collect();
        }
    }
}

pub(crate) fn ratio_bucket(ratio: f64) -> usize {
    ((ratio * 10.0) as usize).min(9)
}

pub fn extract(config: &LoadedConfig) -> Result<ExtractionSummary, String> {
    extract_with_state(config, None)
}

/// With a task ledger, reuse the registered checkpoint. Embedding callers must
/// hold `ProcessLock::workspace` and `ProcessLock::output` for the entire run,
/// including state reconciliation and task registration, as the CLI does.
pub fn extract_with_state(
    config: &LoadedConfig,
    ledger: Option<&TaskLedger>,
) -> Result<ExtractionSummary, String> {
    let result = crate::logging::stage("extract", "EXTRACTION_FAILED", || {
        extract_inner(config, ledger)
    });
    if let (Err(error), Some(ledger)) = (&result, ledger)
        && let Err(state_error) = ledger.abort(error)
    {
        tracing::error!(error_code="STATE_TASK_ABORT_FAILED",error=%state_error,"could not finalize discarded tasks");
    }
    result
}

fn extract_inner(
    config: &LoadedConfig,
    ledger: Option<&TaskLedger>,
) -> Result<ExtractionSummary, String> {
    let plan: PlanSummary = read_json(&config.work_root.join("plan.json"))?;
    let plan_path = config.work_root.join("extraction_plan.jsonl");
    if plan.schema_version != 1
        || plan.algorithm_version != 1
        || plan.config_hash != config.config_hash
        || file_sha256(&plan_path)? != plan.plan_sha256
        || file_sha256(&config.work_root.join("plan_rejections.jsonl"))? != plan.rejections_sha256
    {
        return Err("plan schema, config, or record hash mismatch".into());
    }
    let catalogue = discover(config)?;
    let fingerprints: Vec<_> = catalogue
        .scenes
        .iter()
        .map(|scene| (scene.scene_id.clone(), scene.source_fingerprint.clone()))
        .collect();
    if fingerprints != plan.source_fingerprints {
        return Err("plan source fingerprints do not match current inputs".into());
    }
    if ledger.is_none() && config.output_root.exists() {
        return Err(format!(
            "output root already exists; refusing to overwrite: {}",
            config.output_root.display()
        ));
    }
    let budget = crate::logging::stage("extraction-budget", "EXTRACTION_BUDGET_FAILED", || {
        ExtractionBudget::new(config, &catalogue.scenes, &plan)
    })?;
    tracing::info!(
        memory_budget_bytes = config.memory_budget_bytes,
        reserved_bytes = budget.reserved,
        inflight_capacity_bytes = budget.capacity,
        gdal_cache_bytes = config.gdal_cache_bytes,
        manifest_buffer_bytes = config.manifest_buffer_bytes,
        manifest_rows = budget.manifest_rows,
        queue_capacity = config.queue_capacity,
        "extraction budget admitted"
    );
    crate::logging::pipeline_budget(
        budget.capacity,
        config.memory_budget_bytes,
        budget.manifest_rows,
    );
    let _cache_guard = GdalCacheGuard::set(config.gdal_cache_bytes)?;
    let parent = config
        .output_root
        .parent()
        .ok_or("output root has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("create output parent: {e}"))?;
    let name = config
        .output_root
        .file_name()
        .ok_or("output root has no file name")?
        .to_string_lossy();
    let checkpoint = if ledger.is_some() {
        Some(crate::recovery::Checkpoint::prepare(config, &plan)?)
    } else {
        None
    };
    let temporary = checkpoint
        .as_ref()
        .map(|c| c.root.clone())
        .unwrap_or_else(|| parent.join(format!(".{name}.extract-{}.tmp", std::process::id())));
    if checkpoint.is_none() && temporary.exists() {
        return Err(format!(
            "temporary output already exists: {}",
            temporary.display()
        ));
    }
    if checkpoint.is_none() {
        fs::create_dir(&temporary).map_err(|e| format!("create temporary output: {e}"))?;
    }
    let result = extract_into(
        config,
        &plan,
        &catalogue.scenes,
        &plan_path,
        &temporary,
        &budget,
        ledger,
    );
    match result {
        Ok(summary) => {
            if config.output_root.exists() {
                discard_temporary(&temporary, checkpoint.as_ref());
                return Err("output root appeared during extraction".into());
            }
            if let Err(error) = fs::rename(&temporary, &config.output_root) {
                discard_temporary(&temporary, checkpoint.as_ref());
                return Err(format!("publish dataset: {error}"));
            }
            tracing::info!(
                completed = summary.completed_count,
                rejected_nodata = summary.rejected_nodata_count,
                planned = summary.planned_count,
                "extraction summary"
            );
            Ok(summary)
        }
        Err(error) => {
            discard_temporary(&temporary, checkpoint.as_ref());
            Err(error)
        }
    }
}

fn discard_temporary(root: &Path, checkpoint: Option<&crate::recovery::Checkpoint>) {
    if let Some(checkpoint) = checkpoint {
        checkpoint.discard();
    } else {
        let _ = fs::remove_dir_all(root);
    }
}

fn extract_into(
    config: &LoadedConfig,
    plan: &PlanSummary,
    scenes: &[SceneMetadata],
    plan_path: &Path,
    root: &Path,
    budget: &ExtractionBudget,
    ledger: Option<&TaskLedger>,
) -> Result<ExtractionSummary, String> {
    let metadata = root.join("metadata");
    fs::create_dir_all(&metadata).map_err(|e| format!("create metadata directory: {e}"))?;
    for split in ["train", "val", "test"] {
        for kind in ["images", "labels"] {
            fs::create_dir_all(root.join(split).join(kind))
                .map_err(|e| format!("create {split}/{kind}: {e}"))?;
        }
    }
    let mut manifest = ManifestWriter::create(
        &metadata.join("manifest.parquet"),
        config.manifest_buffer_bytes,
        budget.manifest_rows,
    )?;
    let mut summary = ExtractionSummary {
        schema_version: 1,
        config_hash: config.config_hash.clone(),
        plan_sha256: plan.plan_sha256.clone(),
        planned_count: plan.task_count,
        completed_count: 0,
        rejected_nodata_count: 0,
        split_counts: [0; 3],
        class_histogram: vec![0; config.classes.len()],
    };
    let mut split_stats = [
        SplitStatistics::new(config.classes.len()),
        SplitStatistics::new(config.classes.len()),
        SplitStatistics::new(config.classes.len()),
    ];
    let mut scene_lookup = BTreeMap::new();
    for scene in scenes {
        scene_lookup.insert(scene.scene_id.as_str(), scene);
    }
    let assignments: BTreeMap<_, _> = plan
        .assignments
        .iter()
        .map(|item| (item.spatial_unit_id.as_str(), item.split))
        .collect();
    if assignments.len() != plan.assignments.len() {
        return Err("duplicate spatial unit assignment in plan".into());
    }
    let file = fs::File::open(plan_path).map_err(|e| format!("open plan: {e}"))?;
    let mut seen = 0u64;
    let mut training_statistics = TrainingStatistics::new(config);
    tracing::info!(workers = config.workers, "extraction worker pool started");
    crate::scheduler::execute(
        BufReader::new(file),
        crate::scheduler::ScheduleLimits {
            workers: config.workers,
            queue_capacity: config.queue_capacity,
            capacity_bytes: budget.capacity,
            line_limit: budget.line_limit,
        },
        |task| budget.weight(task),
        |_| WorkerState::new(),
        |worker, tasks| {
            process_chunk(
                worker,
                config,
                &scene_lookup,
                &assignments,
                root,
                tasks,
                ledger,
            )
        },
        |results| results.len(),
        |results| {
            for PatchResult {
                task,
                row,
                ratio,
                training,
            } in results
            {
                if let Some(training) = training {
                    let scene = scene_lookup
                        .get(task.scene_id.as_str())
                        .ok_or("unknown training statistics scene")?;
                    training_statistics.merge(scene, &training)?;
                }
                seen += 1;
                if row.status == "REJECTED" {
                    summary.rejected_nodata_count += 1;
                } else {
                    summary.completed_count += 1;
                    let index = task.split.index();
                    summary.split_counts[index] += 1;
                    split_stats[index].add(&task, ratio);
                    for (dst, src) in summary
                        .class_histogram
                        .iter_mut()
                        .zip(&task.class_histogram)
                    {
                        *dst += src;
                    }
                }
                manifest.push(row)?;
                if seen.is_multiple_of(1024) {
                    tracing::info!(
                        processed = seen,
                        completed = summary.completed_count,
                        rejected_nodata = summary.rejected_nodata_count,
                        total = plan.task_count,
                        "extraction progress"
                    );
                }
            }
            Ok(())
        },
    )?;
    if seen != plan.task_count
        || summary.completed_count + summary.rejected_nodata_count != plan.task_count
    {
        return Err("extraction task count mismatch".into());
    }
    for (index, count) in summary.split_counts.iter().enumerate() {
        if config.split_ratios[index] > 0.0 && *count == 0 {
            return Err(format!(
                "split {} has no delivered patches after image nodata filtering",
                ["train", "val", "test"][index]
            ));
        }
    }
    for scene in scenes {
        if config.source_fingerprint(&scene.image.path, &scene.label.path)?
            != scene.source_fingerprint
        {
            return Err(format!(
                "source changed during extraction: {}",
                scene.scene_id
            ));
        }
    }
    manifest.finish()?;
    for stats in &mut split_stats {
        stats.finish();
    }
    let mut rejection_reasons = BTreeMap::<String, u64>::new();
    for line in BufReader::new(
        fs::File::open(config.work_root.join("plan_rejections.jsonl"))
            .map_err(|e| format!("open plan rejections: {e}"))?,
    )
    .lines()
    {
        let record: RejectionRecord =
            serde_json::from_str(&line.map_err(|e| format!("read plan rejection: {e}"))?)
                .map_err(|e| format!("parse plan rejection: {e}"))?;
        *rejection_reasons.entry(record.reason).or_default() += 1;
    }
    *rejection_reasons
        .entry("REJECTED_IMAGE_NODATA".into())
        .or_default() += summary.rejected_nodata_count;
    write_json(
        &metadata.join("training_stats.json"),
        &training_statistics.report(config, &plan.plan_sha256, scenes),
    )?;
    write_json(
        &metadata.join("dataset.json"),
        &serde_json::json!({
            "schema_version": 1,
            "config_hash": config.config_hash,
            "plan_sha256": plan.plan_sha256,
            "source_fingerprints": plan.source_fingerprints,
            "base_only": true,
        }),
    )?;
    write_json(
        &metadata.join("classes.json"),
        &serde_json::json!({
            "schema_version": 1,
            "classes": config.classes,
            "valid_class_ids": config.valid_class_ids,
        }),
    )?;
    write_json(
        &metadata.join("split.json"),
        &serde_json::json!({
            "schema_version": 1,
            "ratios": config.split_ratios,
            "seed": config.seed,
            "assignments": plan.assignments,
            "planned_split_counts": plan.split_counts,
            "completed_split_counts": summary.split_counts,
        }),
    )?;
    write_json(
        &metadata.join("stats.json"),
        &serde_json::json!({
            "schema_version": 1,
            "scene_count": scenes.len(),
            "candidate_count": plan.task_count + plan.rejected_count,
            "accepted_count": summary.completed_count,
            "rejected_count": plan.rejected_count + summary.rejected_nodata_count,
            "planned_count": plan.task_count,
            "completed_count": summary.completed_count,
            "rejected_nodata_count": summary.rejected_nodata_count,
            "split_counts": summary.split_counts,
            "class_histogram": summary.class_histogram,
            "per_split": {"train": split_stats[0], "val": split_stats[1], "test": split_stats[2]},
            "rejection_reasons": rejection_reasons,
            "ratio_distribution_bins": "[0.0,0.1),...,[0.8,0.9),[0.9,1.0]",
            "training_statistics": {"path":"metadata/training_stats.json","scope":"completed_train_base_patches",
                "global_available":config.training_band_names.is_some()},
        }),
    )?;
    write_json(
        &metadata.join("run.json"),
        &serde_json::json!({
            "schema_version": 1,
            "mode": if config.workers == 1 { "serial" } else { "parallel" },
            "workers": config.workers,
            "memory_budget_bytes": config.memory_budget_bytes,
            "gdal_cache_bytes": config.gdal_cache_bytes,
            "manifest_buffer_bytes": config.manifest_buffer_bytes,
            "queue_capacity": config.queue_capacity,
            "max_retries": config.max_retries,
            "retry_delay_ms": config.retry_delay_ms,
            "software_version": env!("CARGO_PKG_VERSION"),
            "fingerprint_mode": config.fingerprint_mode,
            "config_hash": config.config_hash,
            "plan_sha256": plan.plan_sha256,
        }),
    )?;
    Ok(summary)
}

struct WorkerState {
    scene_id: String,
    image: Option<Dataset>,
    label: Option<Dataset>,
    gsd: Option<GsdCalculator>,
}

impl WorkerState {
    fn new() -> Result<Self, String> {
        // Only the current dedicated worker thread is affected. No Dataset is
        // created on, or shared with, the scheduler/collector thread.
        gdal::config::set_thread_local_config_option("GDAL_NUM_THREADS", "1")
            .map_err(|e| format!("set worker GDAL threads: {e}"))?;
        Ok(Self {
            scene_id: String::new(),
            image: None,
            label: None,
            gsd: None,
        })
    }
}

struct PatchResult {
    task: ExtractionTask,
    row: ManifestRow,
    ratio: f64,
    training: Option<PatchStatistics>,
}

fn process_chunk(
    worker: &mut WorkerState,
    config: &LoadedConfig,
    scenes: &BTreeMap<&str, &SceneMetadata>,
    assignments: &BTreeMap<&str, Split>,
    root: &Path,
    tasks: Vec<ExtractionTask>,
    ledger: Option<&TaskLedger>,
) -> Result<Vec<PatchResult>, String> {
    let scene_id = tasks
        .first()
        .ok_or("empty extraction chunk")?
        .scene_id
        .clone();
    crate::logging::context(
        tracing::error_span!("scene", scene_id = %scene_id),
        "EXTRACTION_SCENE_FAILED",
        || {
            let scene = scenes
                .get(scene_id.as_str())
                .ok_or_else(|| format!("plan references unknown scene: {scene_id}"))?;
            let mut results = Vec::with_capacity(tasks.len());
            for task in tasks {
                let (row, training) = crate::logging::context(
                    tracing::error_span!("patch", patch_id = %task.patch_id),
                    "EXTRACTION_PATCH_FAILED",
                    || {
                        crate::retry::patch(
                            config.max_retries,
                            config.retry_delay_ms,
                            &task.patch_id,
                            ledger,
                            |_| {
                                let result = (|| {
                                    validate_task(config, scene, &task)
                                        .map_err(PatchError::fatal)?;
                                    if assignments.get(task.spatial_unit_id.as_str())
                                        != Some(&task.split)
                                    {
                                        return Err(PatchError::fatal(format!(
                                            "plan task split differs from spatial unit assignment: {}",
                                            task.patch_id
                                        )));
                                    }
                                    if scene_id != worker.scene_id {
                                        let cache_path = verified_cache_path(config, scene)
                                            .map_err(PatchError::fatal)?;
                                        let image =
                                            Dataset::open(&scene.image.path).map_err(|e| {
                                                PatchError::io(format!(
                                                    "open source image {scene_id}: {e}"
                                                ))
                                            })?;
                                        let label = Dataset::open(&cache_path).map_err(|e| {
                                            PatchError::io(format!(
                                                "open label cache {}: {e}",
                                                cache_path.display()
                                            ))
                                        })?;
                                        let crs = image.spatial_ref().map_err(|e| {
                                            PatchError::fatal(format!("GSD source CRS: {e}"))
                                        })?;
                                        worker.gsd = Some(
                                            GsdCalculator::new(&crs).map_err(PatchError::fatal)?,
                                        );
                                        worker.image = Some(image);
                                        worker.label = Some(label);
                                        worker.scene_id.clone_from(&scene_id);
                                        tracing::debug!("worker source handles opened");
                                    }
                                    let image = worker.image.as_ref().expect("worker image opened");
                                    let label = worker.label.as_ref().expect("worker label opened");
                                    let validity = image_validity(image, &task)?;
                                    let ratio = validity.ratio;
                                    let mut statistics = if task.split == Split::Train
                                        && ratio <= config.max_nodata_ratio
                                    {
                                        Some(PatchAccumulator::new(
                                            validity.statistics_invalid,
                                            image.raster_count(),
                                            config.classes.len(),
                                        ))
                                    } else {
                                        None
                                    };
                                    let center = [
                                        f64::from(task.pixel_x) + f64::from(task.width) / 2.0,
                                        f64::from(task.pixel_y) + f64::from(task.height) / 2.0,
                                    ];
                                    let gsd = worker
                                        .gsd
                                        .as_ref()
                                        .expect("worker GSD opened")
                                        .at_center(scene.geotransform, center)
                                        .map_err(PatchError::fatal)?;
                                    let mut row = ManifestRow::from_task(
                                        &task,
                                        scene,
                                        &config.config_hash,
                                        ratio,
                                        gsd,
                                    );
                                    if ratio > config.max_nodata_ratio {
                                        if ledger.is_some() {
                                            remove_patch_pair(
                                                &root.join(&task.output_image_path),
                                                &root.join(&task.output_label_path),
                                            )?;
                                        }
                                        row.status = "REJECTED".into();
                                        row.rejection_reason = Some("REJECTED_IMAGE_NODATA".into());
                                    } else {
                                        let image_path = root.join(&task.output_image_path);
                                        let label_path = root.join(&task.output_label_path);
                                        let reused = ledger.is_some()
                                            && reuse_patch_pair(
                                                image,
                                                label,
                                                scene,
                                                &task,
                                                &image_path,
                                                &label_path,
                                                statistics.as_mut(),
                                            )?;
                                        if reused {
                                            crate::logging::patch_reused();
                                            tracing::debug!("verified existing patch pair reused");
                                        } else {
                                            if let Some(statistics) = &mut statistics {
                                                statistics.reset();
                                            }
                                            write_patch_pair(
                                                image,
                                                label,
                                                scene,
                                                &task,
                                                &image_path,
                                                &label_path,
                                                statistics.as_mut(),
                                            )?;
                                        }
                                        row.image_path = Some(task.output_image_path.clone());
                                        row.label_path = Some(task.output_label_path.clone());
                                    }
                                    tracing::debug!(status = %row.status, "patch processed");
                                    let skipped = row.status == "REJECTED";
                                    Ok(((row, statistics.map(|s| s.statistics)), skipped))
                                })();
                                if result.is_err() {
                                    // A failed GDAL read may leave failed blocks in
                                    // its cache. Retry with fresh worker handles.
                                    worker.image = None;
                                    worker.label = None;
                                    worker.gsd = None;
                                    worker.scene_id.clear();
                                }
                                result
                            },
                        )
                    },
                )?;
                let ratio = row.image_nodata_ratio;
                crate::logging::work_item(
                    "extract",
                    if row.status == "REJECTED" {
                        "REJECTED_IMAGE_NODATA"
                    } else {
                        "COMPLETED"
                    },
                );
                results.push(PatchResult {
                    task,
                    row,
                    ratio,
                    training,
                });
            }
            Ok(results)
        },
    )
}

fn validate_task(
    config: &LoadedConfig,
    scene: &SceneMetadata,
    task: &ExtractionTask,
) -> Result<(), String> {
    let split = match task.split {
        Split::Train => "train",
        Split::Val => "val",
        Split::Test => "test",
    };
    if task.scene_group_id != scene.scene_group_id
        || task.width != config.patch_width
        || task.height != config.patch_height
        || task
            .pixel_x
            .checked_add(task.width)
            .is_none_or(|end| end > scene.width)
        || task
            .pixel_y
            .checked_add(task.height)
            .is_none_or(|end| end > scene.height)
        || task.class_histogram.len() != config.classes.len()
        || task.output_image_path != format!("{split}/images/{}.tif", task.patch_id)
        || task.output_label_path != format!("{split}/labels/{}.tif", task.patch_id)
        || task.patch_id.is_empty()
        || !task.patch_id.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(format!(
            "invalid or unsafe extraction task: {}",
            task.patch_id
        ));
    }
    Ok(())
}

struct ImageValidity {
    ratio: f64,
    statistics_invalid: Vec<bool>,
}

fn image_validity(source: &Dataset, task: &ExtractionTask) -> Result<ImageValidity, String> {
    window_validity(source, &ImageWindow::from(task))
}

pub(crate) fn window_nodata_ratio(source: &Dataset, window: &ImageWindow) -> Result<f64, String> {
    window_validity(source, window).map(|validity| validity.ratio)
}

fn window_validity(source: &Dataset, task: &ImageWindow) -> Result<ImageValidity, String> {
    let pixel_count = (task.width as usize) * (task.height as usize);
    let mut invalid = vec![false; pixel_count];
    let mut nonfinite = vec![false; pixel_count];
    for index in 1..=source.raster_count() {
        let band = source
            .rasterband(index)
            .map_err(|e| format!("image band {index}: {e}"))?;
        let nodata = band.no_data_value();
        let flags = band.mask_flags().map_err(|e| format!("mask flags: {e}"))?;
        // A generated nodata mask repeats the exact checks below and can cause
        // another native-block read. Explicit masks and alpha still contribute.
        if !flags.is_all_valid() && !(flags.is_nodata() && nodata.is_some()) {
            let mask = band
                .open_mask_band()
                .map_err(|e| format!("open mask: {e}"))?
                .read_as::<u8>(
                    (task.pixel_x as isize, task.pixel_y as isize),
                    (task.width as usize, task.height as usize),
                    (task.width as usize, task.height as usize),
                    None,
                )
                .inspect(crate::logging::raster_read)
                .map_err(|e| crate::logging::gdal_read_error(format!("read image mask: {e}")))?;
            for (dst, value) in invalid.iter_mut().zip(mask.data()) {
                *dst |= *value == 0;
            }
        }
        let size = (task.width as usize, task.height as usize);
        let origin = (task.pixel_x as isize, task.pixel_y as isize);
        match band.band_type() {
            #[cfg(gdal_has_int64)]
            GdalDataType::UInt64 => {
                if let Some(nodata) = band.no_data_value_u64() {
                    let values = band
                        .read_as::<u64>(origin, size, size, None)
                        .inspect(crate::logging::raster_read)
                        .map_err(|e| {
                            crate::logging::gdal_read_error(format!(
                                "read UInt64 nodata window: {e}"
                            ))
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
                            crate::logging::gdal_read_error(format!(
                                "read Int64 nodata window: {e}"
                            ))
                        })?;
                    for (dst, value) in invalid.iter_mut().zip(values.data()) {
                        *dst |= *value == nodata;
                    }
                }
            }
            _ if nodata.is_some() || band.band_type().is_floating() => {
                let values = band
                    .read_as::<f64>(origin, size, size, None)
                    .inspect(crate::logging::raster_read)
                    .map_err(|e| {
                        crate::logging::gdal_read_error(format!("read image nodata window: {e}"))
                    })?;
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
    let ratio = invalid.iter().filter(|value| **value).count() as f64 / pixel_count as f64;
    for (invalid, nonfinite) in invalid.iter_mut().zip(nonfinite) {
        *invalid |= nonfinite;
    }
    Ok(ImageValidity {
        ratio,
        statistics_invalid: invalid,
    })
}

fn write_patch_pair(
    source: &Dataset,
    label: &Dataset,
    scene: &SceneMetadata,
    task: &ExtractionTask,
    image_path: &Path,
    label_path: &Path,
    mut statistics: Option<&mut PatchAccumulator>,
) -> Result<(), PatchError> {
    let image_temp = temporary_patch_path(image_path)?;
    let label_temp = temporary_patch_path(label_path)?;
    let result = (|| {
        write_window(source, scene, task, &image_temp)?;
        write_window(label, scene, task, &label_temp)?;
        ensure_self_contained(&image_temp).map_err(PatchError::fatal)?;
        ensure_self_contained(&label_temp).map_err(PatchError::fatal)?;
        verify_window(
            source,
            scene,
            task,
            &image_temp,
            statistics.as_deref_mut(),
            false,
        )?;
        verify_window(label, scene, task, &label_temp, statistics, true)?;
        fs::rename(&image_temp, image_path).map_err(|e| format!("publish image patch: {e}"))?;
        fs::rename(&label_temp, label_path).map_err(|e| format!("publish label patch: {e}"))?;
        for path in [image_path, label_path] {
            fs::File::open(path)
                .and_then(|f| f.sync_all())
                .map_err(|e| format!("sync patch {}: {e}", path.display()))?;
        }
        Ok(())
    })();
    if result.is_err() {
        for path in [&image_temp, &label_temp, image_path, label_path] {
            let _ = fs::remove_file(path);
            for suffix in [".msk", ".aux.xml"] {
                let sidecar = path.with_file_name(format!(
                    "{}{suffix}",
                    path.file_name()
                        .expect("validated patch path")
                        .to_string_lossy()
                ));
                let _ = fs::remove_file(sidecar);
            }
        }
    }
    result
}

fn reuse_patch_pair(
    source: &Dataset,
    label: &Dataset,
    scene: &SceneMetadata,
    task: &ExtractionTask,
    image_path: &Path,
    label_path: &Path,
    mut statistics: Option<&mut PatchAccumulator>,
) -> Result<bool, String> {
    let exists = image_path.exists() || label_path.exists();
    let valid = if image_path.is_file() && label_path.is_file() {
        (|| {
            ensure_self_contained(image_path)?;
            ensure_self_contained(label_path)?;
            verify_window(
                source,
                scene,
                task,
                image_path,
                statistics.as_deref_mut(),
                false,
            )
            .map_err(|e| e.to_string())?;
            verify_window(label, scene, task, label_path, statistics, true)
                .map_err(|e| e.to_string())
        })()
    } else {
        Err("incomplete patch pair".into())
    };
    if valid.is_ok() {
        remove_patch_files(&temporary_patch_path(image_path)?)?;
        remove_patch_files(&temporary_patch_path(label_path)?)?;
        return Ok(true);
    }
    if exists {
        tracing::warn!(error_code="RECOVERY_PATCH_INVALID",error=%valid.unwrap_err(),"existing pair will be rebuilt");
    }
    remove_patch_pair(image_path, label_path)?;
    Ok(false)
}

fn remove_patch_pair(image: &Path, label: &Path) -> Result<(), String> {
    for path in [image, label] {
        remove_patch_files(path)?;
        remove_patch_files(&temporary_patch_path(path)?)?;
    }
    Ok(())
}
pub(crate) fn remove_patch_files(path: &Path) -> Result<(), String> {
    for path in [
        path.to_path_buf(),
        path.with_file_name(format!(
            "{}.msk",
            path.file_name()
                .ok_or("patch has no name")?
                .to_string_lossy()
        )),
        path.with_file_name(format!(
            "{}.aux.xml",
            path.file_name()
                .ok_or("patch has no name")?
                .to_string_lossy()
        )),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("clean incomplete patch {}: {e}", path.display())),
        }
    }
    Ok(())
}

pub(crate) fn ensure_self_contained(path: &Path) -> Result<(), String> {
    for suffix in [".msk", ".aux.xml"] {
        let sidecar = path.with_file_name(format!(
            "{}{}",
            path.file_name()
                .ok_or("patch has no name")?
                .to_string_lossy(),
            suffix
        ));
        if sidecar.exists() {
            return Err(format!(
                "patch metadata escaped to sidecar {}; cannot publish a self-contained pair",
                sidecar.display()
            ));
        }
    }
    Ok(())
}

fn temporary_patch_path(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or("patch path has no name")?
        .to_string_lossy();
    Ok(path.with_file_name(format!(".{name}.tmp.tif")))
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct ImageWindow {
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
}

impl From<&ExtractionTask> for ImageWindow {
    fn from(task: &ExtractionTask) -> Self {
        Self {
            pixel_x: task.pixel_x,
            pixel_y: task.pixel_y,
            width: task.width,
            height: task.height,
        }
    }
}

pub(crate) struct RasterReference<'a> {
    pub scene_id: &'a str,
    pub geotransform: [f64; 6],
    pub crs_wkt: &'a str,
}

impl<'a> From<&'a SceneMetadata> for RasterReference<'a> {
    fn from(scene: &'a SceneMetadata) -> Self {
        Self {
            scene_id: &scene.scene_id,
            geotransform: scene.geotransform,
            crs_wkt: &scene.crs_wkt,
        }
    }
}

fn write_window(
    source: &Dataset,
    scene: &SceneMetadata,
    task: &ExtractionTask,
    path: &Path,
) -> Result<(), PatchError> {
    crate::raster_copy::write_window(
        source,
        &RasterReference::from(scene),
        &ImageWindow::from(task),
        path,
    )
}

pub(crate) fn write_raster_window(
    source: &Dataset,
    scene: &RasterReference<'_>,
    task: &ImageWindow,
    path: &Path,
) -> Result<(), PatchError> {
    let dtype = source
        .rasterband(1)
        .map_err(|e| format!("source band: {e}"))?
        .band_type();
    for index in 2..=source.raster_count() {
        if source
            .rasterband(index)
            .map_err(|e| format!("source band: {e}"))?
            .band_type()
            != dtype
        {
            return Err(PatchError::fatal(format!(
                "mixed source band dtypes are unsupported: {}",
                scene.scene_id
            )));
        }
    }
    match dtype {
        GdalDataType::UInt8 => write_typed::<u8>(source, scene, task, path),
        #[cfg(gdal_has_int8)]
        GdalDataType::Int8 => write_typed::<i8>(source, scene, task, path),
        GdalDataType::UInt16 => write_typed::<u16>(source, scene, task, path),
        GdalDataType::Int16 => write_typed::<i16>(source, scene, task, path),
        GdalDataType::UInt32 => write_typed::<u32>(source, scene, task, path),
        GdalDataType::Int32 => write_typed::<i32>(source, scene, task, path),
        #[cfg(gdal_has_int64)]
        GdalDataType::UInt64 => write_typed::<u64>(source, scene, task, path),
        #[cfg(gdal_has_int64)]
        GdalDataType::Int64 => write_typed::<i64>(source, scene, task, path),
        GdalDataType::Float32 => write_typed::<f32>(source, scene, task, path),
        GdalDataType::Float64 => write_typed::<f64>(source, scene, task, path),
        other => Err(PatchError::fatal(format!(
            "unsupported image dtype: {other}"
        ))),
    }
}

fn write_typed<T: GdalType + Copy>(
    source: &Dataset,
    scene: &RasterReference<'_>,
    task: &ImageWindow,
    path: &Path,
) -> Result<(), PatchError> {
    let options = RasterCreationOptions::from_iter(["COMPRESS=DEFLATE", "NUM_THREADS=1"]);
    let driver =
        DriverManager::get_driver_by_name("GTiff").map_err(|e| format!("GTiff driver: {e}"))?;
    let mut output = driver
        .create_with_band_type_with_options::<T, _>(
            path,
            task.width as usize,
            task.height as usize,
            source.raster_count(),
            &options,
        )
        .map_err(|e| format!("create patch {}: {e}", path.display()))?;
    let mut transform = scene.geotransform;
    transform[0] += f64::from(task.pixel_x) * transform[1] + f64::from(task.pixel_y) * transform[2];
    transform[3] += f64::from(task.pixel_x) * transform[4] + f64::from(task.pixel_y) * transform[5];
    output
        .set_geo_transform(&transform)
        .map_err(|e| format!("set patch transform: {e}"))?;
    output
        .set_spatial_ref(
            &SpatialRef::from_wkt(scene.crs_wkt).map_err(|e| format!("parse patch CRS: {e}"))?,
        )
        .map_err(|e| format!("set patch CRS: {e}"))?;
    // GDAL derives dataset-wide tuple masks from this metadata. Preserve it
    // rather than losing the mask when no individual band has a nodata value.
    if let Some(tuple) = source.metadata_item("NODATA_VALUES", "") {
        output
            .set_metadata_item("NODATA_VALUES", &tuple, "")
            .map_err(|e| format!("set patch nodata tuple: {e}"))?;
    }
    for index in 1..=source.raster_count() {
        let input_band = source
            .rasterband(index)
            .map_err(|e| format!("source band {index}: {e}"))?;
        let mask = input_band
            .mask_flags()
            .map_err(|e| format!("source mask flags: {e}"))?;
        if !mask.is_all_valid() && !mask.is_nodata() && !mask.is_alpha() && !mask.is_per_dataset() {
            return Err(PatchError::fatal(format!(
                "scene {} has a per-band explicit mask that cannot be preserved in GTiff output",
                scene.scene_id
            )));
        }
        let mut output_band = output
            .rasterband(index)
            .map_err(|e| format!("patch band {index}: {e}"))?;
        let mut buffer: Buffer<T> = input_band
            .read_as(
                (task.pixel_x as isize, task.pixel_y as isize),
                (task.width as usize, task.height as usize),
                (task.width as usize, task.height as usize),
                None,
            )
            .inspect(crate::logging::raster_read)
            .map_err(|e| crate::logging::gdal_read_error(format!("read source window: {e}")))?;
        output_band
            .write(
                (0, 0),
                (task.width as usize, task.height as usize),
                &mut buffer,
            )
            .map_err(|e| format!("write patch window: {e}"))?;
        crate::logging::raster_write(&buffer);
        match input_band.band_type() {
            #[cfg(gdal_has_int64)]
            GdalDataType::UInt64 => {
                if let Some(nodata) = input_band.no_data_value_u64() {
                    output_band
                        .set_no_data_value_u64(Some(nodata))
                        .map_err(|e| format!("set UInt64 nodata: {e}"))?;
                }
            }
            #[cfg(gdal_has_int64)]
            GdalDataType::Int64 => {
                if let Some(nodata) = input_band.no_data_value_i64() {
                    output_band
                        .set_no_data_value_i64(Some(nodata))
                        .map_err(|e| format!("set Int64 nodata: {e}"))?;
                }
            }
            _ => {
                if let Some(nodata) = input_band.no_data_value() {
                    output_band
                        .set_no_data_value(Some(nodata))
                        .map_err(|e| format!("set nodata: {e}"))?;
                }
            }
        }
        output_band
            .set_color_interpretation(input_band.color_interpretation())
            .map_err(|e| format!("set color interpretation: {e}"))?;
        if let Some(scale) = input_band.scale() {
            output_band
                .set_scale(scale)
                .map_err(|e| format!("set band scale: {e}"))?;
        }
        if let Some(offset) = input_band.offset() {
            output_band
                .set_offset(offset)
                .map_err(|e| format!("set band offset: {e}"))?;
        }
    }
    let first = source
        .rasterband(1)
        .map_err(|e| format!("source band 1: {e}"))?;
    let flags = first
        .mask_flags()
        .map_err(|e| format!("source mask flags: {e}"))?;
    if !flags.is_all_valid() && !flags.is_nodata() && !flags.is_alpha() {
        for index in 2..=source.raster_count() {
            let band = source
                .rasterband(index)
                .map_err(|e| format!("source band {index}: {e}"))?;
            if !band
                .mask_flags()
                .map_err(|e| format!("source mask flags: {e}"))?
                .is_per_dataset()
            {
                return Err(PatchError::fatal(format!(
                    "scene {} has inconsistent band masks",
                    scene.scene_id
                )));
            }
        }
        let previous = gdal::config::get_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK", "")
            .map_err(|e| format!("read GDAL mask option: {e}"))?;
        gdal::config::set_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK", "YES")
            .map_err(|e| format!("enable internal TIFF mask: {e}"))?;
        let create_result = output
            .rasterband(1)
            .map_err(|e| format!("output mask band: {e}"))?
            .create_mask_band(true);
        if previous.is_empty() {
            gdal::config::clear_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK")
                .map_err(|e| format!("restore GDAL mask option: {e}"))?;
        } else {
            gdal::config::set_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK", &previous)
                .map_err(|e| format!("restore GDAL mask option: {e}"))?;
        }
        create_result.map_err(|e| format!("create internal TIFF mask: {e}"))?;
        let mut mask = first
            .open_mask_band()
            .map_err(|e| format!("source mask: {e}"))?
            .read_as::<u8>(
                (task.pixel_x as isize, task.pixel_y as isize),
                (task.width as usize, task.height as usize),
                (task.width as usize, task.height as usize),
                None,
            )
            .inspect(crate::logging::raster_read)
            .map_err(|e| crate::logging::gdal_read_error(format!("read source mask: {e}")))?;
        output
            .rasterband(1)
            .map_err(|e| format!("output band: {e}"))?
            .open_mask_band()
            .map_err(|e| format!("output mask: {e}"))?
            .write(
                (0, 0),
                (task.width as usize, task.height as usize),
                &mut mask,
            )
            .map_err(|e| format!("write output mask: {e}"))?;
        crate::logging::raster_write(&mask);
    }
    output
        .flush_cache()
        .map_err(|e| format!("flush patch: {e}"))?;
    Ok(())
}

fn verify_window(
    source: &Dataset,
    scene: &SceneMetadata,
    task: &ExtractionTask,
    path: &Path,
    statistics: Option<&mut PatchAccumulator>,
    label: bool,
) -> Result<(), PatchError> {
    verify_raster_window(
        source,
        &RasterReference::from(scene),
        &ImageWindow::from(task),
        path,
        statistics,
        label,
    )
}

pub(crate) fn verify_image_window(
    source: &Dataset,
    scene: &RasterReference<'_>,
    window: &ImageWindow,
    path: &Path,
) -> Result<PatchStatistics, PatchError> {
    let delivered =
        Dataset::open(path).map_err(|e| format!("reopen patch {}: {e}", path.display()))?;
    let delivered_window = ImageWindow {
        pixel_x: 0,
        pixel_y: 0,
        width: window.width,
        height: window.height,
    };
    let validity = window_validity(&delivered, &delivered_window)?;
    let mut accumulator =
        PatchAccumulator::new(validity.statistics_invalid, delivered.raster_count(), 0);
    verify_raster_window(source, scene, window, path, Some(&mut accumulator), false)?;
    Ok(accumulator.statistics)
}

fn verify_raster_window(
    source: &Dataset,
    scene: &RasterReference<'_>,
    task: &ImageWindow,
    path: &Path,
    mut statistics: Option<&mut PatchAccumulator>,
    label: bool,
) -> Result<(), PatchError> {
    let output =
        Dataset::open(path).map_err(|e| format!("reopen patch {}: {e}", path.display()))?;
    let mut transform = scene.geotransform;
    transform[0] += f64::from(task.pixel_x) * transform[1] + f64::from(task.pixel_y) * transform[2];
    transform[3] += f64::from(task.pixel_x) * transform[4] + f64::from(task.pixel_y) * transform[5];
    if output.raster_size() != (task.width as usize, task.height as usize)
        || output.raster_count() != source.raster_count()
        || output.metadata_item("NODATA_VALUES", "") != source.metadata_item("NODATA_VALUES", "")
        || output.geo_transform().ok() != Some(transform)
        || output.spatial_ref().ok().and_then(|crs| crs.to_wkt().ok())
            != Some(scene.crs_wkt.to_owned())
    {
        return Err(PatchError::fatal(format!(
            "patch metadata verification failed: {}",
            path.display()
        )));
    }
    for index in 1..=source.raster_count() {
        let input = source
            .rasterband(index)
            .map_err(|e| format!("source band: {e}"))?;
        let actual = output
            .rasterband(index)
            .map_err(|e| format!("patch band: {e}"))?;
        let nodata_equal = match input.band_type() {
            #[cfg(gdal_has_int64)]
            GdalDataType::UInt64 => input.no_data_value_u64() == actual.no_data_value_u64(),
            #[cfg(gdal_has_int64)]
            GdalDataType::Int64 => input.no_data_value_i64() == actual.no_data_value_i64(),
            _ => same_nodata(input.no_data_value(), actual.no_data_value()),
        };
        if input.band_type() != actual.band_type()
            || !nodata_equal
            || input.color_interpretation() != actual.color_interpretation()
            || input.scale() != actual.scale()
            || input.offset() != actual.offset()
        {
            return Err(PatchError::fatal(format!(
                "patch band metadata mismatch: {}",
                path.display()
            )));
        }
        let equal = match input.band_type() {
            GdalDataType::UInt8 => verify_typed::<u8>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            #[cfg(gdal_has_int8)]
            GdalDataType::Int8 => verify_typed::<i8>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::UInt16 => verify_typed::<u16>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::Int16 => verify_typed::<i16>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::UInt32 => verify_typed::<u32>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::Int32 => verify_typed::<i32>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            #[cfg(gdal_has_int64)]
            GdalDataType::UInt64 => verify_typed::<u64>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            #[cfg(gdal_has_int64)]
            GdalDataType::Int64 => verify_typed::<i64>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::Float32 => verify_typed::<f32>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            GdalDataType::Float64 => verify_typed::<f64>(
                &input,
                &actual,
                task,
                statistics.as_deref_mut(),
                index,
                label,
            )?,
            other => {
                return Err(PatchError::fatal(format!(
                    "unsupported source dtype: {other}"
                )));
            }
        };
        if !equal {
            return Err(PatchError::fatal(format!(
                "patch pixel mismatch: {}",
                path.display()
            )));
        }
        let source_mask = input
            .mask_flags()
            .map_err(|e| format!("source mask flags: {e}"))?;
        if !source_mask.is_all_valid() && !source_mask.is_nodata() && !source_mask.is_alpha() {
            let output_mask = actual
                .mask_flags()
                .map_err(|e| format!("patch mask flags: {e}"))?;
            if !output_mask.is_per_dataset() {
                return Err(PatchError::fatal(format!(
                    "patch mask metadata mismatch: {}",
                    path.display()
                )));
            }
            let size = (task.width as usize, task.height as usize);
            let expected = input
                .open_mask_band()
                .map_err(|e| format!("source mask: {e}"))?
                .read_as::<u8>(
                    (task.pixel_x as isize, task.pixel_y as isize),
                    size,
                    size,
                    None,
                )
                .inspect(crate::logging::raster_read)
                .map_err(|e| crate::logging::gdal_read_error(format!("read source mask: {e}")))?;
            let got = actual
                .open_mask_band()
                .map_err(|e| format!("patch mask: {e}"))?
                .read_as::<u8>((0, 0), size, size, None)
                .inspect(crate::logging::raster_read)
                .map_err(|e| crate::logging::gdal_read_error(format!("read patch mask: {e}")))?;
            if expected.data() != got.data() {
                return Err(PatchError::fatal(format!(
                    "patch mask pixel mismatch: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

trait PixelEqual: GdalType + Sample {
    fn same(self, other: Self) -> bool;
}

macro_rules! integer_equal {
    ($($kind:ty),*) => { $(impl PixelEqual for $kind {
        fn same(self, other: Self) -> bool { self == other }
    })* };
}
integer_equal!(u8, u16, i16, u32, i32);
#[cfg(gdal_has_int8)]
integer_equal!(i8);
#[cfg(gdal_has_int64)]
integer_equal!(u64, i64);

impl PixelEqual for f32 {
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}
impl PixelEqual for f64 {
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}

fn verify_typed<T: PixelEqual>(
    input: &gdal::raster::RasterBand<'_>,
    actual: &gdal::raster::RasterBand<'_>,
    task: &ImageWindow,
    statistics: Option<&mut PatchAccumulator>,
    index: usize,
    label: bool,
) -> Result<bool, PatchError> {
    let size = (task.width as usize, task.height as usize);
    let expected = input
        .read_as::<T>(
            (task.pixel_x as isize, task.pixel_y as isize),
            size,
            size,
            None,
        )
        .inspect(crate::logging::raster_read)
        .map_err(|e| crate::logging::gdal_read_error(format!("verify source pixels: {e}")))?;
    let got = actual
        .read_as::<T>((0, 0), size, size, None)
        .inspect(crate::logging::raster_read)
        .map_err(|e| crate::logging::gdal_read_error(format!("verify output pixels: {e}")))?;
    if let Some(statistics) = statistics {
        statistics
            .observe(index, got.data(), label)
            .map_err(PatchError::fatal)?;
    }
    Ok(expected
        .data()
        .iter()
        .zip(got.data())
        .all(|(a, b)| a.same(*b)))
}

fn same_nodata(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
        _ => false,
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let file = fs::File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    serde_json::to_writer_pretty(file, value).map_err(|e| format!("write {}: {e}", path.display()))
}

fn file_sha256(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut chunk)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if count == 0 {
            break;
        }
        digest.update(&chunk[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdal::Metadata;

    #[test]
    fn retry_cleans_a_half_published_pair_before_rewriting_it() {
        use crate::{
            discovery::SourceFileInfo,
            geometry::{Footprint, PlanningFootprint},
        };
        let root = std::env::temp_dir().join(format!("uhr-pair-retry-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let image_path = root.join("image.tif");
        let label_path = root.join("label.tif");
        fs::create_dir(&label_path).unwrap(); // Force the label rename to fail after image rename.
        // Use the same source driver as the pipeline. GDAL 3.4 MEM reports explicit
        // identity scale/offset, while GTiff represents those defaults as absent.
        let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
        let source_image_path = root.join("source-image.tif");
        let source_label_path = root.join("source-label.tif");
        let mut image = driver
            .create_with_band_type::<u16, _>(&source_image_path, 2, 2, 1)
            .unwrap();
        let mut label = driver
            .create_with_band_type::<u8, _>(&source_label_path, 2, 2, 1)
            .unwrap();
        let gt = [500000., 1., 0., 1000000., 0., -1.];
        let crs = SpatialRef::from_epsg(32633).unwrap();
        for dataset in [&mut image, &mut label] {
            dataset.set_geo_transform(&gt).unwrap();
            dataset.set_spatial_ref(&crs).unwrap();
            dataset
                .rasterband(1)
                .unwrap()
                .set_color_interpretation(gdal::raster::ColorInterpretation::GrayIndex)
                .unwrap();
        }
        image
            .rasterband(1)
            .unwrap()
            .write(
                (0, 0),
                (2, 2),
                &mut Buffer::new((2, 2), vec![7u16, 8, 9, 10]),
            )
            .unwrap();
        label
            .rasterband(1)
            .unwrap()
            .write((0, 0), (2, 2), &mut Buffer::new((2, 2), vec![1u8, 0, 1, 0]))
            .unwrap();
        image.close().unwrap();
        label.close().unwrap();
        let image = Dataset::open(&source_image_path).unwrap();
        let label = Dataset::open(&source_label_path).unwrap();
        let footprint = Footprint::from_window(gt, 0, 0, 2, 2).unwrap();
        let file = SourceFileInfo {
            path: "source".into(),
            size: 0,
            mtime_seconds: 0,
            mtime_nanos: 0,
        };
        let scene = SceneMetadata {
            scene_id: "scene".into(),
            scene_group_id: "group".into(),
            image: file.clone(),
            label: file,
            source_fingerprint: "source".into(),
            width: 2,
            height: 2,
            bands: vec![],
            compression: None,
            block_organization: "small".into(),
            geotransform: gt,
            crs_wkt: crs.to_wkt().unwrap(),
            planning_footprint: PlanningFootprint {
                vertices: footprint.corners.to_vec(),
                bbox: footprint.bbox,
            },
            footprint,
        };
        let task:ExtractionTask=serde_json::from_value(serde_json::json!({"patch_id":"aaa","scene_id":"scene","scene_group_id":"group","spatial_unit_id":"unit","split":"train","pixel_x":0,"pixel_y":0,"width":2,"height":2,"world_bbox":scene.footprint.bbox,"class_histogram":[2,2],"valid_pixel_count":4,"valid_ratio":1.,"output_image_path":"image.tif","output_label_path":"label.tif"})).unwrap();
        let mut attempts = 0;
        crate::retry::patch(2, 0, &task.patch_id, None, |_| {
            attempts += 1;
            let result = write_patch_pair(
                &image,
                &label,
                &scene,
                &task,
                &image_path,
                &label_path,
                None,
            );
            if result.is_err() {
                assert!(!image_path.exists());
                assert!(!temporary_patch_path(&image_path).unwrap().exists());
                assert!(!temporary_patch_path(&label_path).unwrap().exists());
                fs::remove_dir(&label_path).unwrap();
            }
            result.map(|_| ((), false))
        })
        .unwrap();
        assert_eq!(attempts, 2);
        verify_window(&image, &scene, &task, &image_path, None, false).unwrap();
        verify_window(&label, &scene, &task, &label_path, None, true).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().count(), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nodata_optimization_keeps_any_band_and_dataset_tuple_mask_semantics() {
        let task: ExtractionTask = serde_json::from_value(serde_json::json!({
            "patch_id":"patch","scene_id":"scene","scene_group_id":"group",
            "spatial_unit_id":"unit","split":"train","pixel_x":0,"pixel_y":0,
            "width":2,"height":2,"world_bbox":{"min_x":0.,"min_y":0.,"max_x":2.,"max_y":2.},
            "class_histogram":[4],"valid_pixel_count":4,"valid_ratio":1.,
            "output_image_path":"image.tif","output_label_path":"label.tif"
        }))
        .unwrap();
        let driver = DriverManager::get_driver_by_name("MEM").unwrap();
        for tuple_mask in [false, true] {
            let mut source = driver.create_with_band_type::<u16, _>("", 2, 2, 2).unwrap();
            for (index, values) in [(1, vec![0, 7, 9, 11]), (2, vec![7, 0, 9, 11])] {
                let mut band = source.rasterband(index).unwrap();
                band.write((0, 0), (2, 2), &mut Buffer::new((2, 2), values))
                    .unwrap();
                if !tuple_mask {
                    band.set_no_data_value(Some(0.)).unwrap();
                }
            }
            if tuple_mask {
                source
                    .set_metadata_item("NODATA_VALUES", "9 9", "")
                    .unwrap();
                assert!(
                    source
                        .rasterband(1)
                        .unwrap()
                        .mask_flags()
                        .unwrap()
                        .is_nodata()
                );
            }
            assert_eq!(
                image_validity(&source, &task).unwrap().ratio,
                if tuple_mask { 0.25 } else { 0.5 }
            );
        }
    }
}
