//! Conservative extraction admission weights, separate from measured process RSS.

use std::{
    collections::BTreeMap,
    io::Write,
    sync::{Mutex, MutexGuard},
};

use serde::Serialize;

use crate::{
    config::LoadedConfig,
    discovery::SceneMetadata,
    split_plan::{ExtractionTask, PlanSummary},
};

pub(crate) const MIB: usize = 1024 * 1024;
static CACHE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct ExtractionBudget {
    pub capacity: usize,
    pub reserved: usize,
    pub line_limit: usize,
    pub manifest_rows: usize,
    weights: BTreeMap<String, usize>,
    patch_size: (u32, u32),
    class_count: usize,
}

fn add(a: usize, b: usize) -> Result<usize, String> {
    a.checked_add(b)
        .ok_or_else(|| "extraction budget arithmetic overflow".into())
}

fn mul(a: usize, b: usize) -> Result<usize, String> {
    a.checked_mul(b)
        .ok_or_else(|| "extraction budget arithmetic overflow".into())
}

struct JsonSize(usize);
impl Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("metadata size overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_size(value: &impl Serialize) -> Result<usize, String> {
    let mut size = JsonSize(0);
    serde_json::to_writer(&mut size, value)
        .map_err(|e| format!("estimate extraction metadata: {e}"))?;
    Ok(size.0)
}

impl ExtractionBudget {
    pub fn new(
        config: &LoadedConfig,
        scenes: &[SceneMetadata],
        plan: &PlanSummary,
    ) -> Result<Self, String> {
        let pixels = mul(config.patch_width as usize, config.patch_height as usize)?;
        let mut metadata = add(1024, mul(config.classes.len(), 32)?)?;
        let mut weights = BTreeMap::new();
        for scene in scenes {
            let strings = [
                scene.scene_id.len(),
                scene.scene_group_id.len(),
                scene.crs_wkt.len(),
                scene.image.path.as_os_str().len(),
                scene.label.path.as_os_str().len(),
            ]
            .into_iter()
            .try_fold(0, add)?;
            metadata = metadata.max(add(
                add(
                    add(1024, mul(config.classes.len(), 40)?)?,
                    mul(scene.bands.len(), 128)?,
                )?,
                mul(strings, 8)?,
            )?);
            let mut sample_bytes = 0;
            let mut block_bytes = 0;
            for band in &scene.bands {
                let bytes = match band.dtype.as_str() {
                    "Byte" | "UInt8" | "Int8" => 1,
                    "UInt16" | "Int16" => 2,
                    "UInt32" | "Int32" | "Float32" => 4,
                    "UInt64" | "Int64" | "Float64" => 8,
                    dtype => return Err(format!("cannot budget unsupported dtype: {dtype}")),
                };
                sample_bytes = add(sample_bytes, bytes)?;
                block_bytes = add(
                    block_bytes,
                    mul(
                        mul(band.block_width as usize, band.block_height as usize)?,
                        bytes,
                    )?,
                )?;
            }
            // Four full image payloads conservatively cover read/write/verification
            // and codecs. Add Float64 nodata, labels, masks, source decode blocks,
            // and the UInt16 256x256 class-cache tile (even for UInt8 labels).
            let buffers = add(
                mul(pixels, add(mul(sample_bytes, 4)?, 20)?)?,
                mul(add(block_bytes, 256 * 256 * 2)?, 4)?,
            )?;
            weights.insert(scene.scene_id.clone(), buffers);
        }
        for weight in weights.values_mut() {
            *weight = add(*weight, mul(metadata, 3)?)?;
        }
        // Reserve simultaneous rows, Arrow conversion and encoder allocations.
        let row_workspace = mul(metadata, 8)?;
        let manifest_rows = (config.manifest_buffer_bytes / row_workspace).min(1024);
        if manifest_rows == 0 {
            return Err("Manifest buffer cannot hold one estimated row; increase performance.manifest_buffer_mb".into());
        }
        // Parquet retains flushed row-group footer metadata until close. Account
        // for it up front, rather than pretending only the active group exists.
        let groups = usize::try_from(plan.task_count)
            .map_err(|_| "plan task count exceeds address space")?
            .div_ceil(manifest_rows);
        let footers = mul(groups, add(32 * 1024, mul(metadata, 4)?)?)?;
        let catalogue = scenes
            .iter()
            .try_fold(0, |size, scene| add(size, json_size(scene)?))?;
        let mut reserved = add(config.gdal_cache_bytes, config.manifest_buffer_bytes)?;
        reserved = add(reserved, mul(add(catalogue, json_size(plan)?)?, 4)?)?;
        reserved = add(reserved, footers)?;
        // Per-scene/global training accumulators and their JSON report coexist
        // at publication. Queued patch summaries are included in metadata above.
        let training_report = scenes.iter().try_fold(0, |bytes, scene| {
            add(
                bytes,
                add(
                    add(2048, mul(config.classes.len(), 128)?)?,
                    mul(scene.bands.len(), 4096)?,
                )?,
            )
        })?;
        reserved = add(reserved, mul(training_report, 2)?)?;
        reserved = add(reserved, mul(json_size(&config.training_band_names)?, 8)?)?;
        reserved = add(reserved, add(32 * MIB, mul(config.workers, 2 * MIB)?)?)?;
        // CLI metadata ledger plus the shared task-state connection, 2 MiB each.
        reserved = add(reserved, 4 * MIB)?;
        // At most 32 prefetched descriptors, one lookahead, plus the bounded
        // serialized plan line and decode copy. No pixel prefetch is allowed.
        reserved = add(reserved, mul(metadata, 33 * 3 + 54)?)?;
        let capacity = config
            .memory_budget_bytes
            .checked_sub(reserved)
            .filter(|remaining| *remaining > 0)
            .ok_or_else(|| {
                format!(
                    "memory budget {} cannot cover reserved extraction bytes {reserved}",
                    config.memory_budget_bytes
                )
            })?;
        Ok(Self {
            capacity,
            reserved,
            line_limit: mul(metadata, 6)?,
            manifest_rows,
            weights,
            patch_size: (config.patch_width, config.patch_height),
            class_count: config.classes.len(),
        })
    }

