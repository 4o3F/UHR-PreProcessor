//! Image-only pretraining datasets with immutable geometry plans and verified recovery.
mod config;
mod manifest;
mod statistics;

use crate::{
    extraction::{
        ImageWindow, RasterReference, ensure_self_contained, ratio_bucket, remove_patch_files,
        verify_image_window, window_nodata_ratio,
    },
    gsd::GsdCalculator,
    recovery::ProcessLock,
    training_stats::{PatchStatistics, validate_report},
};
use config::{Config, Scene};
use gdal::{Dataset, DatasetOptions, GdalOpenFlags, Metadata};
use manifest::{Row, Writer};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;

/// The image-only workflow does not read semantic labels or create supervised splits.
#[derive(Debug, Clone, Copy)]
pub enum Action {
    Plan,
    Extract,
    Validate,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Context {
    schema_version: u32,
    kind: String,
    config_hash: String,
    input: PathBuf,
    output: PathBuf,
    work: PathBuf,
    scenes: Vec<Scene>,
}
#[derive(Debug, Serialize)]
struct Task {
    patch_id: String,
    scene_id: String,
    window: ImageWindow,
    image_path: String,
}
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct Summary {
    candidate_count: u64,
    completed_count: u64,
    rejected_nodata_count: u64,
    too_small_scene_ids: Vec<String>,
    per_scene: BTreeMap<String, SceneCounts>,
    #[serde(skip)]
    nodata_ratio_distribution: [u64; 10],
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct SceneCounts {
    completed_count: u64,
    rejected_nodata_count: u64,
}

impl Summary {
    fn report(&self, config: &Config, scene_count: usize) -> Result<serde_json::Value> {
        let mut report = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let pixel_count = u64::from(config.patch.width)
            .checked_mul(u64::from(config.patch.height))
            .and_then(|area| area.checked_mul(self.completed_count))
            .ok_or("pretraining pixel count overflow")?;
        let common = serde_json::json!({"schema_version":1,"scene_count":scene_count,
            "planned_count":self.candidate_count,"accepted_count":self.completed_count,
            "rejected_count":self.rejected_nodata_count,"split_names":["pretrain"],
            "split_counts":[self.completed_count],"class_histogram":null,
            "per_split":{"pretrain":{"patch_count":self.completed_count,"pixel_count":pixel_count,
                "base_patch_count":self.completed_count,"augmented_patch_count":0,"augmentation_expansion_ratio":0.0,
                "class_histogram":null,"class_ratio":null,"valid_ratio_distribution":null,
                "nodata_ratio_distribution":self.nodata_ratio_distribution}},
            "ratio_distribution_bins":"[0.0,0.1),...,[0.8,0.9),[0.9,1.0]",
            "rejection_reasons":{"REJECTED_IMAGE_NODATA":self.rejected_nodata_count},
            "training_statistics":statistics::reference(config)});
        report
            .as_object_mut()
            .ok_or("statistics object required")?
            .extend(
                common
                    .as_object()
                    .ok_or("common statistics object required")?
                    .clone(),
            );
        Ok(report)
    }
}

fn dataset_metadata(config: &Config, context: &Context, plan_hash: &str) -> serde_json::Value {
    let fingerprints: BTreeMap<_, _> = context
        .scenes
        .iter()
        .map(|s| (s.id.as_str(), s.fingerprint.as_str()))
        .collect();
    serde_json::json!({"schema_version":1,"kind":context.kind,"config_hash":config.hash,
        "plan_sha256":plan_hash,"source_fingerprints":fingerprints,"base_only":true,
        "split":"pretrain","evaluation_overlap_policy":"retain_all",
        "source_scenes":context.scenes,"patch":config.patch})
}

fn run_metadata(config: &Config, plan_hash: &str) -> serde_json::Value {
    serde_json::json!({"schema_version":1,"software_version":env!("CARGO_PKG_VERSION"),
        "mode":"serial_pretrain","workers":1,"config_hash":config.hash,"plan_sha256":plan_hash,
        "fingerprint_mode":config.fingerprint_mode,"memory_budget_bytes":config.memory_bytes,
        "gdal_cache_bytes":config.cache_bytes,"manifest_batch_rows":manifest::BATCH_ROWS,
        "queue_capacity":0,"max_retries":0,"retry_delay_ms":0})
}

fn tasks<'input>(
    config: &'input Config,
    scene: &'input Scene,
) -> impl Iterator<Item = Task> + 'input {
    let columns = scene.width / config.patch.width;
    let rows = scene.height / config.patch.height;
    (0..rows).flat_map(move |y| {
        (0..columns).map(move |x| {
            let window = ImageWindow {
                pixel_x: x * config.patch.width,
                pixel_y: y * config.patch.height,
                width: config.patch.width,
                height: config.patch.height,
            };
            let mut digest = Sha256::new();
            for part in [
                "uhr-pretrain-patch-v1",
                &config.hash,
                &scene.id,
                &scene.fingerprint,
            ] {
                digest.update(part.len().to_le_bytes());
                digest.update(part.as_bytes());
            }
            for value in [window.pixel_x, window.pixel_y, window.width, window.height] {
                digest.update(value.to_le_bytes());
            }
            let patch_id = format!("{:x}", digest.finalize());
            Task {
                image_path: format!("pretrain/images/{patch_id}.tif"),
                patch_id,
                scene_id: scene.id.clone(),
                window,
            }
        })
    })
}
fn plan(config: &Config, context: &Context, write: bool) -> Result<String> {
    let path = config.work.join("pretrain-plan.jsonl");
    let temporary = config.work.join(".pretrain-plan.tmp");
    if write && temporary.is_symlink() {
        return Err("unsafe pretraining plan temporary path".into());
    }
    let mut output = if write {
        Some(BufWriter::new(
            fs::File::create(&temporary).map_err(|e| e.to_string())?,
        ))
    } else {
        None
    };
    let mut digest = Sha256::new();
    for scene in &context.scenes {
        for task in tasks(config, scene) {
            let mut bytes = serde_json::to_vec(&task).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            digest.update(&bytes);
            if let Some(output) = &mut output {
                output.write_all(&bytes).map_err(|e| e.to_string())?;
            }
        }
    }
    if let Some(mut output) = output {
        output.flush().map_err(|e| e.to_string())?;
        output.get_ref().sync_all().map_err(|e| e.to_string())?;
        drop(output);
        fs::rename(temporary, &path).map_err(|e| e.to_string())?;
    }
    let expected = format!("{:x}", digest.finalize());
    let mut actual = Sha256::new();
    let mut input =
        fs::File::open(&path).map_err(|e| format!("read frozen pretraining plan: {e}"))?;
    std::io::copy(&mut input, &mut DigestWriter(&mut actual)).map_err(|e| e.to_string())?;
    if format!("{:x}", actual.finalize()) != expected {
        return Err("pretraining plan hash mismatch".into());
    }
    Ok(expected)
}
struct DigestWriter<'a>(&'a mut Sha256);
impl Write for DigestWriter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    if path.is_symlink() || temporary.is_symlink() {
        return Err("unsafe pretraining metadata path".into());
    }
    let mut file = fs::File::create(&temporary).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(&mut file, value).map_err(|e| e.to_string())?;
    file.write_all(b"\n").map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(temporary, path).map_err(|e| e.to_string())
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    if path.is_symlink() {
        return Err("unsafe pretraining metadata symlink".into());
    }
    serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}
