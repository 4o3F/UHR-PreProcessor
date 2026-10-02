//! Label-only fixed-grid scan, with disk-streamed candidates and bounded unit aggregation.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufWriter, Write},
    path::Path,
};

use gdal::{
    Dataset,
    raster::{GdalDataType, GdalType, RasterBand},
    spatial_ref::{AxisMappingStrategy, SpatialRef},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::LoadedConfig,
    discovery::{SceneMetadata, discover},
    geometry::{Footprint, PlanningFootprint, to_planning_footprint},
    label_cache::{prepare_labels, verified_cache_path},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CandidateStatus {
    Accepted,
    RejectedLowValidRatio,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CandidateRecord {
    pub candidate_id: String,
    pub scene_id: String,
    pub spatial_unit_id: String,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    pub footprint: Footprint,
    pub valid_pixel_count: u64,
    pub valid_ratio: f64,
    pub class_histogram: Vec<u64>,
    pub status: CandidateStatus,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UnitRecord {
    pub spatial_unit_id: String,
    pub scene_id: String,
    pub scene_group_id: String,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    pub footprint: Footprint,
    pub planning_footprint: PlanningFootprint,
    pub candidate_count: u64,
    pub accepted_candidate_count: u64,
    pub valid_pixel_count: u64,
    pub class_histogram: Vec<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScanSummary {
    pub schema_version: u32,
    pub config_hash: String,
    pub source_fingerprints: Vec<(String, String)>,
    pub candidate_count: u64,
    pub accepted_candidate_count: u64,
    pub unit_count: usize,
    pub candidates_sha256: String,
    pub units_sha256: String,
}

struct ScanState {
    writer: BufWriter<fs::File>,
    digest: Sha256,
    units: BTreeMap<(String, u32, u32), UnitRecord>,
    candidate_count: u64,
    accepted_count: u64,
}

pub fn scan(config: &LoadedConfig) -> Result<ScanSummary, String> {
    crate::logging::stage("scan", "SCAN_FAILED", || scan_inner(config))
}

fn scan_inner(config: &LoadedConfig) -> Result<ScanSummary, String> {
    prepare_labels(config)?;
    let _cache_guard = crate::budget::GdalCacheGuard::set(config.gdal_cache_bytes)?;
    let catalogue = discover(config)?;
    let work = &config.work_root;
    fs::create_dir_all(work)
        .map_err(|e| format!("create work directory {}: {e}", work.display()))?;
    let candidate_temp = work.join(format!(".candidates-{}.tmp", std::process::id()));
    let unit_temp = work.join(format!(".spatial-units-{}.tmp", std::process::id()));
    let mut state = ScanState {
        writer: BufWriter::new(
            fs::File::create(&candidate_temp)
                .map_err(|e| format!("create {}: {e}", candidate_temp.display()))?,
        ),
        digest: Sha256::new(),
        units: BTreeMap::new(),
        candidate_count: 0,
        accepted_count: 0,
    };
    let mut valid_mask = vec![false; config.classes.len()];
    for id in &config.valid_class_ids {
        valid_mask[*id as usize] = true;
    }

    for scene in &catalogue.scenes {
        crate::logging::context(
            tracing::error_span!("scene", scene_id = %scene.scene_id),
            "SCAN_SCENE_FAILED",
            || {
                let cache = verified_cache_path(config, scene)?;
                let label = Dataset::open(&cache)
                    .map_err(|e| format!("open label cache {}: {e}", cache.display()))?;
                if label.raster_size() != (scene.width as usize, scene.height as usize)
                    || label.raster_count() != 1
                {
                    return Err(format!(
                        "label cache shape changed for scene {}",
                        scene.scene_id
                    ));
                }
                let band = label
                    .rasterband(1)
                    .map_err(|e| format!("label cache band {}: {e}", scene.scene_id))?;
                match band.band_type() {
                    GdalDataType::UInt8 => {
                        scan_scene::<u8>(config, scene, &band, &valid_mask, &mut state)?
                    }
                    GdalDataType::UInt16 => {
                        scan_scene::<u16>(config, scene, &band, &valid_mask, &mut state)?
                    }
                    other => {
                        return Err(format!(
                            "unsupported label cache dtype for {}: {other}",
                            scene.scene_id
                        ));
                    }
                }

                tracing::info!(
                    candidates = state.candidate_count,
                    accepted = state.accepted_count,
                    "scan progress"
                );
                Ok(())
            },
        )?;
    }
    for scene in &catalogue.scenes {
        let current = config.source_fingerprint(&scene.image.path, &scene.label.path)?;
        if current != scene.source_fingerprint {
            return Err(format!(
                "source changed during candidate scan: {}",
                scene.scene_id
            ));
        }
    }
    state
        .writer
        .flush()
        .map_err(|e| format!("flush candidates: {e}"))?;
    state
        .writer
        .get_ref()
        .sync_all()
        .map_err(|e| format!("sync candidates: {e}"))?;
    drop(state.writer);

    let mut unit_writer = BufWriter::new(
        fs::File::create(&unit_temp).map_err(|e| format!("create {}: {e}", unit_temp.display()))?,
    );
    let mut unit_digest = Sha256::new();
    for unit in state.units.values() {
        write_json_line(&mut unit_writer, &mut unit_digest, unit)?;
    }
    unit_writer
        .flush()
        .map_err(|e| format!("flush spatial units: {e}"))?;
    unit_writer
        .get_ref()
        .sync_all()
        .map_err(|e| format!("sync spatial units: {e}"))?;
    drop(unit_writer);
    let summary = ScanSummary {
        schema_version: 1,
        config_hash: config.config_hash.clone(),
        source_fingerprints: catalogue
            .scenes
            .iter()
            .map(|scene| (scene.scene_id.clone(), scene.source_fingerprint.clone()))
            .collect(),
        candidate_count: state.candidate_count,
        accepted_candidate_count: state.accepted_count,
        unit_count: state.units.len(),
        candidates_sha256: format!("{:x}", state.digest.finalize()),
        units_sha256: format!("{:x}", unit_digest.finalize()),
    };
    publish(&candidate_temp, &work.join("candidates.jsonl"))?;
    publish(&unit_temp, &work.join("spatial_units.jsonl"))?;
    let summary_temp = work.join(format!(".scan-{}.tmp", std::process::id()));
    fs::write(
        &summary_temp,
        serde_json::to_vec_pretty(&summary).map_err(|e| format!("serialize scan summary: {e}"))?,
    )
    .map_err(|e| format!("write scan summary: {e}"))?;
    publish(&summary_temp, &work.join("scan.json"))?;
    tracing::info!(
        candidates = summary.candidate_count,
        accepted = summary.accepted_candidate_count,
        spatial_units = summary.unit_count,
        "scan summary"
    );
    Ok(summary)
}

fn scan_scene<T>(
    config: &LoadedConfig,
    scene: &SceneMetadata,
    band: &RasterBand<'_>,
    valid_mask: &[bool],
    state: &mut ScanState,
) -> Result<(), String>
where
    T: Copy + GdalType + Into<u16>,
{
    if scene.width < config.patch_width || scene.height < config.patch_height {
        return Ok(());
    }
    let mut source_crs =
        SpatialRef::from_wkt(&scene.crs_wkt).map_err(|e| format!("scene CRS: {e}"))?;
    source_crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let mut planning_crs =
        SpatialRef::from_wkt(&scene.crs_wkt).map_err(|e| format!("scene CRS: {e}"))?;
    planning_crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    // Units use the catalogue's common CRS, which is recomputed from the same config below.
    let catalogue_crs = config
        .planning_crs
        .as_ref()
        .map(|definition| {
            SpatialRef::from_definition(definition).map_err(|e| format!("planning CRS: {e}"))
        })
        .transpose()?;
    if let Some(mut crs) = catalogue_crs {
        crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        planning_crs = crs;
    }
    for y in (0..=scene.height - config.patch_height).step_by(config.stride_y as usize) {
        for x in (0..=scene.width - config.patch_width).step_by(config.stride_x as usize) {
            let patch_id = stable_id(
                b"candidate",
                &scene.scene_id,
                x,
                y,
                config.patch_width,
                config.patch_height,
            );
            crate::logging::context(
                tracing::error_span!("patch", patch_id = %patch_id),
                "SCAN_PATCH_FAILED",
                || {
                    let buffer = band
                        .read_as::<T>(
                            (x as isize, y as isize),
                            (config.patch_width as usize, config.patch_height as usize),
                            (config.patch_width as usize, config.patch_height as usize),
                            None,
                        )
                        .inspect(crate::logging::raster_read)
                        .map_err(|e| {
                            crate::logging::gdal_read_error(format!(
                                "read label window {} ({x},{y}): {e}",
                                scene.scene_id
                            ))
                        })?;
                    let mut histogram = vec![0u64; config.classes.len()];
                    for value in buffer.data() {
                        let id = usize::from((*value).into());
                        let Some(count) = histogram.get_mut(id) else {
                            return Err(format!(
                                "scene {} has invalid class ID {id} at window ({x},{y})",
                                scene.scene_id
                            ));
                        };
                        *count += 1;
                    }
                    let valid_pixels: u64 = histogram
                        .iter()
                        .enumerate()
                        .filter(|(id, _)| valid_mask[*id])
                        .map(|(_, count)| *count)
                        .sum();
                    let total = u64::from(config.patch_width) * u64::from(config.patch_height);
                    let valid_ratio = valid_pixels as f64 / total as f64;
                    let accepted = valid_ratio >= config.min_valid_ratio;
                    let unit_x = x / config.spatial_unit_width * config.spatial_unit_width;
                    let unit_y = y / config.spatial_unit_height * config.spatial_unit_height;
                    let unit_id = stable_id(
                        b"unit",
                        &scene.scene_id,
                        unit_x,
                        unit_y,
                        config.spatial_unit_width,
                        config.spatial_unit_height,
                    );
                    let footprint = Footprint::from_window(
                        scene.geotransform,
                        x,
                        y,
                        config.patch_width,
                        config.patch_height,
                    )?;
                    let candidate = CandidateRecord {
                        candidate_id: patch_id.clone(),
                        scene_id: scene.scene_id.clone(),
                        spatial_unit_id: unit_id.clone(),
                        pixel_x: x,
                        pixel_y: y,
                        width: config.patch_width,
                        height: config.patch_height,
                        footprint,
                        valid_pixel_count: valid_pixels,
                        valid_ratio,
                        class_histogram: histogram.clone(),
                        status: if accepted {
                            CandidateStatus::Accepted
                        } else {
                            CandidateStatus::RejectedLowValidRatio
                        },
                    };
                    write_json_line(&mut state.writer, &mut state.digest, &candidate)?;
                    state.candidate_count += 1;
                    let key = (scene.scene_id.clone(), unit_y, unit_x);
                    if !state.units.contains_key(&key) {
                        if state.units.len() >= 100_000 {
                            return Err("spatial unit count exceeds in-memory limit".into());
                        }
                        let width = config.spatial_unit_width.min(scene.width - unit_x);
                        let height = config.spatial_unit_height.min(scene.height - unit_y);
                        let footprint = Footprint::from_window(
                            scene.geotransform,
                            unit_x,
                            unit_y,
                            width,
                            height,
                        )?;
                        let planning_footprint =
                            to_planning_footprint(&footprint, &source_crs, &planning_crs)?;
                        state.units.insert(
                            key.clone(),
                            UnitRecord {
                                spatial_unit_id: unit_id,
                                scene_id: scene.scene_id.clone(),
                                scene_group_id: scene.scene_group_id.clone(),
                                pixel_x: unit_x,
                                pixel_y: unit_y,
                                width,
                                height,
                                footprint,
                                planning_footprint,
                                candidate_count: 0,
                                accepted_candidate_count: 0,
                                valid_pixel_count: 0,
                                class_histogram: vec![0; config.classes.len()],
                            },
                        );
                    }
                    let unit = state.units.get_mut(&key).expect("unit inserted");
                    unit.candidate_count += 1;
                    if accepted {
                        state.accepted_count += 1;
                        unit.accepted_candidate_count += 1;
                        unit.valid_pixel_count += valid_pixels;
                        for (dst, src) in unit.class_histogram.iter_mut().zip(histogram) {
                            *dst += src;
                        }
                    }

                    crate::logging::work_item(
                        "scan",
                        if accepted {
                            "accepted"
                        } else {
                            "REJECTED_LOW_VALID_RATIO"
                        },
                    );
                    tracing::debug!(accepted, valid_ratio, "candidate inspected");
                    Ok(())
                },
            )?;
            if state.candidate_count.is_multiple_of(1024) {
                tracing::info!(
                    candidates = state.candidate_count,
                    accepted = state.accepted_count,
                    "scan progress"
                );
            }
        }
    }
    Ok(())
}

fn stable_id(domain: &[u8], scene_id: &str, x: u32, y: u32, width: u32, height: u32) -> String {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update((scene_id.len() as u64).to_le_bytes());
    hash.update(scene_id.as_bytes());
    for value in [x, y, width, height] {
        hash.update(value.to_le_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn write_json_line<T: Serialize>(
    writer: &mut BufWriter<fs::File>,
    digest: &mut Sha256,
    value: &T,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("serialize scan record: {e}"))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .map_err(|e| format!("write scan record: {e}"))?;
    digest.update(&bytes);
    Ok(())
}

fn publish(temporary: &Path, destination: &Path) -> Result<(), String> {
    fs::rename(temporary, destination)
        .map_err(|e| format!("publish {}: {e}", destination.display()))
}