    pub fn weight(&self, task: &ExtractionTask) -> Result<usize, String> {
        if (task.width, task.height) != self.patch_size
            || task.class_histogram.len() != self.class_count
        {
            return Err("plan task dimensions or classes differ from budgeted patch policy".into());
        }
        let bytes = *self
            .weights
            .get(&task.scene_id)
            .ok_or_else(|| format!("cannot budget unknown scene: {}", task.scene_id))?;
        if bytes > self.capacity {
            return Err(format!(
                "one patch requires {bytes} estimated bytes, but only {} are available; increase performance.memory_budget",
                self.capacity
            ));
        }
        Ok(bytes)
    }
}

/// GDAL's block cache is process-global and may already have been initialized.
/// Serialize our raster-stage guards and restore the previous cap on every exit.
pub(crate) struct GdalCacheGuard {
    previous: i64,
    _lock: MutexGuard<'static, ()>,
}

impl GdalCacheGuard {
    pub fn set(bytes: usize) -> Result<Self, String> {
        let bytes = i64::try_from(bytes).map_err(|_| "GDAL cache size exceeds i64")?;
        let lock = CACHE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: these GDAL APIs read/set a scalar global cache cap and accept
        // no pointers. Our guards are serialized and workers have not started.
        let previous = unsafe { gdal_sys::GDALGetCacheMax64() };
        unsafe {
            gdal_sys::GDALSetCacheMax64(bytes);
        }
        Ok(Self {
            previous,
            _lock: lock,
        })
    }
}

