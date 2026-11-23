//! Deterministic contiguous spatial assignment and full-footprint guard filtering.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, BufWriter, Write},
    path::Path,
};

use gdal::spatial_ref::{AxisMappingStrategy, SpatialRef};
use rstar::{AABB, RTree, RTreeObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    candidate_scan::{CandidateRecord, CandidateStatus, ScanSummary, UnitRecord},
    config::{GuardUnit, LoadedConfig, SpatialAssignment},
    discovery::discover,
    geometry::{PlanningFootprint, to_planning_footprint},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Split {
    Train,
    Val,
    Test,
}

impl Split {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Train => 0,
            Self::Val => 1,
            Self::Test => 2,
        }
    }
    fn directory(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Val => "val",
            Self::Test => "test",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExtractionTask {
    pub patch_id: String,
    pub scene_id: String,
    pub scene_group_id: String,
    pub spatial_unit_id: String,
    pub split: Split,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    pub world_bbox: crate::geometry::BBox,
    pub class_histogram: Vec<u64>,
    pub valid_pixel_count: u64,
    pub valid_ratio: f64,
    pub output_image_path: String,
    pub output_label_path: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RejectionRecord {
    pub candidate_id: String,
    pub scene_id: String,
    pub split: Option<Split>,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UnitAssignment {
    pub spatial_unit_id: String,
    pub split: Split,
    /// Geographic block containing the unit centre; absent in `spatial_unit` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PlanSummary {
    pub schema_version: u32,
    pub algorithm_version: u32,
    pub config_hash: String,
    pub source_fingerprints: Vec<(String, String)>,
    pub scan_candidates_sha256: String,
    pub scan_units_sha256: String,
    pub plan_sha256: String,
    pub rejections_sha256: String,
    pub assignments: Vec<UnitAssignment>,
    pub task_count: u64,
    pub rejected_count: u64,
    pub split_counts: [u64; 3],
}

struct IndexedUnit {
    index: usize,
    envelope: AABB<[f64; 2]>,
}

impl RTreeObject for IndexedUnit {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

struct Atom {
    id: String,
    unit_indices: Vec<usize>,
    weight: u64,
    center_x: f64,
    center_y: f64,
}

pub fn plan(config: &LoadedConfig) -> Result<PlanSummary, String> {
    crate::logging::stage("plan", "PLAN_FAILED", || plan_inner(config, true))
}

/// Preserve rejected/empty split estimates for policy exploration. Extraction
/// still checks that every required split has delivered patches.
pub fn plan_for_dry_run(config: &LoadedConfig) -> Result<PlanSummary, String> {
    crate::logging::stage("plan", "PLAN_FAILED", || plan_inner(config, false))
}

fn plan_inner(config: &LoadedConfig, require_split_patches: bool) -> Result<PlanSummary, String> {
    let work = &config.work_root;
    let scan_summary: ScanSummary = read_json(&work.join("scan.json"))?;
    if scan_summary.schema_version != 1 || scan_summary.config_hash != config.config_hash {
        return Err("scan result schema or config hash does not match current config".into());
    }
    let catalogue = discover(config)?;
    let current_fingerprints: Vec<(String, String)> = catalogue
        .scenes
        .iter()
        .map(|scene| (scene.scene_id.clone(), scene.source_fingerprint.clone()))
        .collect();
    if current_fingerprints != scan_summary.source_fingerprints {
        return Err("scan source fingerprints do not match current inputs".into());
    }
    let candidates_path = work.join("candidates.jsonl");
    let units_path = work.join("spatial_units.jsonl");
    if file_sha256(&candidates_path)? != scan_summary.candidates_sha256
        || file_sha256(&units_path)? != scan_summary.units_sha256
    {
        return Err("scan record hash mismatch".into());
    }
    let units = read_json_lines::<UnitRecord>(&units_path)?;
    if units.len() != scan_summary.unit_count {
        return Err("spatial unit count mismatch".into());
    }
    let mut unit_lookup = BTreeMap::new();
    for (i, unit) in units.iter().enumerate() {
        if unit_lookup
            .insert(unit.spatial_unit_id.clone(), i)
            .is_some()
        {
            return Err(format!(
                "duplicate spatial unit ID: {}",
                unit.spatial_unit_id
            ));
        }
    }
    let (assignments, block_ids) = assign_splits(config, &units, &catalogue.scenes)?;
    let guard_meters = guard_in_meters(config, &catalogue.scenes, &catalogue.planning_crs_wkt)?;
    let index = RTree::bulk_load(
        units
            .iter()
            .enumerate()
            .map(|(i, unit)| IndexedUnit {
                index: i,
                envelope: envelope(&unit.planning_footprint, 0.0),
            })
            .collect(),
    );
    let mut source_crs = BTreeMap::<String, SpatialRef>::new();
    for scene in &catalogue.scenes {
        let mut crs =
            SpatialRef::from_wkt(&scene.crs_wkt).map_err(|e| format!("source CRS: {e}"))?;
        crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        source_crs.insert(scene.scene_id.clone(), crs);
    }
    let mut planning_crs = SpatialRef::from_wkt(&catalogue.planning_crs_wkt)
        .map_err(|e| format!("planning CRS: {e}"))?;
    planning_crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);

    let plan_temp = work.join(format!(".plan-{}.tmp", std::process::id()));
    let reject_temp = work.join(format!(".rejections-{}.tmp", std::process::id()));
    let mut plan_writer =
        BufWriter::new(fs::File::create(&plan_temp).map_err(|e| format!("create plan: {e}"))?);
    let mut reject_writer = BufWriter::new(
        fs::File::create(&reject_temp).map_err(|e| format!("create rejections: {e}"))?,
    );
    let mut plan_digest = Sha256::new();
    let mut reject_digest = Sha256::new();
    let mut task_count = 0u64;
    let mut rejected_count = 0u64;
    let mut split_counts = [0u64; 3];
    let file = fs::File::open(&candidates_path).map_err(|e| format!("open candidates: {e}"))?;
    let mut previous_key: Option<(String, u32, u32)> = None;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("read candidate: {e}"))?;
        let candidate: CandidateRecord =
            serde_json::from_str(&line).map_err(|e| format!("parse candidate: {e}"))?;
        crate::logging::context(
            tracing::error_span!("patch", scene_id = %candidate.scene_id, patch_id = %candidate.candidate_id),
            "PLAN_PATCH_FAILED",
            || {
                let key = (
                    candidate.scene_id.clone(),
                    candidate.pixel_y,
                    candidate.pixel_x,
                );
                if previous_key
                    .as_ref()
                    .is_some_and(|previous| previous >= &key)
                {
                    return Err("candidate records are not strictly sorted".into());
                }
                previous_key = Some(key);
                let unit_index = *unit_lookup.get(&candidate.spatial_unit_id).ok_or_else(|| {
                    format!("candidate {} has unknown unit", candidate.candidate_id)
                })?;
                let assigned = assignments[unit_index];
                let reason = if candidate.status == CandidateStatus::RejectedLowValidRatio {
                    Some("REJECTED_LOW_VALID_RATIO")
                } else {
                    let source = source_crs.get(&candidate.scene_id).ok_or_else(|| {
                        format!("unknown scene in candidate: {}", candidate.scene_id)
                    })?;
                    let planning_footprint =
                        to_planning_footprint(&candidate.footprint, source, &planning_crs)?;
                    guard_rejection(
                        &planning_footprint,
                        assigned,
                        guard_meters,
                        &units,
                        &assignments,
                        &index,
                    )
                };
                if let Some(reason) = reason {
                    crate::logging::work_item("plan", reason);
                    write_line(
                        &mut reject_writer,
                        &mut reject_digest,
                        &RejectionRecord {
                            candidate_id: candidate.candidate_id,
                            scene_id: candidate.scene_id,
                            split: if candidate.status == CandidateStatus::Accepted {
                                Some(assigned)
                            } else {
                                None
                            },
                            reason: reason.into(),
                        },
                    )?;
                    rejected_count += 1;
                } else {
                    crate::logging::work_item("plan", "planned");
                    let patch_id = candidate.candidate_id;
                    let directory = assigned.directory();
                    let task = ExtractionTask {
                        patch_id: patch_id.clone(),
                        scene_id: candidate.scene_id,
                        scene_group_id: units[unit_index].scene_group_id.clone(),
                        spatial_unit_id: candidate.spatial_unit_id,
                        split: assigned,
                        pixel_x: candidate.pixel_x,
                        pixel_y: candidate.pixel_y,
                        width: candidate.width,
                        height: candidate.height,
                        world_bbox: candidate.footprint.bbox,
                        class_histogram: candidate.class_histogram,
                        valid_pixel_count: candidate.valid_pixel_count,
                        valid_ratio: candidate.valid_ratio,
                        output_image_path: format!("{directory}/images/{patch_id}.tif"),
                        output_label_path: format!("{directory}/labels/{patch_id}.tif"),
                    };
                    write_line(&mut plan_writer, &mut plan_digest, &task)?;
                    task_count += 1;
                    split_counts[assigned.index()] += 1;
                }

                tracing::debug!(
                    planned = task_count,
                    rejected = rejected_count,
                    "candidate planned"
                );
                Ok(())
            },
        )?;
        if (task_count + rejected_count).is_multiple_of(1024) {
            tracing::info!(
                planned = task_count,
                rejected = rejected_count,
                total = scan_summary.candidate_count,
                "plan progress"
            );
        }
    }
    if task_count + rejected_count != scan_summary.candidate_count {
        return Err("candidate count changed while planning".into());
    }
    for scene in &catalogue.scenes {
        if config.source_fingerprint(&scene.image.path, &scene.label.path)?
            != scene.source_fingerprint
        {
            return Err(format!(
                "source changed during split planning: {}",
                scene.scene_id
            ));
        }
    }
    for (i, count) in split_counts.iter().enumerate() {
        if require_split_patches && config.split_ratios[i] > 0.0 && *count == 0 {
            return Err(format!(
                "split {} has no usable patches after guard filtering",
                ["train", "val", "test"][i]
            ));
        }
    }
    flush_sync(&mut plan_writer)?;
    flush_sync(&mut reject_writer)?;
    drop(plan_writer);
    drop(reject_writer);
    let summary = PlanSummary {
        schema_version: 1,
        algorithm_version: 1,
        config_hash: config.config_hash.clone(),
        source_fingerprints: current_fingerprints,
        scan_candidates_sha256: scan_summary.candidates_sha256,
        scan_units_sha256: scan_summary.units_sha256,
        plan_sha256: format!("{:x}", plan_digest.finalize()),
        rejections_sha256: format!("{:x}", reject_digest.finalize()),
        assignments: units
            .iter()
            .zip(&assignments)
            .zip(block_ids)
            .map(|((unit, split), block_id)| UnitAssignment {
                spatial_unit_id: unit.spatial_unit_id.clone(),
                split: *split,
                block_id,
            })
            .collect(),
        task_count,
        rejected_count,
        split_counts,
    };
    fs::rename(plan_temp, work.join("extraction_plan.jsonl"))
        .map_err(|e| format!("publish plan: {e}"))?;
    fs::rename(reject_temp, work.join("plan_rejections.jsonl"))
        .map_err(|e| format!("publish rejections: {e}"))?;
    let summary_temp = work.join(format!(".plan-summary-{}.tmp", std::process::id()));
    fs::write(
        &summary_temp,
        serde_json::to_vec_pretty(&summary).map_err(|e| format!("serialize plan summary: {e}"))?,
    )
    .map_err(|e| format!("write plan summary: {e}"))?;
    fs::rename(summary_temp, work.join("plan.json"))
        .map_err(|e| format!("publish plan summary: {e}"))?;
    tracing::info!(planned = summary.task_count, rejected = summary.rejected_count, split_counts = ?summary.split_counts, "plan summary");
    Ok(summary)
}

/// Per-unit split and, in `geographic_block` mode, the unit's block ID.
type UnitSplits = (Vec<Split>, Vec<Option<String>>);

fn assign_splits(
    config: &LoadedConfig,
    units: &[UnitRecord],
    scenes: &[crate::discovery::SceneMetadata],
) -> Result<UnitSplits, String> {
    let (atoms, block_ids) = match config.spatial_assignment {
        SpatialAssignment::SpatialUnit => {
            (scene_group_atoms(units, scenes), vec![None; units.len()])
        }
        SpatialAssignment::GeographicBlock { width_m, height_m } => {
            let (atoms, ids) = geographic_block_atoms(units, width_m, height_m)?;
            (atoms, ids.into_iter().map(Some).collect())
        }
    };
    Ok((allocate_atoms(config, units.len(), atoms)?, block_ids))
}

/// Singleton units form atoms; every unit of a multi-scene overlap group forms one atom.
fn scene_group_atoms(
    units: &[UnitRecord],
    scenes: &[crate::discovery::SceneMetadata],
) -> Vec<Atom> {
    let mut group_scenes = BTreeMap::<String, BTreeSet<String>>::new();
    for scene in scenes {
        group_scenes
            .entry(scene.scene_group_id.clone())
            .or_default()
            .insert(scene.scene_id.clone());
    }
    let mut atoms = Vec::<Atom>::new();
    let mut multi = BTreeMap::<String, Vec<usize>>::new();
    for (i, unit) in units.iter().enumerate() {
        if group_scenes[&unit.scene_group_id].len() > 1 {
            multi
                .entry(unit.scene_group_id.clone())
                .or_default()
                .push(i);
        } else {
            atoms.push(make_atom(unit.spatial_unit_id.clone(), vec![i], units));
        }
    }
    for (id, indices) in multi {
        atoms.push(make_atom(id, indices, units));
    }
    atoms
}

/// Group units from all scenes by the fixed planning-CRS block containing the
/// centre of their planning-footprint bounding box. Blocks are half-open
/// `[k * size, (k + 1) * size)`, so a centre on a boundary belongs to the block
/// above/right of it. Scene overlap groups are deliberately ignored.
fn geographic_block_atoms(
    units: &[UnitRecord],
    width_m: f64,
    height_m: f64,
) -> Result<(Vec<Atom>, Vec<String>), String> {
    let mut blocks = BTreeMap::<(i64, i64), Vec<usize>>::new();
    let mut block_ids = Vec::with_capacity(units.len());
    let mut oversized = 0usize;
    for (i, unit) in units.iter().enumerate() {
        let b = unit.planning_footprint.bbox;
        let key = (
            block_index((b.min_x + b.max_x) / 2.0, width_m)?,
            block_index((b.min_y + b.max_y) / 2.0, height_m)?,
        );
        if b.max_x - b.min_x > width_m || b.max_y - b.min_y > height_m {
            oversized += 1;
        }
        block_ids.push(block_id(key));
        blocks.entry(key).or_default().push(i);
    }
    if oversized > 0 {
        tracing::warn!(
            oversized_units = oversized,
            block_width_m = width_m,
            block_height_m = height_m,
            "spatial units exceed the geographic block size; reduce spatial.unit_width/unit_height for finer allocation"
        );
    }
    let atoms: Vec<Atom> = blocks
        .into_iter()
        .map(|(key, mut indices)| {
            // Unit order inside a block must not affect the floating-point centre.
            indices.sort_by(|a, b| units[*a].spatial_unit_id.cmp(&units[*b].spatial_unit_id));
            make_atom(block_id(key), indices, units)
        })
        .collect();
    tracing::info!(
        blocks = atoms.len(),
        units = units.len(),
        "geographic block atoms"
    );
    Ok((atoms, block_ids))
}

/// Exact half-open grid index for a finite planning coordinate.
fn block_index(coordinate: f64, size: f64) -> Result<i64, String> {
    /// Keep indices exactly representable so block bounds round-trip through f64.
    const MAX_INDEX: f64 = 9_007_199_254_740_992.0; // 2^53
    let mut k = (coordinate / size).floor();
    if !k.is_finite() || k.abs() >= MAX_INDEX {
        return Err(format!(
            "planning coordinate {coordinate} is outside the geographic block grid"
        ));
    }
    // Correct the quotient's rounding so the result is exactly k*size <= c < (k+1)*size.
    if (k + 1.0) * size <= coordinate {
        k += 1.0;
    } else if k * size > coordinate {
        k -= 1.0;
    }
    Ok(k as i64)
}

fn block_id((x, y): (i64, i64)) -> String {
    format!("block_x{x}_y{y}")
}

/// Ordered spatial sweep over atoms; contiguous prefixes become train/val/test.
fn allocate_atoms(
    config: &LoadedConfig,
    unit_count: usize,
    mut atoms: Vec<Atom>,
) -> Result<Vec<Split>, String> {
    if atoms.len() < 3 {
        return Err(
            "at least three spatial assignment groups are required for train/val/test".into(),
        );
    }
    let x_axis = config.seed.is_multiple_of(2);
    atoms.sort_by(|a, b| {
        let a_coord = if x_axis { a.center_x } else { a.center_y };
        let b_coord = if x_axis { b.center_x } else { b.center_y };
        a_coord
            .partial_cmp(&b_coord)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    if config.seed % 4 >= 2 {
        atoms.reverse();
    }
    let mut prefix = Vec::with_capacity(atoms.len() + 1);
    prefix.push(0u64);
    for atom in &atoms {
        prefix.push(prefix.last().copied().unwrap() + atom.weight);
    }
    let total = *prefix.last().unwrap();
    if total == 0 {
        return Err("no candidates passed valid class filtering".into());
    }
    let positive_suffix: Vec<usize> = (0..=atoms.len())
        .rev()
        .scan(0usize, |count, i| {
            if i < atoms.len() && atoms[i].weight > 0 {
                *count += 1;
            }
            Some(*count)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let first = (1..atoms.len() - 1)
        .filter(|i| prefix[*i] > 0 && positive_suffix[*i] >= 2)
        .min_by(|a, b| {
            score(prefix[*a], total, config.split_ratios[0])
                .total_cmp(&score(prefix[*b], total, config.split_ratios[0]))
                .then_with(|| a.cmp(b))
        })
        .ok_or("insufficient accepted spatial groups for three splits")?;
    let second = (first + 1..atoms.len())
        .filter(|j| prefix[*j] > prefix[first] && prefix[*j] < total)
        .min_by(|a, b| {
            score(
                prefix[*a],
                total,
                config.split_ratios[0] + config.split_ratios[1],
            )
            .total_cmp(&score(
                prefix[*b],
                total,
                config.split_ratios[0] + config.split_ratios[1],
            ))
            .then_with(|| a.cmp(b))
        })
        .ok_or("insufficient accepted spatial groups for validation/test")?;
    let mut assignments = vec![Split::Train; unit_count];
    for (i, atom) in atoms.into_iter().enumerate() {
        let split = if i < first {
            Split::Train
        } else if i < second {
            Split::Val
        } else {
            Split::Test
        };
        for unit_index in atom.unit_indices {
            assignments[unit_index] = split;
        }
    }
    Ok(assignments)
}

fn score(cumulative: u64, total: u64, target: f64) -> f64 {
    (cumulative as f64 / total as f64 - target).abs()
}

fn make_atom(id: String, unit_indices: Vec<usize>, units: &[UnitRecord]) -> Atom {
    let weight = unit_indices
        .iter()
        .map(|i| units[*i].accepted_candidate_count)
        .sum();
    let center_x = unit_indices
        .iter()
        .map(|i| {
            (units[*i].planning_footprint.bbox.min_x + units[*i].planning_footprint.bbox.max_x)
                / 2.0
        })
        .sum::<f64>()
        / unit_indices.len() as f64;
    let center_y = unit_indices
        .iter()
        .map(|i| {
            (units[*i].planning_footprint.bbox.min_y + units[*i].planning_footprint.bbox.max_y)
                / 2.0
        })
        .sum::<f64>()
        / unit_indices.len() as f64;
    Atom {
        id,
        unit_indices,
        weight,
        center_x,
        center_y,
    }
}

pub(crate) fn guard_in_meters(
    config: &LoadedConfig,
    scenes: &[crate::discovery::SceneMetadata],
    planning_wkt: &str,
) -> Result<f64, String> {
    match config.guard_unit {
        GuardUnit::Meters => Ok(config.guard_value),
        GuardUnit::Pixels => {
            let mut scale = 0.0f64;
            let mut planning_crs =
                SpatialRef::from_wkt(planning_wkt).map_err(|e| format!("planning CRS: {e}"))?;
            planning_crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
            for scene in scenes {
                let mut source_crs =
                    SpatialRef::from_wkt(&scene.crs_wkt).map_err(|e| format!("source CRS: {e}"))?;
                source_crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
                if source_crs != planning_crs {
                    return Err("pixel guard requires a common native metre CRS; use a metre guard for transformed scenes".into());
                }
                let gt = scene.geotransform;
                scale = scale
                    .max((gt[1] * gt[1] + gt[2] * gt[2] + gt[4] * gt[4] + gt[5] * gt[5]).sqrt());
            }
            let guard = config.guard_value * scale;
            if !guard.is_finite() {
                return Err("pixel guard converts to non-finite metre distance".into());
            }
            Ok(guard)
        }
    }
}

fn guard_rejection(
    patch: &PlanningFootprint,
    split: Split,
    guard: f64,
    units: &[UnitRecord],
    assignments: &[Split],
    index: &RTree<IndexedUnit>,
) -> Option<&'static str> {
    let query = envelope(patch, guard + 0.02);
    let mut near_guard = false;
    for nearby in index.locate_in_envelope_intersecting(&query) {
        if assignments[nearby.index] == split {
            continue;
        }
        let other = &units[nearby.index].planning_footprint;
        if patch.intersects(other) {
            return Some("REJECTED_CROSS_SPLIT_BOUNDARY");
        }
        if patch.distance_meters(other) < guard + 0.02 {
            near_guard = true;
        }
    }
    if near_guard {
        Some("REJECTED_GUARD_BAND")
    } else {
        None
    }
}

fn envelope(footprint: &PlanningFootprint, expand: f64) -> AABB<[f64; 2]> {
    let b = footprint.bbox;
    AABB::from_corners(
        [b.min_x - expand, b.min_y - expand],
        [b.max_x + expand, b.max_y + expand],
    )
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
}

fn read_json_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, String> {
    let file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    BufReader::new(file)
        .lines()
        .map(|line| {
            let line = line.map_err(|e| format!("read {}: {e}", path.display()))?;
            serde_json::from_str(&line).map_err(|e| format!("parse {}: {e}", path.display()))
        })
        .collect()
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut HashWriter(&mut hash))
        .map_err(|e| format!("hash {}: {e}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}

struct HashWriter<'a>(&'a mut Sha256);
impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_line<T: Serialize>(
    writer: &mut BufWriter<fs::File>,
    hash: &mut Sha256,
    value: &T,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("serialize plan record: {e}"))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .map_err(|e| format!("write plan record: {e}"))?;
    hash.update(&bytes);
    Ok(())
}

fn flush_sync(writer: &mut BufWriter<fs::File>) -> Result<(), String> {
    writer
        .flush()
        .map_err(|e| format!("flush plan file: {e}"))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|e| format!("sync plan file: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Footprint;

    fn unit_at(id: &str, scene: &str, x: f64, y: f64, size: u32) -> UnitRecord {
        let native = Footprint::from_window(
            [x, 1.0, 0.0, y + f64::from(size), 0.0, -1.0],
            0,
            0,
            size,
            size,
        )
        .unwrap();
        let planning = PlanningFootprint {
            vertices: native.corners.to_vec(),
            bbox: native.bbox,
        };
        UnitRecord {
            spatial_unit_id: id.into(),
            scene_id: scene.into(),
            // Every scene overlaps: one scene group, as in the multi-temporal failure.
            scene_group_id: "all".into(),
            pixel_x: 0,
            pixel_y: 0,
            width: size,
            height: size,
            footprint: native,
            planning_footprint: planning,
            candidate_count: 1,
            accepted_candidate_count: 1,
            valid_pixel_count: 1,
            class_histogram: vec![0, 1],
        }
    }

    fn block_config(width_m: f64, height_m: f64) -> LoadedConfig {
        let mut config = LoadedConfig::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/fixture.toml"
        ))
        .unwrap();
        config.spatial_assignment = SpatialAssignment::GeographicBlock { width_m, height_m };
        config.split_ratios = [0.6, 0.2, 0.2];
        config
    }

    /// Five locations along x, each observed on three dates (scenes).
    fn multi_temporal_units() -> Vec<UnitRecord> {
        let mut units = Vec::new();
        for date in ["d1", "d2", "d3"] {
            for column in 0..5 {
                units.push(unit_at(
                    &format!("{date}-{column}"),
                    date,
                    f64::from(column) * 100.0 + 10.0,
                    10.0,
                    80,
                ));
            }
        }
        units
    }

    #[test]
    fn block_index_is_half_open_and_origin_anchored() {
        assert_eq!(block_index(0.0, 100.0).unwrap(), 0);
        assert_eq!(block_index(99.999, 100.0).unwrap(), 0);
        assert_eq!(block_index(100.0, 100.0).unwrap(), 1);
        assert_eq!(block_index(-0.001, 100.0).unwrap(), -1);
        assert_eq!(block_index(-100.0, 100.0).unwrap(), -1);
        // 0.3 / 0.1 rounds to 2.9999999999999996; the exact product decides the tie.
        assert_eq!(
            block_index(0.3, 0.1).unwrap(),
            i64::from(3.0 * 0.1 <= 0.3) + 2
        );
        for k in -1000i32..1000 {
            let edge = f64::from(k) * 0.7;
            assert_eq!(block_index(edge, 0.7).unwrap(), i64::from(k), "edge {edge}");
        }
        assert!(block_index(1e300, 1e-6).is_err());
    }

    #[test]
    fn geographic_blocks_split_overlapping_scene_group_by_location() {
        let config = block_config(100.0, 100.0);
        let units = multi_temporal_units();
        let scenes = [];
        let (splits, ids) = assign_splits(&config, &units, &scenes).unwrap();
        let ids: Vec<String> = ids.into_iter().map(Option::unwrap).collect();
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 5);
        for split in [Split::Train, Split::Val, Split::Test] {
            assert!(splits.contains(&split), "missing {split:?}");
        }
        // All dates of one location share a block and a split.
        for column in 0..5 {
            assert!(
                (1..3).all(|date| splits[date * 5 + column] == splits[column]),
                "column {column}"
            );

            assert_eq!(ids[column], format!("block_x{column}_y0"));
            assert_eq!(ids[column], ids[10 + column]);
        }
        // Three non-empty blocks are required.
        let narrow: Vec<_> = ["d1", "d2", "d3"]
            .iter()
            .flat_map(|date| {
                (0..2).map(move |c| {
                    unit_at(
                        &format!("{date}-{c}"),
                        date,
                        f64::from(c) * 100.0 + 10.0,
                        10.0,
                        80,
                    )
                })
            })
            .collect();
        assert!(
            assign_splits(&config, &narrow, &scenes)
                .unwrap_err()
                .contains("three spatial assignment groups")
        );
    }

    #[test]
    fn geographic_block_assignment_ignores_unit_order_and_boundary_ties_are_stable() {
        let mut config = block_config(100.0, 100.0);
        let mut units = multi_temporal_units();
        // Centre exactly on x = 500 belongs to block 5, not block 4.
        units.push(unit_at("edge", "d1", 460.0, 10.0, 80));
        let expected = assign_splits(&config, &units, &[]).unwrap();
        let by_id =
            |units: &[UnitRecord], result: &UnitSplits| -> BTreeMap<String, (Split, String)> {
                units
                    .iter()
                    .zip(result.0.iter().zip(&result.1))
                    .map(|(unit, (split, id))| {
                        (unit.spatial_unit_id.clone(), (*split, id.clone().unwrap()))
                    })
                    .collect()
            };
        let reference = by_id(&units, &expected);
        assert_eq!(reference["edge"].1, "block_x5_y0");
        units.reverse();
        units.rotate_left(4);
        assert_eq!(
            by_id(&units, &assign_splits(&config, &units, &[]).unwrap()),
            reference
        );
        for seed in 0..4 {
            config.seed = seed;
            let first = assign_splits(&config, &units, &[]).unwrap();
            assert_eq!(first, assign_splits(&config, &units, &[]).unwrap());
        }
    }

    #[test]
    fn guard_rejects_candidates_near_other_block_splits_but_not_other_dates() {
        let config = block_config(100.0, 100.0);
        let units = multi_temporal_units();
        let (splits, _) = assign_splits(&config, &units, &[]).unwrap();
        let index = RTree::bulk_load(
            units
                .iter()
                .enumerate()
                .map(|(index, unit)| IndexedUnit {
                    index,
                    envelope: envelope(&unit.planning_footprint, 0.0),
                })
                .collect(),
        );
        // Find adjacent columns with different splits; their gap is 20 m.
        let column = (0..4).find(|c| splits[*c] != splits[c + 1]).unwrap();
        let right_edge = unit_at(
            "probe",
            "d2",
            f64::from(column as u32) * 100.0 + 80.0,
            10.0,
            10,
        );
        let interior = unit_at(
            "probe",
            "d2",
            f64::from(column as u32) * 100.0 + 40.0,
            10.0,
            10,
        );
        let split = splits[5 + column];
        let check = |patch: &UnitRecord, guard| {
            guard_rejection(
                &patch.planning_footprint,
                split,
                guard,
                &units,
                &splits,
                &index,
            )
        };
        assert_eq!(check(&right_edge, 25.0), Some("REJECTED_GUARD_BAND"));
        assert_eq!(check(&right_edge, 10.0), None);
        // Overlap with the same location's other dates never triggers rejection.
        assert_eq!(check(&interior, 25.0), None);
    }

    #[test]
    fn guard_checks_nearby_regions_across_scene_files() {
        let crs = SpatialRef::from_epsg(32633).unwrap();
        let make_unit = |scene: &str, x: f64| {
            let native =
                Footprint::from_window([x, 1.0, 0.0, 0.0, 0.0, 1.0], 0, 0, 10, 10).unwrap();
            let planning = to_planning_footprint(&native, &crs, &crs).unwrap();
            UnitRecord {
                spatial_unit_id: scene.into(),
                scene_id: scene.into(),
                scene_group_id: scene.into(),
                pixel_x: 0,
                pixel_y: 0,
                width: 10,
                height: 10,
                footprint: native,
                planning_footprint: planning,
                candidate_count: 1,
                accepted_candidate_count: 1,
                valid_pixel_count: 100,
                class_histogram: vec![100],
            }
        };
        let units = vec![make_unit("first", 0.0), make_unit("second", 12.0)];
        let index = RTree::bulk_load(
            units
                .iter()
                .enumerate()
                .map(|(index, unit)| IndexedUnit {
                    index,
                    envelope: envelope(&unit.planning_footprint, 0.0),
                })
                .collect(),
        );
        let patch = &units[0].planning_footprint;
        assert_eq!(
            guard_rejection(
                patch,
                Split::Train,
                5.0,
                &units,
                &[Split::Train, Split::Val],
                &index
            ),
            Some("REJECTED_GUARD_BAND")
        );
        assert_eq!(
            guard_rejection(
                patch,
                Split::Train,
                1.0,
                &units,
                &[Split::Train, Split::Val],
                &index
            ),
            None
        );
        assert_eq!(
            guard_rejection(
                patch,
                Split::Train,
                5.0,
                &units,
                &[Split::Train, Split::Train],
                &index
            ),
            None
        );
    }
}
