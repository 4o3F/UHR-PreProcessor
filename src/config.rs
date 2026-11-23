//! Typed configuration. Execution settings do not affect dataset content identity.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt, fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    input: Input,
    classes: Classes,
    patch: Patch,
    spatial: Spatial,
    split: Split,
    image_filter: ImageFilter,
    #[serde(default)]
    augmentation: Augmentation,
    output: Output,
    #[serde(default)]
    work: Work,
    #[serde(default)]
    performance: Performance,
    #[serde(default)]
    execution: Execution,
    #[serde(default)]
    training_statistics: TrainingStatistics,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrainingStatistics {
    /// Explicit assertion that all scenes share this ordered channel layout.
    pub(crate) band_names: Option<Vec<String>>,
}

impl TrainingStatistics {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if let Some(names) = &self.band_names {
            let mut unique = BTreeSet::new();
            if names.is_empty()
                || names.iter().any(|name| {
                    name.trim().is_empty() || name != name.trim() || !unique.insert(name)
                })
            {
                return Err("training_statistics.band_names must be nonempty, unique, unpadded channel names".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Execution {
    #[serde(default = "default_retries")]
    max_retries: u32,
    #[serde(default = "default_retry_delay")]
    retry_delay_ms: u64,
}
fn default_retries() -> u32 {
    2
}
fn default_retry_delay() -> u64 {
    25
}
impl Default for Execution {
    fn default() -> Self {
        Self {
            max_retries: default_retries(),
            retry_delay_ms: default_retry_delay(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    images_dir: PathBuf,
    labels_dir: PathBuf,
    #[serde(default)]
    fingerprint_mode: FingerprintMode,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FingerprintMode {
    #[default]
    Metadata,
    Checksum,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Classes {
    mapping: Vec<Class>,
    valid_classes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Class {
    pub id: u16,
    pub name: String,
    /// Canonical metadata/display color; also accepted in input labels.
    pub rgb: [u8; 3],
    /// Additional exact input colors mapped to this class, sorted during loading.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rgb_aliases: Vec<[u8; 3]>,
}

impl Class {
    pub fn input_colors(&self) -> impl Iterator<Item = [u8; 3]> + '_ {
        std::iter::once(self.rgb).chain(self.rgb_aliases.iter().copied())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    #[serde(default = "default_patch")]
    width: u32,
    #[serde(default = "default_patch")]
    height: u32,
    #[serde(default = "default_patch")]
    stride_x: u32,
    #[serde(default = "default_patch")]
    stride_y: u32,
    #[serde(default)]
    edge_policy: EdgePolicy,
    min_valid_ratio: f64,
}

fn default_patch() -> u32 {
    512
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EdgePolicy {
    #[default]
    DiscardPartial,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spatial {
    #[serde(default)]
    mode: SpatialMode,
    #[serde(default = "default_unit")]
    unit_width: u32,
    #[serde(default = "default_unit")]
    unit_height: u32,
    /// Required when inputs are geographic or use different CRSs.
    planning_crs: Option<String>,
    /// Planning-CRS block width; required by and only valid in `geographic_block` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block_width_m: Option<f64>,
    /// Planning-CRS block height; required by and only valid in `geographic_block` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block_height_m: Option<f64>,
}

fn default_unit() -> u32 {
    4096
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SpatialMode {
    #[default]
    SpatialUnit,
    GeographicBlock,
}

/// How spatial units are grouped into indivisible split-assignment atoms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpatialAssignment {
    /// One atom per spatial unit, except overlapping scene groups form one atom.
    SpatialUnit,
    /// One atom per origin-anchored planning-CRS block, across all scenes.
    GeographicBlock { width_m: f64, height_m: f64 },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Split {
    #[serde(default = "default_train")]
    train_ratio: f64,
    #[serde(default = "default_val_test")]
    val_ratio: f64,
    #[serde(default = "default_val_test")]
    test_ratio: f64,
    #[serde(default)]
    seed: u64,
    guard_distance: Distance,
}

fn default_train() -> f64 {
    0.8
}

fn default_val_test() -> f64 {
    0.1
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Distance {
    value: f64,
    unit: DistanceUnit,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum DistanceUnit {
    Meters,
    Pixels,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImageFilter {
    max_nodata_ratio: f64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Augmentation {
    #[serde(default)]
    mode: AugmentationMode,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AugmentationMode {
    #[default]
    None,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    root: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Work {
    #[serde(default = "default_work_root")]
    root: PathBuf,
}

impl Default for Work {
    fn default() -> Self {
        Self {
            root: default_work_root(),
        }
    }
}

fn default_work_root() -> PathBuf {
    PathBuf::from(".work")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Performance {
    #[serde(default = "default_workers")]
    workers: usize,
    #[serde(default = "default_memory_budget")]
    memory_budget: usize,
    #[serde(default = "default_gdal_cache")]
    gdal_cache_mb: usize,
    #[serde(default = "default_manifest_buffer")]
    manifest_buffer_mb: usize,
    #[serde(default = "default_queue_capacity")]
    queue_capacity: usize,
}

fn default_memory_budget() -> usize {
    1024
}
fn default_gdal_cache() -> usize {
    64
}
fn default_manifest_buffer() -> usize {
    16
}
fn default_queue_capacity() -> usize {
    2
}

fn default_workers() -> usize {
    1
}

impl Default for Performance {
    fn default() -> Self {
        Self {
            workers: default_workers(),
            memory_budget: default_memory_budget(),
            gdal_cache_mb: default_gdal_cache(),
            manifest_buffer_mb: default_manifest_buffer(),
            queue_capacity: default_queue_capacity(),
        }
    }
}

#[derive(Debug)]
pub struct LoadedConfig {
    pub training_band_names: Option<Vec<String>>,
    pub fingerprint_mode: FingerprintMode,
    pub max_retries: u32,
    pub retry_delay_ms: u64,
    pub workers: usize,
    pub memory_budget_bytes: usize,
    pub gdal_cache_bytes: usize,
    pub manifest_buffer_bytes: usize,
    pub queue_capacity: usize,
    pub images_dir: PathBuf,
    pub labels_dir: PathBuf,
    pub output_root: PathBuf,
    pub work_root: PathBuf,
    pub planning_crs: Option<String>,
    pub patch_width: u32,
    pub patch_height: u32,
    pub stride_x: u32,
    pub stride_y: u32,
    pub spatial_unit_width: u32,
    pub spatial_unit_height: u32,
    pub spatial_assignment: SpatialAssignment,
    pub min_valid_ratio: f64,
    pub max_nodata_ratio: f64,
    pub split_ratios: [f64; 3],
    pub seed: u64,
    pub guard_value: f64,
    pub guard_unit: GuardUnit,
    pub classes: Vec<Class>,
    pub valid_class_ids: Vec<u16>,
    pub config_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardUnit {
    Meters,
    Pixels,
}

#[derive(Debug)]
pub enum ConfigError {
    Io(String),
    Parse(String),
    Validation(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "config I/O: {message}"),
            Self::Parse(message) => write!(formatter, "config syntax: {message}"),
            Self::Validation(message) => write!(formatter, "config validation: {message}"),
        }
    }
}

impl Error for ConfigError {}

#[derive(Serialize)]
struct ContentPolicy<'a> {
    version: u8,
    classes: &'a [Class],
    valid_class_ids: &'a [u16],
    patch: &'a Patch,
    spatial: &'a Spatial,
    split: &'a Split,
    image_filter: &'a ImageFilter,
    augmentation: &'a Augmentation,
    #[serde(skip_serializing_if = "Option::is_none")]
    training_statistics: Option<&'a TrainingStatistics>,
}

impl LoadedConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let config_path = fs::canonicalize(path.as_ref())
            .map_err(|e| ConfigError::Io(format!("{}: {e}", path.as_ref().display())))?;
        let base = config_path
            .parent()
            .ok_or_else(|| ConfigError::Validation("config has no parent directory".into()))?;
        let source = fs::read_to_string(&config_path)
            .map_err(|e| ConfigError::Io(format!("{}: {e}", config_path.display())))?;
        let raw: RawConfig = toml::from_str(&source)
            .map_err(|e| ConfigError::Parse(format!("{}: {e}", config_path.display())))?;
        Self::from_raw(raw, base).map_err(ConfigError::Validation)
    }

    fn from_raw(mut raw: RawConfig, base: &Path) -> Result<Self, String> {
        raw.training_statistics.validate()?;
        if !(1..=256).contains(&raw.performance.workers) {
            return Err("performance.workers must be in [1, 256]".into());
        }
        if !(1..=64).contains(&raw.performance.queue_capacity) {
            return Err("performance.queue_capacity must be in [1, 64]".into());
        }
        let mib = |name: &str, value: usize| {
            value
                .checked_mul(1024 * 1024)
                .filter(|bytes| *bytes > 0 && *bytes <= i64::MAX as usize)
                .ok_or_else(|| {
                    format!("performance.{name} must be positive MiB without byte overflow")
                })
        };
        let memory_budget_bytes = mib("memory_budget", raw.performance.memory_budget)?;
        let gdal_cache_bytes = mib("gdal_cache_mb", raw.performance.gdal_cache_mb)?;
        let manifest_buffer_bytes = mib("manifest_buffer_mb", raw.performance.manifest_buffer_mb)?;
        if gdal_cache_bytes
            .checked_add(manifest_buffer_bytes)
            .is_none_or(|fixed| fixed >= memory_budget_bytes)
        {
            return Err(
                "performance.memory_budget must exceed GDAL cache and Manifest buffer reservations"
                    .into(),
            );
        }
        if raw.classes.mapping.is_empty() {
            return Err("classes.mapping must not be empty".into());
        }
        raw.classes.mapping.sort_by_key(|class| class.id);
        for class in &mut raw.classes.mapping {
            class.rgb_aliases.sort_unstable();
        }
        let mut names = BTreeMap::new();
        let mut colors = BTreeSet::new();
        for (expected, class) in raw.classes.mapping.iter().enumerate() {
            if usize::from(class.id) != expected {
                return Err("class IDs must be continuous starting at 0".into());
            }
            if class.name.trim().is_empty() || class.name != class.name.trim() {
                return Err(format!("class {} has an empty or padded name", class.id));
            }
            if names.insert(class.name.as_str(), class.id).is_some() {
                return Err(format!("duplicate class name: {}", class.name));
            }
            for rgb in class.input_colors() {
                if !colors.insert(rgb) {
                    return Err(format!("duplicate RGB color: {rgb:?}"));
                }
            }
        }
        if raw.classes.valid_classes.is_empty() {
            return Err("classes.valid_classes must not be empty".into());
        }
        let mut valid_ids = BTreeSet::new();
        for name in &raw.classes.valid_classes {
            let id = names
                .get(name.as_str())
                .ok_or_else(|| format!("unknown valid class: {name}"))?;
            if !valid_ids.insert(*id) {
                return Err(format!("duplicate valid class: {name}"));
            }
        }
        let valid_class_ids: Vec<u16> = valid_ids.into_iter().collect();

        for (name, value) in [
            ("patch.width", raw.patch.width),
            ("patch.height", raw.patch.height),
            ("patch.stride_x", raw.patch.stride_x),
            ("patch.stride_y", raw.patch.stride_y),
            ("spatial.unit_width", raw.spatial.unit_width),
            ("spatial.unit_height", raw.spatial.unit_height),
        ] {
            if value == 0 {
                return Err(format!("{name} must be positive"));
            }
        }
        raw.patch
            .width
            .checked_mul(raw.patch.height)
            .ok_or("patch area overflows u32")?;
        raw.spatial
            .unit_width
            .checked_mul(raw.spatial.unit_height)
            .ok_or("spatial unit area overflows u32")?;
        if raw.patch.stride_x != raw.patch.width || raw.patch.stride_y != raw.patch.height {
            return Err("Phase 1 supports only non-overlapping patch grid".into());
        }
        if !raw.spatial.unit_width.is_multiple_of(raw.patch.width)
            || !raw.spatial.unit_height.is_multiple_of(raw.patch.height)
        {
            return Err("spatial unit dimensions must be multiples of patch dimensions".into());
        }
        ratio("patch.min_valid_ratio", raw.patch.min_valid_ratio, false)?;
        if raw.execution.max_retries > 8 || raw.execution.retry_delay_ms > 60_000 {
            return Err("execution requires max_retries <= 8 and retry_delay_ms <= 60000".into());
        }
        ratio(
            "image_filter.max_nodata_ratio",
            raw.image_filter.max_nodata_ratio,
            false,
        )?;
        for (name, value) in [
            ("split.train_ratio", raw.split.train_ratio),
            ("split.val_ratio", raw.split.val_ratio),
            ("split.test_ratio", raw.split.test_ratio),
        ] {
            ratio(name, value, true)?;
        }
        if (raw.split.train_ratio + raw.split.val_ratio + raw.split.test_ratio - 1.0).abs() > 1e-9 {
            return Err("split ratios must sum to 1".into());
        }
        if !raw.split.guard_distance.value.is_finite() || raw.split.guard_distance.value < 0.0 {
            return Err("split.guard_distance.value must be finite and nonnegative".into());
        }
        if raw
            .spatial
            .planning_crs
            .as_ref()
            .is_some_and(|crs| crs.trim().is_empty())
        {
            return Err("spatial.planning_crs must not be empty".into());
        }
        let spatial_assignment = match (
            &raw.spatial.mode,
            raw.spatial.block_width_m,
            raw.spatial.block_height_m,
        ) {
            (SpatialMode::SpatialUnit, None, None) => SpatialAssignment::SpatialUnit,
            (SpatialMode::SpatialUnit, _, _) => {
                return Err(
                    "spatial.block_width_m/block_height_m require spatial.mode = \"geographic_block\""
                        .into(),
                );
            }
            (SpatialMode::GeographicBlock, Some(width_m), Some(height_m)) => {
                for (name, value) in [
                    ("spatial.block_width_m", width_m),
                    ("spatial.block_height_m", height_m),
                ] {
                    if !value.is_finite() || value <= 0.0 {
                        return Err(format!("{name} must be finite and positive"));
                    }
                }
                SpatialAssignment::GeographicBlock { width_m, height_m }
            }
            (SpatialMode::GeographicBlock, _, _) => {
                return Err(
                    "spatial.mode = \"geographic_block\" requires spatial.block_width_m and spatial.block_height_m"
                        .into(),
                );
            }
        };
        // IEEE negative zero has the same policy meaning as positive zero.
        normalize_zero(&mut raw.patch.min_valid_ratio);
        normalize_zero(&mut raw.image_filter.max_nodata_ratio);
        normalize_zero(&mut raw.split.train_ratio);
        normalize_zero(&mut raw.split.val_ratio);
        normalize_zero(&mut raw.split.test_ratio);
        normalize_zero(&mut raw.split.guard_distance.value);

        let images_dir = resolve_path(base, &raw.input.images_dir)?;
        let labels_dir = resolve_path(base, &raw.input.labels_dir)?;
        let output_root = resolve_path(base, &raw.output.root)?;
        let work_root = resolve_path(base, &raw.work.root)?;
        for (name, path) in [("images_dir", &images_dir), ("labels_dir", &labels_dir)] {
            if !path.is_dir() {
                return Err(format!(
                    "{name} must be an existing directory: {}",
                    path.display()
                ));
            }
        }
        let paths = [
            ("images_dir", &images_dir),
            ("labels_dir", &labels_dir),
            ("output.root", &output_root),
            ("work.root", &work_root),
        ];
        for i in 0..paths.len() {
            for j in (i + 1)..paths.len() {
                if paths[i].1.starts_with(paths[j].1) || paths[j].1.starts_with(paths[i].1) {
                    return Err(format!("{} and {} overlap", paths[i].0, paths[j].0));
                }
            }
        }

        let policy = ContentPolicy {
            version: 1,
            classes: &raw.classes.mapping,
            valid_class_ids: &valid_class_ids,
            patch: &raw.patch,
            spatial: &raw.spatial,
            split: &raw.split,
            image_filter: &raw.image_filter,
            augmentation: &raw.augmentation,
            training_statistics: raw
                .training_statistics
                .band_names
                .as_ref()
                .map(|_| &raw.training_statistics),
        };
        let bytes = serde_json::to_vec(&policy).map_err(|e| format!("serialize policy: {e}"))?;
        let config_hash = format!("{:x}", Sha256::digest(bytes));
        Ok(Self {
            training_band_names: raw.training_statistics.band_names,
            fingerprint_mode: raw.input.fingerprint_mode,
            workers: raw.performance.workers,
            memory_budget_bytes,
            gdal_cache_bytes,
            manifest_buffer_bytes,
            queue_capacity: raw.performance.queue_capacity,
            images_dir,
            labels_dir,
            output_root,
            work_root,
            max_retries: raw.execution.max_retries,
            retry_delay_ms: raw.execution.retry_delay_ms,
            planning_crs: raw.spatial.planning_crs,
            patch_width: raw.patch.width,
            patch_height: raw.patch.height,
            stride_x: raw.patch.stride_x,
            stride_y: raw.patch.stride_y,
            spatial_unit_width: raw.spatial.unit_width,
            spatial_unit_height: raw.spatial.unit_height,
            spatial_assignment,
            min_valid_ratio: raw.patch.min_valid_ratio,
            max_nodata_ratio: raw.image_filter.max_nodata_ratio,
            split_ratios: [
                raw.split.train_ratio,
                raw.split.val_ratio,
                raw.split.test_ratio,
            ],
            seed: raw.split.seed,
            guard_value: raw.split.guard_distance.value,
            guard_unit: match raw.split.guard_distance.unit {
                DistanceUnit::Meters => GuardUnit::Meters,
                DistanceUnit::Pixels => GuardUnit::Pixels,
            },
            classes: raw.classes.mapping,
            valid_class_ids,
            config_hash,
        })
    }

    pub fn source_fingerprint(&self, image: &Path, label: &Path) -> Result<String, String> {
        source_fingerprint_with_mode(image, label, self.fingerprint_mode)
    }
}

fn ratio(name: &str, value: f64, positive: bool) -> Result<(), String> {
    if !value.is_finite() || value > 1.0 || (positive && value <= 0.0) || (!positive && value < 0.0)
    {
        return Err(format!(
            "{name} must be finite and in {}",
            if positive { "(0, 1]" } else { "[0, 1]" }
        ));
    }
    Ok(())
}

fn normalize_zero(value: &mut f64) {
    if *value == 0.0 {
        *value = 0.0;
    }
}

pub(crate) fn resolve_path(base: &Path, input: &Path) -> Result<PathBuf, String> {
    let absolute = if input.is_absolute() {
        input.to_path_buf()
    } else {
        base.join(input)
    };
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .ok_or_else(|| format!("invalid path: {}", input.display()))?;
        suffix.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or_else(|| format!("invalid path: {}", input.display()))?;
    }
    let mut resolved =
        fs::canonicalize(ancestor).map_err(|e| format!("path {}: {e}", ancestor.display()))?;
    for part in suffix.iter().rev() {
        resolved.push(part);
    }
    let mut normalized = PathBuf::new();
    for component in resolved.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Fast change detector for one image/label pair. This is not a content checksum.
pub fn source_fingerprint(image: &Path, label: &Path) -> Result<String, String> {
    let mut digest = Sha256::new();
    digest.update(b"uhr-source-fingerprint-v2\0");
    for (role, path) in [
        (b"image\0".as_slice(), image),
        (b"label\0".as_slice(), label),
    ] {
        let canonical =
            fs::canonicalize(path).map_err(|e| format!("source {}: {e}", path.display()))?;
        let metadata =
            fs::metadata(&canonical).map_err(|e| format!("source {}: {e}", canonical.display()))?;
        if !metadata.is_file() {
            return Err(format!("source is not a file: {}", canonical.display()));
        }
        let modified = metadata
            .modified()
            .map_err(|e| format!("source mtime {}: {e}", canonical.display()))?
            .duration_since(UNIX_EPOCH)
            .map_err(|e| format!("source mtime {}: {e}", canonical.display()))?;
        let path_bytes = canonical
            .to_str()
            .ok_or_else(|| format!("source path is not UTF-8: {}", canonical.display()))?
            .as_bytes();
        digest.update(role);
        digest.update((path_bytes.len() as u64).to_le_bytes());
        digest.update(path_bytes);
        digest.update(metadata.len().to_le_bytes());
        digest.update(modified.as_secs().to_le_bytes());
        digest.update(modified.subsec_nanos().to_le_bytes());
    }
    // GDAL can store an explicit mask or auxiliary raster metadata beside a TIFF.
    // Their presence and stat data are part of the fast source identity as well.
    for suffix in [".msk", ".aux.xml"] {
        let sidecar = image.with_file_name(format!(
            "{}{}",
            image
                .file_name()
                .ok_or("image path has no file name")?
                .to_string_lossy(),
            suffix
        ));
        digest.update(suffix.as_bytes());
        if sidecar.exists() {
            let canonical = fs::canonicalize(&sidecar)
                .map_err(|e| format!("image sidecar {}: {e}", sidecar.display()))?;
            let metadata = fs::metadata(&canonical)
                .map_err(|e| format!("image sidecar {}: {e}", canonical.display()))?;
            if !metadata.is_file() {
                return Err(format!(
                    "image sidecar is not a file: {}",
                    canonical.display()
                ));
            }
            let modified = metadata
                .modified()
                .map_err(|e| format!("image sidecar mtime {}: {e}", canonical.display()))?
                .duration_since(UNIX_EPOCH)
                .map_err(|e| format!("image sidecar mtime {}: {e}", canonical.display()))?;
            digest.update(b"present\0");
            digest.update(canonical.to_string_lossy().as_bytes());
            digest.update(metadata.len().to_le_bytes());
            digest.update(modified.as_secs().to_le_bytes());
            digest.update(modified.subsec_nanos().to_le_bytes());
        } else {
            digest.update(b"absent\0");
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Strict provenance reads source bytes in a fixed buffer, not GDAL pixels.
/// Do not cache by stat data: same-size/same-mtime replacements must be detected.
pub fn source_fingerprint_with_mode(
    image: &Path,
    label: &Path,
    mode: FingerprintMode,
) -> Result<String, String> {
    let before = source_fingerprint(image, label)?;
    if mode == FingerprintMode::Metadata {
        return Ok(before);
    }
    let mut digest = Sha256::new();
    digest.update(b"uhr-source-checksum-v1\0");
    digest.update(before.as_bytes());
    let mut paths = vec![image.to_path_buf(), label.to_path_buf()];
    for suffix in [".msk", ".aux.xml"] {
        let path = image.with_file_name(format!(
            "{}{suffix}",
            image
                .file_name()
                .ok_or("image has no name")?
                .to_string_lossy()
        ));
        if path.exists() {
            paths.push(path);
        }
    }
    let mut buffer = [0u8; 65536];
    for path in paths {
        let mut file = fs::File::open(&path)
            .map_err(|e| format!("open checksum source {}: {e}", path.display()))?;
        let mut content = Sha256::new();
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|e| format!("read checksum source {}: {e}", path.display()))?;
            if count == 0 {
                break;
            }
            content.update(&buffer[..count]);
        }
        digest.update(content.finalize());
    }
    if source_fingerprint(image, label)? != before {
        return Err("source metadata changed while computing checksum".into());
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "uhr-config-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(path.join("images")).unwrap();
            fs::create_dir_all(path.join("labels")).unwrap();
            Self(path)
        }

        fn parse(&self, source: &str) -> Result<LoadedConfig, String> {
            let raw = toml::from_str(source).map_err(|e| format!("{e}"))?;
            LoadedConfig::from_raw(raw, &self.0)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn valid() -> String {
        r#"
[input]
images_dir = "images"
labels_dir = "labels"
[classes]
valid_classes = ["building"]
mapping = [
  { id = 0, name = "background", rgb = [0, 0, 0] },
  { id = 1, name = "building", rgb = [255, 0, 0] },
]
[patch]
min_valid_ratio = 0.25
[spatial]
[split]
guard_distance = { value = 512.0, unit = "pixels" }
[image_filter]
max_nodata_ratio = 0.1
[output]
root = "out"
"#
        .to_string()
    }

    #[test]
    fn checksum_mode_is_opt_in_and_detects_same_stat_replacements_in_all_sources() {
        let fixture = Fixture::new();
        let default = fixture.parse(&valid()).unwrap();
        let strict = fixture
            .parse(&valid().replace("[input]", "[input]\nfingerprint_mode=\"checksum\""))
            .unwrap();
        assert_eq!(default.fingerprint_mode, FingerprintMode::Metadata);
        assert_eq!(strict.config_hash, default.config_hash);
        assert!(
            fixture
                .parse(&valid().replace("[input]", "[input]\nfingerprint_mode=\"unknown\""))
                .is_err()
        );
        let image = fixture.0.join("images/image.tif");
        let label = fixture.0.join("labels/label.png");
        let mask = fixture.0.join("images/image.tif.msk");
        let aux = fixture.0.join("images/image.tif.aux.xml");
        for path in [&image, &label, &mask, &aux] {
            fs::write(path, b"original").unwrap();
        }
        for path in [&image, &label, &mask, &aux] {
            let metadata = fs::metadata(path).unwrap();
            let fast = default.source_fingerprint(&image, &label).unwrap();
            let before = strict.source_fingerprint(&image, &label).unwrap();
            assert_ne!(before, fast);
            fs::write(path, b"modified").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
                .unwrap();
            assert_eq!(default.source_fingerprint(&image, &label).unwrap(), fast);
            assert_ne!(strict.source_fingerprint(&image, &label).unwrap(), before);
        }
    }

    #[test]
    fn training_band_layout_is_explicit_validated_and_part_of_policy() {
        let fixture = Fixture::new();
        let original = fixture.parse(&valid()).unwrap();
        let empty = fixture
            .parse(&format!("{}\n[training_statistics]\n", valid()))
            .unwrap();
        assert_eq!(original.config_hash, empty.config_hash);
        assert!(original.training_band_names.is_none());
        let named = fixture
            .parse(&format!(
                "{}\n[training_statistics]\nband_names=[\"red\",\"nir\"]\n",
                valid()
            ))
            .unwrap();
        assert_ne!(original.config_hash, named.config_hash);
        assert_eq!(named.training_band_names.unwrap(), ["red", "nir"]);
        for names in ["[]", "[\"red\",\"red\"]", "[\"\"]", "[\" red\"]"] {
            assert!(
                fixture
                    .parse(&format!(
                        "{}\n[training_statistics]\nband_names={names}\n",
                        valid()
                    ))
                    .is_err()
            );
        }
    }

    #[test]
    fn defaults_and_hash_are_stable_for_equivalent_configs() {
        let fixture = Fixture::new();
        let first = fixture.parse(&valid()).unwrap();
        let equivalent = valid()
            .replace(
                "[spatial]\n",
                "[spatial]\nunit_width = 4096\nunit_height = 4096\n",
            )
            .replace(
                "[patch]\n",
                "[patch]\nwidth = 512\nheight = 512\nstride_x = 512\nstride_y = 512\n",
            );
        let second = fixture.parse(&equivalent).unwrap();
        assert_eq!(first.config_hash, second.config_hash);
        assert_eq!(first.valid_class_ids, vec![1]);
        assert_eq!(first.classes.len(), 2);
        assert!(first.work_root.ends_with(".work"));
        let changed = fixture.parse(&valid().replace("0.25", "0.26")).unwrap();
        assert_ne!(first.config_hash, changed.config_hash);
        for changed_text in [
            valid().replace("rgb = [255, 0, 0]", "rgb = [254, 0, 0]"),
            valid().replace("value = 512.0", "value = 513.0"),
            valid().replace("max_nodata_ratio = 0.1", "max_nodata_ratio = 0.2"),
            valid().replace("[spatial]\n", "[spatial]\nplanning_crs = \"EPSG:32633\"\n"),
        ] {
            assert_ne!(
                first.config_hash,
                fixture.parse(&changed_text).unwrap().config_hash
            );
        }
        let zero = fixture.parse(&valid().replace("0.25", "0.0")).unwrap();
        let negative_zero = fixture.parse(&valid().replace("0.25", "-0.0")).unwrap();
        assert_eq!(zero.config_hash, negative_zero.config_hash);
    }

    #[test]
    fn rgb_aliases_preserve_legacy_serialization_and_policy_hash() {
        let fixture = Fixture::new();
        let source = include_str!("../examples/fixture.toml");
        let original = fixture.parse(source).unwrap();
        // Captured from the unmodified policy at HEAD 4f083a8.
        assert_eq!(
            original.config_hash,
            "0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37"
        );
        let empty = fixture
            .parse(&source.replace("rgb = [255, 0, 0]", "rgb = [255, 0, 0], rgb_aliases = []"))
            .unwrap();
        assert_eq!(original.config_hash, empty.config_hash);
        assert!(
            original
                .classes
                .iter()
                .all(|class| class.rgb_aliases.is_empty())
        );
        assert_eq!(
            serde_json::to_value(&empty.classes).unwrap(),
            serde_json::json!([
                {"id":0,"name":"background","rgb":[0,0,0]},
                {"id":1,"name":"building","rgb":[255,0,0]}
            ])
        );
    }

    #[test]
    fn geographic_block_mode_is_opt_in_validated_and_preserves_legacy_hash() {
        let fixture = Fixture::new();
        let source = include_str!("../examples/fixture.toml");
        // Same pinned legacy hash as above, with and without an explicit default mode.
        const LEGACY: &str = "0ddd7021247c6f063462c26469d4b6fb7bcc8823bb6fca282a4e5feef65b8a37";
        let legacy = fixture.parse(source).unwrap();
        assert_eq!(legacy.config_hash, LEGACY);
        assert_eq!(legacy.spatial_assignment, SpatialAssignment::SpatialUnit);
        let implicit = source.replace("mode = \"spatial_unit\"\n", "");
        assert_ne!(implicit, source);
        assert_eq!(fixture.parse(&implicit).unwrap().config_hash, LEGACY);

        let block = |fields: &str| {
            valid().replace(
                "[spatial]\n",
                &format!("[spatial]\nmode = \"geographic_block\"\n{fields}\n"),
            )
        };
        let config = fixture
            .parse(&block("block_width_m = 5000.0\nblock_height_m = 2500"))
            .unwrap();
        assert_eq!(
            config.spatial_assignment,
            SpatialAssignment::GeographicBlock {
                width_m: 5000.0,
                height_m: 2500.0
            }
        );
        let baseline = fixture.parse(&valid()).unwrap();
        assert_ne!(config.config_hash, baseline.config_hash);
        assert_ne!(
            config.config_hash,
            fixture
                .parse(&block("block_width_m = 5000.0\nblock_height_m = 2600"))
                .unwrap()
                .config_hash
        );
        for fields in [
            "",
            "block_width_m = 5000.0",
            "block_height_m = 5000.0",
            "block_width_m = 0.0\nblock_height_m = 5000.0",
            "block_width_m = -1.0\nblock_height_m = 5000.0",
            "block_width_m = inf\nblock_height_m = 5000.0",
            "block_width_m = 5000.0\nblock_height_m = nan",
        ] {
            assert!(fixture.parse(&block(fields)).is_err(), "{fields}");
        }
        for fields in [
            "block_width_m = 5000.0",
            "block_width_m = 1.0\nblock_height_m = 1.0",
        ] {
            let legacy_mode = valid().replace("[spatial]\n", &format!("[spatial]\n{fields}\n"));
            assert!(
                fixture
                    .parse(&legacy_mode)
                    .unwrap_err()
                    .contains("geographic_block")
            );
        }
    }

    #[test]
    fn rgb_aliases_normalize_order_and_change_content_identity() {
        let fixture = Fixture::new();
        let original = fixture.parse(&valid()).unwrap();
        let source = valid().replace(
            "rgb = [255, 0, 0]",
            "rgb = [255, 0, 0], rgb_aliases = [[255, 255, 0], [0, 0, 255]]",
        );
        let aliases = fixture.parse(&source).unwrap();
        assert_ne!(original.config_hash, aliases.config_hash);
        assert_eq!(aliases.classes[1].rgb_aliases, [[0, 0, 255], [255, 255, 0]]);
        let reordered = fixture
            .parse(&source.replace(
                "[[255, 255, 0], [0, 0, 255]]",
                "[[0, 0, 255], [255, 255, 0]]",
            ))
            .unwrap();
        assert_eq!(aliases.config_hash, reordered.config_hash);
        assert_eq!(
            serde_json::to_vec(&aliases.classes).unwrap(),
            serde_json::to_vec(&reordered.classes).unwrap()
        );
        for edited in [
            source.replace("[255, 255, 0], ", ""),
            source.replace("[255, 255, 0]", "[255, 254, 0]"),
            source.replace("[255, 255, 0]", "[255, 255, 0], [0, 255, 0]"),
        ] {
            assert_ne!(
                aliases.config_hash,
                fixture.parse(&edited).unwrap().config_hash
            );
        }
        let moved = source.replace("[255, 255, 0], ", "").replace(
            "rgb = [0, 0, 0]",
            "rgb = [0, 0, 0], rgb_aliases = [[255, 255, 0]]",
        );
        assert_ne!(
            aliases.config_hash,
            fixture.parse(&moved).unwrap().config_hash
        );
    }

    #[test]
    fn rgb_aliases_reject_duplicates_conflicts_and_malformed_triples() {
        let fixture = Fixture::new();
        for aliases in [
            "[[255, 0, 0]]",              // Own primary.
            "[[0, 0, 0]]",                // Other primary.
            "[[0, 0, 255], [0, 0, 255]]", // Repeated alias.
        ] {
            let source = valid().replace(
                "rgb = [255, 0, 0]",
                &format!("rgb = [255, 0, 0], rgb_aliases = {aliases}"),
            );
            assert!(
                fixture
                    .parse(&source)
                    .unwrap_err()
                    .contains("duplicate RGB color")
            );
        }
        let cross_class = valid()
            .replace(
                "rgb = [0, 0, 0]",
                "rgb = [0, 0, 0], rgb_aliases = [[0, 0, 255]]",
            )
            .replace(
                "rgb = [255, 0, 0]",
                "rgb = [255, 0, 0], rgb_aliases = [[0, 0, 255]]",
            );
        assert!(
            fixture
                .parse(&cross_class)
                .unwrap_err()
                .contains("duplicate RGB color")
        );
        // Also reject a later primary that conflicts with an earlier alias.
        let later_primary = valid().replace(
            "rgb = [0, 0, 0]",
            "rgb = [0, 0, 0], rgb_aliases = [[255, 0, 0]]",
        );
        assert!(
            fixture
                .parse(&later_primary)
                .unwrap_err()
                .contains("duplicate RGB color")
        );
        for aliases in [
            "[[256, 0, 0]]",
            "[[-1, 0, 0]]",
            "[[0, 0]]",
            "[[0, 0, 0, 0]]",
        ] {
            assert!(
                fixture
                    .parse(&valid().replace(
                        "rgb = [255, 0, 0]",
                        &format!("rgb = [255, 0, 0], rgb_aliases = {aliases}")
                    ))
                    .is_err()
            );
        }
    }

    #[test]
    fn retry_policy_is_bounded_and_excluded_from_content_hash() {
        let fixture = Fixture::new();
        let original = fixture.parse(&valid()).unwrap();
        assert_eq!(original.max_retries, 2);
        for (retries, delay) in [(0, 0), (8, 60000)] {
            let config = fixture
                .parse(&format!(
                    "{}\n[execution]\nmax_retries={retries}\nretry_delay_ms={delay}\n",
                    valid()
                ))
                .unwrap();
            assert_eq!(config.config_hash, original.config_hash);
            assert_eq!(config.max_retries, retries);
        }
        for policy in ["max_retries=9", "retry_delay_ms=60001"] {
            assert!(
                fixture
                    .parse(&format!("{}\n[execution]\n{policy}\n", valid()))
                    .is_err()
            );
        }
    }

    #[test]
    fn worker_settings_are_validated_but_do_not_change_content_identity() {
        let fixture = Fixture::new();
        let baseline = fixture.parse(&valid()).unwrap();
        assert_eq!(baseline.workers, 1);
        for workers in [1, 2, 4, 256] {
            let parallel = fixture
                .parse(&format!(
                    "{}\n[performance]\nworkers = {workers}\n",
                    valid()
                ))
                .unwrap();
            assert_eq!(parallel.workers, workers);
            assert_eq!(baseline.config_hash, parallel.config_hash);
        }
        for settings in [
            "workers = 0",
            "workers = -1",
            "workers = 257",
            "workers = 1\nunknown = 1",
        ] {
            assert!(
                fixture
                    .parse(&format!("{}\n[performance]\n{settings}\n", valid()))
                    .is_err()
            );
        }
    }

    #[test]
    fn byte_budget_and_queue_settings_are_validated_and_excluded_from_hash() {
        let fixture = Fixture::new();
        let baseline = fixture.parse(&valid()).unwrap();
        assert_eq!(baseline.memory_budget_bytes, 1024 * 1024 * 1024);
        for settings in [
            "memory_budget = 128\ngdal_cache_mb = 8\nmanifest_buffer_mb = 4\nqueue_capacity = 1",
            "memory_budget = 2048\nqueue_capacity = 64",
        ] {
            let changed = fixture
                .parse(&format!("{}\n[performance]\n{settings}\n", valid()))
                .unwrap();
            assert_eq!(changed.config_hash, baseline.config_hash);
        }
        for settings in [
            "memory_budget = 0",
            "gdal_cache_mb = 0",
            "manifest_buffer_mb = 0",
            "queue_capacity = 0",
            "queue_capacity = 65",
            "memory_budget = 16",
            "memory_budget = 9223372036854775807",
            "memory_budget = -1",
        ] {
            assert!(
                fixture
                    .parse(&format!("{}\n[performance]\n{settings}\n", valid()))
                    .is_err()
            );
        }
    }

    #[test]
    fn rejects_missing_business_values_unknown_keys_and_invalid_mapping() {
        let fixture = Fixture::new();
        assert!(
            fixture
                .parse(&valid().replace("min_valid_ratio = 0.25", ""))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("max_nodata_ratio = 0.1", ""))
                .is_err()
        );
        assert!(
            fixture
                .parse(
                    &valid().replace("guard_distance = { value = 512.0, unit = \"pixels\" }", "")
                )
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("[patch]", "[patch]\nunknown = 1"))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("rgb = [255, 0, 0]", "rgb = [0, 0, 0]"))
                .is_err()
        );
        assert!(fixture.parse(&valid().replace("id = 1", "id = 2")).is_err());
        assert!(
            fixture
                .parse(&valid().replace("[\"building\"]", "[\"missing\"]"))
                .is_err()
        );
    }

    #[test]
    fn rejects_bad_ratios_grid_modes_and_overlapping_paths() {
        let fixture = Fixture::new();
        assert!(fixture.parse(&valid().replace("0.25", "1.1")).is_err());
        assert!(
            fixture
                .parse(&valid().replace("[split]\n", "[split]\nval_ratio = 0.2\n"))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("[spatial]\n", "[spatial]\nmode = \"scene\"\n"))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("[patch]\n", "[patch]\nstride_x = 256\n"))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("root = \"out\"", "root = \"images/out\""))
                .is_err()
        );
        assert!(
            fixture
                .parse(&valid().replace("root = \"out\"", "root = \"out/../images\""))
                .is_err()
        );
    }

    #[test]
    fn fingerprints_both_sources_and_rejects_missing_source() {
        let fixture = Fixture::new();
        let image = fixture.0.join("images/a.tif");
        let label = fixture.0.join("labels/a.png");
        fs::write(&image, b"image").unwrap();
        fs::write(&label, b"label").unwrap();
        let before = source_fingerprint(&image, &label).unwrap();
        fs::write(&label, b"label changed").unwrap();
        assert_ne!(before, source_fingerprint(&image, &label).unwrap());
        let after_label = source_fingerprint(&image, &label).unwrap();
        fs::write(&image, b"image changed").unwrap();
        assert_ne!(after_label, source_fingerprint(&image, &label).unwrap());
        let before_mask = source_fingerprint(&image, &label).unwrap();
        fs::write(fixture.0.join("images/a.tif.msk"), b"mask").unwrap();
        assert_ne!(before_mask, source_fingerprint(&image, &label).unwrap());
        assert!(source_fingerprint(&image, &fixture.0.join("missing.png")).is_err());
    }
}
