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
    config::{GuardUnit, LoadedConfig},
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
    let assignments = assign_splits(config, &units, &catalogue.scenes)?;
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
            .map(|(unit, split)| UnitAssignment {
                spatial_unit_id: unit.spatial_unit_id.clone(),
                split: *split,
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

fn assign_splits(
    config: &LoadedConfig,
    units: &[UnitRecord],
    scenes: &[crate::discovery::SceneMetadata],
) -> Result<Vec<Split>, String> {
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
    let mut assignments = vec![Split::Train; units.len()];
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
