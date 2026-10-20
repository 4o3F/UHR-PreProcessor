//! Business estimates from a frozen plan. No image raster pixels are read.
use crate::{
    candidate_scan::{CandidateRecord, ScanSummary},
    config::LoadedConfig,
    discovery::discover,
    label_cache::verified_cache_path,
    split_plan::{ExtractionTask, PlanSummary, RejectionRecord},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
};

const MAX_RECORD: u64 = 16 * 1024 * 1024;
fn add(a: u64, b: u64) -> Result<u64, String> {
    a.checked_add(b)
        .ok_or_else(|| "plan statistics overflow".into())
}
fn mul(a: u64, b: u64) -> Result<u64, String> {
    a.checked_mul(b)
        .ok_or_else(|| "plan storage estimate overflow".into())
}
fn histogram(dst: &mut [u64], src: &[u64], pixels: u64) -> Result<(), String> {
    if dst.len() != src.len() || src.iter().try_fold(0, |a, &b| add(a, b))? != pixels {
        return Err("plan histogram dimensions/count mismatch".into());
    }
    for (a, &b) in dst.iter_mut().zip(src) {
        *a = add(*a, b)?;
    }
    Ok(())
}
fn ratios(hist: &[u64]) -> Vec<f64> {
    let sum = hist.iter().map(|&v| v as f64).sum::<f64>();
    hist.iter()
        .map(|&v| if sum > 0.0 { v as f64 / sum } else { 0.0 })
        .collect()
}
fn records<T: DeserializeOwned>(
    path: &Path,
    mut visit: impl FnMut(T) -> Result<(), String>,
) -> Result<(), String> {
    let mut input = BufReader::new(fs::File::open(path).map_err(|e| e.to_string())?);
    loop {
        let mut line = Vec::new();
        (&mut input)
            .take(MAX_RECORD + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if line.is_empty() {
            break;
        }
        if line.len() as u64 > MAX_RECORD {
            return Err("plan statistics record exceeds fixed limit".into());
        }
        visit(
            serde_json::from_slice(&line)
                .map_err(|e| format!("parse statistics source {}: {e}", path.display()))?,
        )?;
    }
    Ok(())
}
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_RECORD {
        return Err("plan summary exceeds fixed limit".into());
    }
    serde_json::from_reader(file).map_err(|e| e.to_string())
}
fn sha(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn summarize(config: &LoadedConfig) -> Result<Value, String> {
    crate::logging::stage("plan-statistics", "PLAN_STATISTICS_FAILED", || {
        summarize_inner(config)
    })
}
fn summarize_inner(config: &LoadedConfig) -> Result<Value, String> {
    let work = &config.work_root;
    let plan: PlanSummary = read_json(&work.join("plan.json"))?;
    let scan: ScanSummary = read_json(&work.join("scan.json"))?;
    if plan.schema_version != 1
        || plan.algorithm_version != 1
        || scan.schema_version != 1
        || plan.config_hash != config.config_hash
        || scan.config_hash != config.config_hash
        || plan.scan_candidates_sha256 != scan.candidates_sha256
        || plan.scan_units_sha256 != scan.units_sha256
        || sha(&work.join("extraction_plan.jsonl"))? != plan.plan_sha256
        || sha(&work.join("plan_rejections.jsonl"))? != plan.rejections_sha256
        || sha(&work.join("candidates.jsonl"))? != scan.candidates_sha256
        || sha(&work.join("spatial_units.jsonl"))? != scan.units_sha256
    {
        return Err("statistics inputs differ from frozen scan/plan".into());
    }
    let catalogue = discover(config)?;
    let fingerprints: Vec<_> = catalogue
        .scenes
        .iter()
        .map(|s| (s.scene_id.clone(), s.source_fingerprint.clone()))
        .collect();
    if fingerprints != plan.source_fingerprints || fingerprints != scan.source_fingerprints {
        return Err("statistics source fingerprints are stale".into());
    }
    let scenes: BTreeMap<_, _> = catalogue
        .scenes
        .iter()
        .map(|s| (s.scene_id.as_str(), s))
        .collect();
    let mut candidate_hist = vec![0; config.classes.len()];
    let mut planned_hist = candidate_hist.clone();
    let mut split_hist = [
        candidate_hist.clone(),
        candidate_hist.clone(),
        candidate_hist.clone(),
    ];
    let mut candidates = 0;
    let mut planned = 0;
    let mut rejected = 0;
    let mut split_counts = [0u64; 3];
    let mut image_bytes = 0;
    let mut label_bytes = 0;
    let mut mask_bytes = 0;
    let label_width = if config.classes.iter().any(|c| c.id > 255) {
        2
    } else {
        1
    };
    records::<CandidateRecord>(&work.join("candidates.jsonl"), |c| {
        histogram(
            &mut candidate_hist,
            &c.class_histogram,
            mul(
                u64::from(config.patch_width),
                u64::from(config.patch_height),
            )?,
        )?;
        candidates = add(candidates, 1)?;
        Ok(())
    })?;
    records::<ExtractionTask>(&work.join("extraction_plan.jsonl"), |t| {
        let scene = scenes
            .get(t.scene_id.as_str())
            .ok_or("unknown scene in plan statistics")?;
        let pixels = mul(u64::from(t.width), u64::from(t.height))?;
        let width = scene.bands.iter().try_fold(0u64, |sum, b| {
            let width = match b.dtype.as_str() {
                "Byte" | "UInt8" | "Int8" => 1,
                "UInt16" | "Int16" => 2,
                "UInt32" | "Int32" | "Float32" => 4,
                "UInt64" | "Int64" | "Float64" => 8,
                other => return Err(format!("cannot estimate unsupported dtype: {other}")),
            };
            add(sum, width)
        })?;
        image_bytes = add(image_bytes, mul(pixels, width)?)?;
        label_bytes = add(label_bytes, mul(pixels, label_width)?)?;
        mask_bytes = add(mask_bytes, pixels)?;
        histogram(&mut planned_hist, &t.class_histogram, pixels)?;
        histogram(&mut split_hist[t.split.index()], &t.class_histogram, pixels)?;
        split_counts[t.split.index()] = add(split_counts[t.split.index()], 1)?;
        planned = add(planned, 1)?;
        Ok(())
    })?;
    let mut reasons = BTreeMap::<String, u64>::new();
    records::<RejectionRecord>(&work.join("plan_rejections.jsonl"), |r| {
        let count = reasons.entry(r.reason).or_default();
        *count = add(*count, 1)?;
        rejected = add(rejected, 1)?;
        Ok(())
    })?;
    if candidates != scan.candidate_count
        || planned != plan.task_count
        || rejected != plan.rejected_count
        || split_counts != plan.split_counts
        || add(planned, rejected)? != candidates
    {
        return Err("plan statistics count mismatch".into());
    }
    let cache_bytes = catalogue.scenes.iter().try_fold(0, |sum, s| {
        let p = verified_cache_path(config, s)?;
        add(sum, fs::metadata(p).map_err(|e| e.to_string())?.len())
    })?;
    let per_split:BTreeMap<_,_>=["train","val","test"].into_iter().enumerate().map(|(i,name)|{
        (name,json!({"planned_patch_count":split_counts[i],"class_histogram":split_hist[i],"class_ratio":ratios(&split_hist[i])}))
    }).collect();
    let empty_required_splits: Vec<_> = ["train", "val", "test"]
        .into_iter()
        .enumerate()
        .filter(|(i, _)| config.split_ratios[*i] > 0.0 && split_counts[*i] == 0)
        .map(|(_, name)| name)
        .collect();
    let report = json!({"schema_version":1,"stage":"dataset_plan","config_hash":config.config_hash,
        "fingerprint_mode":config.fingerprint_mode,"plan_sha256":plan.plan_sha256,"source_fingerprints":plan.source_fingerprints,
        "scene_count":catalogue.scenes.len(),"candidate_count":candidates,"estimated_accepted_count":planned,
        "planned_count":planned,"rejected_count":rejected,"split_counts":split_counts,
        "classes":config.classes,"candidate_class_histogram":candidate_hist,"planned_class_histogram":planned_hist,
        "planned_class_ratio":ratios(&planned_hist),"histogram_unit":"pixels across patch windows; overlap may count the same source pixel more than once",
        "per_split":per_split,"rejection_reasons":reasons,
        "estimated_guard_discard_count":add(*reasons.get("REJECTED_GUARD_BAND").unwrap_or(&0),*reasons.get("REJECTED_CROSS_SPLIT_BOUNDARY").unwrap_or(&0))?,
        "image_nodata_evaluated":false,"training_statistics":{"status":"not_computed","reason":"requires delivered training image pixels"},"estimated_augmented_count":0,"estimated_augmentation_expansion_ratio":1.0,
        "empty_required_splits":empty_required_splits,
        "storage_estimate":{"uncompressed_image_pixel_bytes":image_bytes,"uncompressed_label_pixel_bytes":label_bytes,
            "mask_pixel_bytes_upper_bound":mask_bytes,"uncompressed_patch_pixel_bytes":add(image_bytes,label_bytes)?,
            "uncompressed_patch_pixel_bytes_with_mask_upper_bound":add(add(image_bytes,label_bytes)?,mask_bytes)?,"label_cache_bytes_on_disk":cache_bytes,
            "basis":"uncompressed planned pixels, up to one byte/pixel internal image mask; codec compression, raster headers, manifests and filesystem overhead are excluded; not an exact disk-space bound"}});
    let metadata = work.join("metadata");
    fs::create_dir_all(&metadata).map_err(|e| e.to_string())?;
    let temporary = metadata.join(format!(".stats-{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temporary).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut file, &report).map_err(|e| e.to_string())?;
        file.write_all(b"\n").map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&temporary, metadata.join("stats.json")).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result?;
    Ok(report)
}
