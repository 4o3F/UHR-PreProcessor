//! Image-only policy and metadata catalogue. External label files are never opened.

use crate::{
    config::{FingerprintMode, TrainingStatistics, resolve_path},
    gsd::GsdCalculator,
};
use gdal::{Dataset, Metadata};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

type Result<T> = std::result::Result<T, String>;
const MIB: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    input: Input,
    patch: Patch,
    image_filter: Filter,
    output: Directory,
    work: Directory,
    #[serde(default)]
    performance: Performance,
    #[serde(default)]
    training_statistics: TrainingStatistics,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    images_dir: PathBuf,
    #[serde(default)]
    fingerprint_mode: FingerprintMode,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Patch {
    pub width: u32,
    pub height: u32,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    max_nodata_ratio: f64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    root: PathBuf,
}
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Performance {
    workers: usize,
    memory_budget: usize,
    gdal_cache_mb: usize,
}
impl Default for Performance {
    fn default() -> Self {
        Self {
            workers: 1,
            memory_budget: 1024,
            gdal_cache_mb: 64,
        }
    }
}

#[derive(Debug)]
pub(super) struct Config {
    pub input: PathBuf,
    pub output: PathBuf,
    pub work: PathBuf,
    pub patch: Patch,
    pub max_nodata_ratio: f64,
    pub hash: String,
    pub cache_bytes: usize,
    pub memory_bytes: usize,
    pub fingerprint_mode: FingerprintMode,
    pub training_band_names: Option<Vec<String>>,
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("read pretraining configuration: {e}"))?;
        let raw: Raw =
            toml::from_str(&text).map_err(|e| format!("pretraining configuration: {e}"))?;
        raw.training_statistics.validate()?;
        let base = path.parent().unwrap_or(Path::new("."));
        if raw.patch.width == 0
            || raw.patch.height == 0
            || raw.patch.width > 8192
            || raw.patch.height > 8192
        {
            return Err("pretraining patch dimensions must be 1..8192".into());
        }
        if !raw.image_filter.max_nodata_ratio.is_finite()
            || !(0.0..=1.0).contains(&raw.image_filter.max_nodata_ratio)
        {
            return Err("pretraining max_nodata_ratio must be in [0,1]".into());
        }
        if raw.performance.workers != 1 {
            return Err("image-only pretraining currently requires workers=1".into());
        }
        let input = resolve_path(base, &raw.input.images_dir)?;
        let output = resolve_path(base, &raw.output.root)?;
        let work = resolve_path(base, &raw.work.root)?;
        if !input.is_dir() {
            return Err("pretraining images_dir is not a directory".into());
        }
        for (a, b) in [(&input, &output), (&input, &work), (&output, &work)] {
            if a.starts_with(b) || b.starts_with(a) {
                return Err("pretraining input/output/work paths overlap".into());
            }
        }
        let bytes = |mb: usize| {
            mb.checked_mul(MIB)
                .ok_or("pretraining memory arithmetic overflow".to_owned())
        };
        let cache_bytes = bytes(raw.performance.gdal_cache_mb)?;
        let memory_bytes = bytes(raw.performance.memory_budget)?;
        if memory_bytes < 256 * MIB || cache_bytes >= memory_bytes {
            return Err("invalid pretraining memory/cache budget".into());
        }
        let policy = serde_json::to_vec(&(
            "pretrain-v1",
            &raw.patch,
            &raw.image_filter,
            raw.input.fingerprint_mode,
        ))
        .map_err(|e| e.to_string())?;
        let mut digest = Sha256::new();
        digest.update(policy);
        if raw.training_statistics.band_names.is_some() {
            digest.update(serde_json::to_vec(&raw.training_statistics).map_err(|e| e.to_string())?);
        }
        Ok(Self {
            input,
            output,
            work,
            patch: raw.patch,
            max_nodata_ratio: raw.image_filter.max_nodata_ratio,
            hash: format!("{:x}", digest.finalize()),
            cache_bytes,
            memory_bytes,
            fingerprint_mode: raw.input.fingerprint_mode,
            training_band_names: raw.training_statistics.band_names,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Scene {
    pub id: String,
    pub path: PathBuf,
    pub fingerprint: String,
    pub width: u32,
    pub height: u32,
    pub band_count: usize,
    pub dtype: String,
    pub band_metadata_json: String,
    pub geotransform: [f64; 6],
    pub crs: String,
    pub block_bytes: usize,
    pub sample_bytes: usize,
}

pub(super) fn fingerprint(path: &Path, mode: FingerprintMode) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(b"uhr-pretrain-image-v1\0");
    let mut buffer = [0u8; 65536];
    for path in [
        path.to_path_buf(),
        PathBuf::from(format!("{}.msk", path.display())),
        PathBuf::from(format!("{}.aux.xml", path.display())),
    ] {
        digest.update(path.to_string_lossy().as_bytes());
        if !path.exists() {
            digest.update(b"absent");
            continue;
        }
        let path = path
            .canonicalize()
            .map_err(|e| format!("source path: {e}"))?;
        let stat = path
            .metadata()
            .map_err(|e| format!("source metadata: {e}"))?;
        if !stat.is_file() {
            return Err("pretraining source or sidecar is not a regular file".into());
        }
        let time = stat
            .modified()
            .map_err(|e| e.to_string())?
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?;
        digest.update(path.to_string_lossy().as_bytes());
        digest.update(stat.len().to_le_bytes());
        digest.update(time.as_secs().to_le_bytes());
        digest.update(time.subsec_nanos().to_le_bytes());
        if mode == FingerprintMode::Checksum {
            let mut file = fs::File::open(&path).map_err(|e| e.to_string())?;
            loop {
                let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) fn discover(config: &Config) -> Result<Vec<Scene>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(&config.input).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("non-UTF8 input name")?;
        if !["tif", "tiff"].iter().any(|e| ext.eq_ignore_ascii_case(e))
            || stem.to_ascii_lowercase().ends_with("_mask")
        {
            continue;
        }
        if !path.is_file() {
            return Err("TIFF input is not a regular file".into());
        }
        paths.push((
            stem.to_owned(),
            path.canonicalize().map_err(|e| e.to_string())?,
        ));
    }
    paths.sort();
    if paths.is_empty() || paths.len() > 10_000 {
        return Err("pretraining requires 1..10000 source images".into());
    }
    if paths.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("duplicate pretraining scene ID".into());
    }
    let mut scenes = Vec::new();
    let mut candidates = 0u64;
    for (id, path) in paths {
        let scene = crate::logging::context(
            tracing::error_span!("scene",scene_id=%id),
            "PRETRAIN_DISCOVERY_FAILED",
            || {
                let before = fingerprint(&path, config.fingerprint_mode)?;
                let image =
                    Dataset::open(&path).map_err(|e| format!("open image metadata: {e}"))?;
                let (width, height) = image.raster_size();
                let width = u32::try_from(width).map_err(|e| e.to_string())?;
                let height = u32::try_from(height).map_err(|e| e.to_string())?;
                let gt = image
                    .geo_transform()
                    .map_err(|e| format!("source transform: {e}"))?;
                crate::geometry::Footprint::from_window(gt, 0, 0, width, height)?;
                let crs = image
                    .spatial_ref()
                    .map_err(|e| format!("source CRS: {e}"))?;
                let _calculator = GsdCalculator::new(&crs)?;
                let count = image.raster_count();
                if config
                    .training_band_names
                    .as_ref()
                    .is_some_and(|names| names.len() != count)
                {
                    return Err(
                        "training_statistics.band_names does not match source band count".into(),
                    );
                }
                if count == 0 || count > 256 {
                    return Err("unsupported pretraining band count".into());
                }
                let mut bands = Vec::new();
                let mut block_bytes = 0usize;
                let mut sample_bytes = 0;
                let dtype = image.rasterband(1).map_err(|e| e.to_string())?.band_type();
                use gdal::raster::GdalDataType;
                match dtype {
                    GdalDataType::UInt8
                    | GdalDataType::UInt16
                    | GdalDataType::Int16
                    | GdalDataType::UInt32
                    | GdalDataType::Int32
                    | GdalDataType::Float32
                    | GdalDataType::Float64 => {}
                    #[cfg(gdal_has_int8)]
                    GdalDataType::Int8 => {}
                    #[cfg(gdal_has_int64)]
                    GdalDataType::Int64 | GdalDataType::UInt64 => {}
                    _ => return Err("unsupported pretraining image dtype".into()),
                }
                for index in 1..=count {
                    let b = image.rasterband(index).map_err(|e| e.to_string())?;
                    if b.band_type() != dtype {
                        return Err("mixed band dtypes are unsupported".into());
                    }
                    let (bx, by) = b.block_size();
                    sample_bytes = dtype.bytes() as usize;
                    block_bytes = block_bytes.max(
                        bx.checked_mul(by)
                            .and_then(|v| v.checked_mul(sample_bytes))
                            .ok_or("source block size overflow")?,
                    );
                    let nodata = match dtype {
                        #[cfg(gdal_has_int64)]
                        gdal::raster::GdalDataType::UInt64 => {
                            b.no_data_value_u64().map(|v| v.to_string())
                        }
                        #[cfg(gdal_has_int64)]
                        gdal::raster::GdalDataType::Int64 => {
                            b.no_data_value_i64().map(|v| v.to_string())
                        }
                        _ => b.no_data_value().map(|v| v.to_string()),
                    };
                    bands.push(serde_json::json!({"index":index,"dtype":dtype.name(),"nodata":nodata,
                    "description":b.description().map_err(|e|e.to_string())?,"color_interpretation":format!("{:?}",b.color_interpretation()),
                    "scale":b.scale().map(|v|v.to_string()),"offset":b.offset().map(|v|v.to_string())}));
                }
                let scene = Scene {
                    id: id.clone(),
                    path: path.clone(),
                    fingerprint: before.clone(),
                    width,
                    height,
                    band_count: count,
                    dtype: dtype.name(),
                    band_metadata_json: serde_json::to_string(&bands).map_err(|e| e.to_string())?,
                    geotransform: gt,
                    crs: crs.to_wkt().map_err(|e| e.to_string())?,
                    block_bytes,
                    sample_bytes,
                };
                if scene.crs.len()
                    + scene.band_metadata_json.len()
                    + scene.id.len()
                    + scene.path.as_os_str().len()
                    > 16 * 1024
                {
                    return Err("source metadata exceeds pretraining record limit".into());
                }
                if fingerprint(&path, config.fingerprint_mode)? != before {
                    return Err("source changed during discovery".into());
                }
                Ok(scene)
            },
        )?;
        candidates += u64::from(scene.width / config.patch.width)
            * u64::from(scene.height / config.patch.height);
        scenes.push(scene);
    }
    if candidates == 0 || candidates > 250_000 {
        return Err("pretraining requires 1..250000 complete candidate windows".into());
    }
    let catalogue_bytes = serde_json::to_vec(&scenes)
        .map_err(|e| e.to_string())?
        .len();
    let max_block = scenes.iter().map(|s| s.block_bytes).max().unwrap_or(0);
    let max_sample = scenes.iter().map(|s| s.sample_bytes).max().unwrap_or(0);
    let pixels = config.patch.width as usize * config.patch.height as usize;
    let estimate = config
        .cache_bytes
        .checked_add(128 * MIB)
        .and_then(|v| v.checked_add(catalogue_bytes.checked_mul(8)?))
        .and_then(|v| v.checked_add(max_block.checked_mul(4)?))
        .and_then(|v| v.checked_add(pixels.checked_mul(48 + 4 * max_sample)?))
        .ok_or("pretraining memory estimate overflow")?;
    if estimate > config.memory_bytes {
        return Err(format!(
            "pretraining admission estimate {estimate} exceeds memory budget {}",
            config.memory_bytes
        ));
    }
    tracing::info!(
        scenes = scenes.len(),
        candidates,
        estimated_bytes = estimate,
        "pretraining metadata and memory admission checked"
    );
    Ok(scenes)
}