impl Drop for GdalCacheGuard {
    fn drop(&mut self) {
        // SAFETY: same scalar API; all workers are joined before guard teardown.
        unsafe {
            gdal_sys::GDALSetCacheMax64(self.previous);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discovery::{BandMetadata, SourceFileInfo},
        geometry::{Footprint, PlanningFootprint},
    };

    fn config() -> LoadedConfig {
        LoadedConfig::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/fixture.toml"
        ))
        .unwrap()
    }

    fn scene(dtype: &str, bands: usize, block: (u32, u32)) -> SceneMetadata {
        let geotransform = [500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0];
        let footprint = Footprint::from_window(geotransform, 0, 0, 1024, 1024).unwrap();
        let planning_footprint = PlanningFootprint {
            vertices: footprint.corners.to_vec(),
            bbox: footprint.bbox,
        };
        let file = SourceFileInfo {
            path: "scene.tif".into(),
            size: 10,
            mtime_seconds: 0,
            mtime_nanos: 0,
        };
        SceneMetadata {
            scene_id: "scene".into(),
            scene_group_id: "group".into(),
            image: file.clone(),
            label: file,
            source_fingerprint: "fingerprint".into(),
            width: 1024,
            height: 1024,
            bands: vec![
                BandMetadata {
                    dtype: dtype.into(),
                    block_width: block.0,
                    block_height: block.1,
                    nodata: None
                };
                bands
            ],
            compression: None,
            block_organization: "tiled".into(),
            geotransform,
            crs_wkt: "CRS".into(),
            footprint,
            planning_footprint,
        }
    }

    fn plan(tasks: u64) -> PlanSummary {
        PlanSummary {
            schema_version: 1,
            algorithm_version: 1,
            config_hash: "config".into(),
            source_fingerprints: vec![],
            scan_candidates_sha256: "scan".into(),
            scan_units_sha256: "units".into(),
            plan_sha256: "plan".into(),
            rejections_sha256: "rejections".into(),
            assignments: vec![],
            task_count: tasks,
            rejected_count: 0,
            split_counts: [tasks, 0, 0],
        }
    }

    #[test]
    fn patch_bands_dtype_and_native_blocks_increase_admission_weight() {
        let mut config = config();
        let estimate = |config: &LoadedConfig, scene| {
            ExtractionBudget::new(config, &[scene], &plan(100))
                .unwrap()
                .weights["scene"]
        };
        let base = estimate(&config, scene("UInt8", 1, (16, 16)));
        assert!(estimate(&config, scene("UInt16", 1, (16, 16))) > base);
        assert!(estimate(&config, scene("UInt8", 3, (16, 16))) > base);
        assert!(estimate(&config, scene("UInt8", 1, (1024, 16))) > base);
        config.patch_width *= 2;
        assert!(estimate(&config, scene("UInt8", 1, (16, 16))) > base);
    }

    #[test]
    fn cache_writer_workers_catalogue_and_parquet_footers_are_reserved() {
        let mut config = config();
        let metadata_scene = scene("UInt16", 3, (16, 16));
        let base =
            ExtractionBudget::new(&config, std::slice::from_ref(&metadata_scene), &plan(100))
                .unwrap();
        assert_eq!(base.capacity + base.reserved, config.memory_budget_bytes);
        config.gdal_cache_bytes += MIB;
        let changed =
            ExtractionBudget::new(&config, std::slice::from_ref(&metadata_scene), &plan(100))
                .unwrap();
        assert_eq!(changed.reserved, base.reserved + MIB);
        config.workers += 1;
        let workers =
            ExtractionBudget::new(&config, std::slice::from_ref(&metadata_scene), &plan(100))
                .unwrap();
        assert_eq!(workers.reserved, changed.reserved + 2 * MIB);
        let footer = ExtractionBudget::new(&config, &[metadata_scene], &plan(100_000)).unwrap();
        assert!(footer.reserved > workers.reserved);
        config.memory_budget_bytes = 32 * MIB;
        assert!(ExtractionBudget::new(&config, &[scene("UInt8", 1, (16, 16))], &plan(1)).is_err());
    }

    #[test]
    fn malformed_block_sizes_and_metadata_counts_fail_without_overflow() {
        assert!(
            ExtractionBudget::new(
                &config(),
                &[scene("UInt64", 3, (u32::MAX, u32::MAX))],
                &plan(1)
            )
            .is_err()
        );
        assert!(
            ExtractionBudget::new(&config(), &[scene("CFloat32", 1, (16, 16))], &plan(1)).is_err()
        );
        assert!(
            ExtractionBudget::new(&config(), &[scene("UInt8", 1, (16, 16))], &plan(u64::MAX))
                .is_err()
        );
    }

    #[test]
    fn global_gdal_cache_cap_is_applied_and_restored_on_error() {
        // SAFETY: scalar cache API with no pointers, used under our guard.
        let original = unsafe { gdal_sys::GDALGetCacheMax64() };
        let result = (|| -> Result<(), String> {
            let guard = GdalCacheGuard::set(2 * MIB)?;
            assert_eq!(guard.previous, original);
            assert_eq!(unsafe { gdal_sys::GDALGetCacheMax64() }, (2 * MIB) as i64);
            Err("injected extraction error".into())
        })();
        assert!(result.is_err());
        assert_eq!(unsafe { gdal_sys::GDALGetCacheMax64() }, original);
    }
}