fn tree(root: &Path) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    fn visit(root: &Path, path: &Path, files: &mut BTreeSet<String>, depth: usize) -> Result<()> {
        let stat = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if stat.file_type().is_symlink() {
            return Err("symlinks are forbidden in pretraining outputs".into());
        }
        if stat.is_dir() {
            if depth > 3 {
                return Err("unexpected pretraining output directory depth".into());
            }
            for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
                visit(
                    root,
                    &entry.map_err(|e| e.to_string())?.path(),
                    files,
                    depth + 1,
                )?;
            }
        } else if stat.is_file() {
            files.insert(
                path.strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .to_string(),
            );
        } else {
            return Err("non-regular pretraining output entry".into());
        }
        Ok(())
    }
    visit(root, root, &mut files, 0)?;
    Ok(files)
}

/// Execute a metadata-only plan, image extraction/recovery, or independent read-back.
pub fn run(path: &Path, action: Action) -> Result<()> {
    crate::logging::stage("pretrain", "PRETRAIN_FAILED", || run_inner(path, action))
}
fn run_inner(path: &Path, action: Action) -> Result<()> {
    let config = crate::logging::stage("config", "CONFIG_FAILED", || Config::load(path))?;
    let _work_lock = ProcessLock::acquire(&config.work.join(".pretrain.lock"))?;
    let output_name = config
        .output
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid output name")?;
    let _output_lock = ProcessLock::acquire(
        &config
            .output
            .with_file_name(format!(".{output_name}.pretrain.lock")),
    )?;
    let _cache = crate::budget::GdalCacheGuard::set(config.cache_bytes)?;
    let scenes = crate::logging::stage("pretrain-discover", "PRETRAIN_DISCOVERY_FAILED", || {
        config::discover(&config)
    })?;
    let context = Context {
        schema_version: 1,
        kind: "unlabelled_pretraining".into(),
        config_hash: config.hash.clone(),
        input: config.input.clone(),
        output: config.output.clone(),
        work: config.work.clone(),
        scenes,
    };
    let checkpoint = config
        .output
        .with_file_name(format!(".{output_name}.pretrain-checkpoint"));
    let marker = config.work.join("pretrain-context.json");
    let fresh = !marker.exists();
    if fresh {
        if matches!(action, Action::Validate) || config.output.exists() || checkpoint.exists() {
            return Err("unregistered pretraining output or missing context".into());
        }
        if fs::read_dir(&config.work)
            .map_err(|e| e.to_string())?
            .any(|entry| entry.is_ok_and(|e| e.file_name() != ".pretrain.lock"))
        {
            return Err("unregistered pretraining work directory is not empty".into());
        }
        json(&marker, &context)?;
    } else if read::<Context>(&marker)? != context {
        return Err(
            "pretraining recovery context mismatch: policy, paths or sources changed".into(),
        );
    }
    let plan_hash = plan(
        &config,
        &context,
        fresh
            || (!matches!(action, Action::Validate)
                && !config.work.join("pretrain-plan.jsonl").exists()),
    )?;
    match action {
        Action::Plan => {
            let count = context
                .scenes
                .iter()
                .map(|s| {
                    u64::from(s.width / config.patch.width)
                        * u64::from(s.height / config.patch.height)
                })
                .sum::<u64>();
            json(
                &config.work.join("pretrain-plan-summary.json"),
                &serde_json::json!({"candidate_count":count,"scene_count":context.scenes.len(),"plan_sha256":plan_hash,"config_hash":config.hash,"image_pixels_read":false,"split":"pretrain","evaluation_overlap_policy":"retain_all","training_statistics":{"status":"not_computed","scope":statistics::SCOPE}}),
            )?;
            tracing::info!(candidates = count, "image-only pretraining plan frozen");
            Ok(())
        }
        Action::Extract => extract(&config, &context, &checkpoint, &plan_hash),
        Action::Validate => validate(&config, &context, &plan_hash),
    }
}

fn row(
    config: &Config,
    scene: &Scene,
    task: &Task,
    source: &Dataset,
    gsd: &GsdCalculator,
) -> Result<Row> {
    let ratio = window_nodata_ratio(source, &task.window)?;
    let distances = gsd.at_center(
        scene.geotransform,
        [
            f64::from(task.window.pixel_x) + f64::from(task.window.width) / 2.0,
            f64::from(task.window.pixel_y) + f64::from(task.window.height) / 2.0,
        ],
    )?;
    Row::new(config, scene, task, ratio, distances)
}
fn copy_band_descriptions(source: &Dataset, path: &Path) -> Result<()> {
    let mut output = Dataset::open_ex(
        path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_RASTER | GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    for index in 1..=source.raster_count() {
        let description = source
            .rasterband(index)
            .and_then(|band| band.description())
            .map_err(|e| e.to_string())?;
        output
            .rasterband(index)
            .and_then(|mut band| band.set_description(&description))
            .map_err(|e| e.to_string())?;
    }
    output.flush_cache().map_err(|e| e.to_string())
}

fn verify_pretrain_image(
    source: &Dataset,
    reference: &RasterReference<'_>,
    window: &ImageWindow,
    path: &Path,
) -> Result<PatchStatistics> {
    let population =
        verify_image_window(source, reference, window, path).map_err(|e| e.to_string())?;
    let output = Dataset::open(path).map_err(|e| e.to_string())?;
    for index in 1..=source.raster_count() {
        let input = source
            .rasterband(index)
            .and_then(|band| band.description())
            .map_err(|e| e.to_string())?;
        let actual = output
            .rasterband(index)
            .and_then(|band| band.description())
            .map_err(|e| e.to_string())?;
        if input != actual {
            return Err("pretraining band description mismatch".into());
        }
    }
    Ok(population)
}

fn extract(config: &Config, context: &Context, checkpoint: &Path, plan_hash: &str) -> Result<()> {
    if checkpoint.exists() && config.output.exists() {
        return Err("both pretraining checkpoint and output exist".into());
    }
    if config.output.exists() {
        tree(&config.output)?;
        fs::rename(&config.output, checkpoint).map_err(|e| e.to_string())?;
    }
    if checkpoint.exists() {
        tree(checkpoint)?;
    }
    fs::create_dir_all(checkpoint.join("pretrain/images")).map_err(|e| e.to_string())?;
    fs::create_dir_all(checkpoint.join("metadata")).map_err(|e| e.to_string())?;
    let mut writer = Writer::new(&checkpoint.join("metadata/manifest.parquet"))?;
    let mut summary = Summary::default();
    let mut training = statistics::Statistics::new(config);
    for scene in &context.scenes {
        crate::logging::context(
            tracing::error_span!("scene",scene_id=%scene.id),
            "PRETRAIN_SCENE_FAILED",
            || {
                let source = Dataset::open(&scene.path).map_err(|e| e.to_string())?;
                let calculator =
                    GsdCalculator::new(&source.spatial_ref().map_err(|e| e.to_string())?)?;
                let reference = RasterReference {
                    scene_id: &scene.id,
                    geotransform: scene.geotransform,
                    crs_wkt: &scene.crs,
                };
                let mut scene_counts = SceneCounts::default();
                for task in tasks(config, scene) {
                    crate::logging::context(
                        tracing::error_span!("patch",patch_id=%task.patch_id),
                        "PRETRAIN_PATCH_FAILED",
                        || {
                            let row = row(config, scene, &task, &source, &calculator)?;
                            let path = checkpoint.join(&task.image_path);
                            let temporary =
                                path.with_file_name(format!(".{}.tmp.tif", task.patch_id));
                            remove_patch_files(&temporary)?;
                            if row.image_path.is_some() {
                                let existing = if path.exists() {
                                    ensure_self_contained(&path).and_then(|()| {
                                        verify_pretrain_image(
                                            &source,
                                            &reference,
                                            &task.window,
                                            &path,
                                        )
                                    })
                                } else {
                                    Err("pretraining patch not yet written".into())
                                };
                                let (reusable, population) = match existing {
                                    Ok(population) => (true, population),
                                    Err(_) => {
                                        remove_patch_files(&path)?;
                                        crate::raster_copy::write_window(
                                            &source,
                                            &reference,
                                            &task.window,
                                            &temporary,
                                        )
                                        .map_err(|e| e.to_string())?;
                                        copy_band_descriptions(&source, &temporary)?;
                                        ensure_self_contained(&temporary)?;
                                        let population = verify_pretrain_image(
                                            &source,
                                            &reference,
                                            &task.window,
                                            &temporary,
                                        )?;
                                        fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
                                        (false, population)
                                    }
                                };
                                training.merge(scene, &population)?;
                                scene_counts.completed_count += 1;
                                summary.completed_count += 1;
                                summary.nodata_ratio_distribution
                                    [ratio_bucket(row.image_nodata_ratio)] += 1;
                                tracing::debug!(reused = reusable, "pretraining patch verified");
                            } else {
                                remove_patch_files(&path)?;
                                scene_counts.rejected_nodata_count += 1;
                                summary.rejected_nodata_count += 1;
                            }
                            crate::logging::work_item(
                                "pretrain",
                                if row.image_path.is_some() {
                                    "COMPLETED"
                                } else {
                                    "REJECTED_IMAGE_NODATA"
                                },
                            );
                            writer.push(row)?;
                            summary.candidate_count += 1;
                            if summary.candidate_count.is_multiple_of(1024) {
                                tracing::info!(
                                    processed = summary.candidate_count,
                                    completed = summary.completed_count,
                                    "pretraining progress"
                                );
                            }
                            Ok(())
                        },
                    )?;
                }
                if scene_counts == SceneCounts::default() {
                    summary.too_small_scene_ids.push(scene.id.clone());
                }
                summary.per_scene.insert(scene.id.clone(), scene_counts);
                Ok(())
            },
        )?;
    }
    writer.finish()?;
    if summary.completed_count == 0 {
        return Err("no pretraining patches passed the nodata filter".into());
    }
    if config::discover(config)? != context.scenes {
        return Err("sources changed during pretraining extraction".into());
    }
    json(
        &checkpoint.join("metadata/dataset.json"),
        &dataset_metadata(config, context, plan_hash),
    )?;
    json(
        &checkpoint.join("metadata/training_stats.json"),
        &training.report(config, plan_hash, &context.scenes),
    )?;
    json(
        &checkpoint.join("metadata/stats.json"),
        &summary.report(config, context.scenes.len())?,
    )?;
    json(
        &checkpoint.join("metadata/run.json"),
        &run_metadata(config, plan_hash),
    )?;
    fs::rename(checkpoint, &config.output).map_err(|e| e.to_string())?;
    tracing::info!(
        completed = summary.completed_count,
        rejected_nodata = summary.rejected_nodata_count,
        "image-only pretraining dataset published"
    );
    Ok(())
}

fn validate(config: &Config, context: &Context, plan_hash: &str) -> Result<()> {
    let files = tree(&config.output)?;
    let dataset: serde_json::Value = read(&config.output.join("metadata/dataset.json"))?;
    if dataset != dataset_metadata(config, context, plan_hash) {
        return Err("pretraining dataset lineage mismatch; rerun pretrain with the original configuration to rebuild metadata".into());
    }
    if !config.output.join("metadata/training_stats.json").is_file() {
        return Err("missing training_stats.json; rerun pretrain with the original configuration to rebuild metadata".into());
    }
    if read::<serde_json::Value>(&config.output.join("metadata/run.json"))?
        != run_metadata(config, plan_hash)
    {
        return Err("pretraining run provenance mismatch".into());
    }
    let builder = ParquetRecordBatchReaderBuilder::try_new(
        fs::File::open(config.output.join("metadata/manifest.parquet"))
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if builder.schema().as_ref() != manifest::batch(&[])?.schema().as_ref() {
        return Err("pretraining manifest schema mismatch".into());
    }
    let mut reader = builder
        .with_batch_size(manifest::BATCH_ROWS)
        .build()
        .map_err(|e| e.to_string())?;
    let mut current = None;
    let mut row_index = 0;
    let mut summary = Summary::default();
    let mut training = statistics::Statistics::new(config);
    let mut expected_files = [
        "metadata/manifest.parquet",
        "metadata/stats.json",
        "metadata/dataset.json",
        "metadata/run.json",
        "metadata/training_stats.json",
    ]
    .map(str::to_owned)
    .into_iter()
    .collect::<BTreeSet<_>>();
    for scene in &context.scenes {
        let source = Dataset::open(&scene.path).map_err(|e| e.to_string())?;
        let calculator = GsdCalculator::new(&source.spatial_ref().map_err(|e| e.to_string())?)?;
        let reference = RasterReference {
            scene_id: &scene.id,
            geotransform: scene.geotransform,
            crs_wkt: &scene.crs,
        };
        let mut scene_counts = SceneCounts::default();
        for task in tasks(config, scene) {
            crate::logging::context(
                tracing::error_span!("patch",scene_id=%scene.id,patch_id=%task.patch_id),
                "PRETRAIN_VALIDATION_PATCH_FAILED",
                || {
                    let expected = row(config, scene, &task, &source, &calculator)?;
                    if current
                        .as_ref()
                        .is_none_or(|b: &arrow_array::RecordBatch| row_index == b.num_rows())
                    {
                        current = Some(
                            reader
                                .next()
                                .ok_or("pretraining manifest has missing rows")?
                                .map_err(|e| e.to_string())?,
                        );
                        row_index = 0;
                    }
                    let observed = current
                        .as_ref()
                        .expect("manifest batch loaded")
                        .slice(row_index, 1);
                    row_index += 1;
                    if observed.columns()
                        != manifest::batch(std::slice::from_ref(&expected))?.columns()
                    {
                        return Err("pretraining manifest row mismatch".into());
                    }
                    if let Some(path) = expected.image_path {
                        let path = config.output.join(path);
                        ensure_self_contained(&path)?;
                        let population =
                            verify_pretrain_image(&source, &reference, &task.window, &path)?;
                        training.merge(scene, &population)?;
                        let output = Dataset::open(&path).map_err(|e| e.to_string())?;
                        let gsd = calculator.at_center(
                            output.geo_transform().map_err(|e| e.to_string())?,
                            [
                                f64::from(task.window.width) / 2.0,
                                f64::from(task.window.height) / 2.0,
                            ],
                        )?;
                        if (gsd.x_m - expected.gsd_x_m).abs() > 1e-6_f64.max(gsd.x_m * 1e-8)
                            || (gsd.y_m - expected.gsd_y_m).abs() > 1e-6_f64.max(gsd.y_m * 1e-8)
                        {
                            return Err("delivered pretraining GSD mismatch".into());
                        }
                        scene_counts.completed_count += 1;
                        summary.completed_count += 1;
                        summary.nodata_ratio_distribution
                            [ratio_bucket(expected.image_nodata_ratio)] += 1;
                        expected_files.insert(task.image_path);
                    } else {
                        scene_counts.rejected_nodata_count += 1;
                        summary.rejected_nodata_count += 1;
                    }
                    summary.candidate_count += 1;
                    if summary.candidate_count.is_multiple_of(1024) {
                        tracing::info!(
                            processed = summary.candidate_count,
                            completed = summary.completed_count,
                            "pretraining validation progress"
                        );
                    }
                    Ok(())
                },
            )?;
        }
        if scene_counts == SceneCounts::default() {
            summary.too_small_scene_ids.push(scene.id.clone());
        }
        summary.per_scene.insert(scene.id.clone(), scene_counts);
    }
    if current.as_ref().is_some_and(|b| row_index != b.num_rows()) || reader.next().is_some() {
        return Err("pretraining manifest has extra rows".into());
    }
    if files != expected_files {
        return Err("pretraining output file set mismatch".into());
    }
    if read::<serde_json::Value>(&config.output.join("metadata/stats.json"))?
        != summary.report(config, context.scenes.len())?
    {
        return Err("pretraining statistics mismatch".into());
    }
    validate_report(
        &read::<serde_json::Value>(&config.output.join("metadata/training_stats.json"))?,
        &training.report(config, plan_hash, &context.scenes),
    )?;
    if config::discover(config)? != context.scenes {
        return Err("pretraining sources changed during validation".into());
    }
    tracing::info!(
        validated = summary.completed_count,
        rejected_nodata = summary.rejected_nodata_count,
        "image-only pretraining dataset independently validated"
    );
    Ok(())
}
