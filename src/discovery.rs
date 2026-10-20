//! Stable image/label pairing. Raster metadata inspection follows once GDAL is available.

use std::{
    collections::BTreeMap,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
};

use png::{BitDepth, ColorType, Decoder};
use serde::{Deserialize, Serialize};

use gdal::{
    Dataset, Metadata,
    spatial_ref::{AxisMappingStrategy, SpatialRef},
};

use crate::{
    config::LoadedConfig,
    geometry::{Footprint, PlanningFootprint, to_planning_footprint},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenePaths {
    pub scene_id: String,
    pub image_path: PathBuf,
    pub label_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngMetadata {
    pub width: u32,
    pub height: u32,
    pub interlaced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceFileInfo {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_seconds: u64,
    pub mtime_nanos: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BandMetadata {
    pub dtype: String,
    pub block_width: u32,
    pub block_height: u32,
    /// String preserves NaN and avoids turning it into JSON null.
    pub nodata: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneMetadata {
    pub scene_id: String,
    pub scene_group_id: String,
    pub image: SourceFileInfo,
    pub label: SourceFileInfo,
    pub source_fingerprint: String,
    pub width: u32,
    pub height: u32,
    pub bands: Vec<BandMetadata>,
    pub compression: Option<String>,
    pub block_organization: String,
    pub geotransform: [f64; 6],
    pub crs_wkt: String,
    pub footprint: Footprint,
    pub planning_footprint: PlanningFootprint,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SceneCatalogue {
    pub schema_version: u32,
    pub config_hash: String,
    pub planning_crs_wkt: String,
    pub scenes: Vec<SceneMetadata>,
}

/// Metadata-only discovery. Every scene is compared in one projected metre CRS.
pub fn discover(config: &LoadedConfig) -> Result<SceneCatalogue, String> {
    crate::logging::stage("discover", "DISCOVERY_FAILED", || discover_inner(config))
}

fn discover_inner(config: &LoadedConfig) -> Result<SceneCatalogue, String> {
    let paths = pair_scenes(&config.images_dir, &config.labels_dir)?;
    let mut scenes = Vec::with_capacity(paths.len());
    let mut planning_crs = config
        .planning_crs
        .as_ref()
        .map(|definition| {
            SpatialRef::from_definition(definition)
                .map_err(|e| format!("invalid spatial.planning_crs {definition}: {e}"))
        })
        .transpose()?;
    if let Some(crs) = &mut planning_crs {
        crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        validate_planning_crs(crs)?;
    }
    for pair in paths {
        crate::logging::context(
            tracing::error_span!("scene", scene_id = %pair.scene_id),
            "DISCOVERY_SCENE_FAILED",
            || {
                let image = Dataset::open(&pair.image_path)
                    .map_err(|e| format!("open TIFF {}: {e}", pair.image_path.display()))?;
                let (width, height) = image.raster_size();
                let width = u32::try_from(width)
                    .map_err(|_| format!("scene {} width exceeds u32", pair.scene_id))?;
                let height = u32::try_from(height)
                    .map_err(|_| format!("scene {} height exceeds u32", pair.scene_id))?;
                if width == 0 || height == 0 || image.raster_count() == 0 {
                    return Err(format!(
                        "scene {} has empty raster dimensions or no bands",
                        pair.scene_id
                    ));
                }
                let label = read_png_metadata(&pair.label_path)?;
                if (width, height) != (label.width, label.height) {
                    return Err(format!(
                        "scene {} image/label shape mismatch: TIFF {}x{}, PNG {}x{}",
                        pair.scene_id, width, height, label.width, label.height
                    ));
                }
                let geotransform = image.geo_transform().map_err(|e| {
                    format!("scene {} has no valid GeoTransform: {e}", pair.scene_id)
                })?;
                let footprint = Footprint::from_window(geotransform, 0, 0, width, height)
                    .map_err(|e| format!("scene {}: {e}", pair.scene_id))?;
                let mut crs = image
                    .spatial_ref()
                    .map_err(|e| format!("scene {} has no valid CRS: {e}", pair.scene_id))?;
                crs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
                if planning_crs.is_none() {
                    validate_planning_crs(&crs)?;
                    planning_crs = Some(crs.clone());
                }
                let target = planning_crs.as_ref().expect("planning CRS has been set");
                if config.planning_crs.is_none() && &crs != target {
                    return Err(format!(
                        "scene {} uses a different CRS; set spatial.planning_crs",
                        pair.scene_id
                    ));
                }
                let planning_footprint = to_planning_footprint(&footprint, &crs, target)
                    .map_err(|e| format!("scene {}: {e}", pair.scene_id))?;
                let crs_wkt = crs
                    .to_wkt()
                    .map_err(|e| format!("scene {} CRS WKT: {e}", pair.scene_id))?;
                let mut bands = Vec::with_capacity(image.raster_count());
                for band_index in 1..=image.raster_count() {
                    let band = image
                        .rasterband(band_index)
                        .map_err(|e| format!("scene {} band {band_index}: {e}", pair.scene_id))?;
                    let (block_width, block_height) = band.block_size();
                    bands.push(BandMetadata {
                        dtype: band.band_type().name(),
                        block_width: u32::try_from(block_width)
                            .map_err(|_| "block width exceeds u32")?,
                        block_height: u32::try_from(block_height)
                            .map_err(|_| "block height exceeds u32")?,
                        nodata: band.no_data_value().map(|value| value.to_string()),
                    });
                }
                if let Some(names) = &config.training_band_names
                    && names.len() != bands.len()
                {
                    return Err(format!(
                        "scene {} has {} bands, but training_statistics.band_names declares {}",
                        pair.scene_id,
                        bands.len(),
                        names.len()
                    ));
                }
                let first_band = &bands[0];
                let block_organization =
                    if first_band.block_width == width && first_band.block_height < height {
                        "striped_or_scanline"
                    } else if first_band.block_width < width || first_band.block_height < height {
                        "tiled_or_partial"
                    } else {
                        "single_block_or_small_raster"
                    }
                    .to_string();
                let image_info = source_file_info(&pair.image_path)?;
                let label_info = source_file_info(&pair.label_path)?;
                scenes.push(SceneMetadata {
                    scene_id: pair.scene_id.clone(),
                    scene_group_id: String::new(),
                    image: image_info,
                    label: label_info,
                    source_fingerprint: config
                        .source_fingerprint(&pair.image_path, &pair.label_path)?,
                    width,
                    height,
                    bands,
                    compression: image.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"),
                    block_organization,
                    geotransform,
                    crs_wkt,
                    footprint,
                    planning_footprint,
                });

                tracing::debug!(width, height, "scene metadata inspected");
                Ok(())
            },
        )?;
    }
    assign_overlap_groups(&mut scenes);
    tracing::info!(scenes = scenes.len(), "scene catalogue inspected");
    Ok(SceneCatalogue {
        schema_version: 1,
        config_hash: config.config_hash.clone(),
        planning_crs_wkt: planning_crs
            .expect("nonempty scenes have planning CRS")
            .to_wkt()
            .map_err(|e| format!("planning CRS WKT: {e}"))?,
        scenes,
    })
}

fn validate_planning_crs(crs: &SpatialRef) -> Result<(), String> {
    if !crs.is_projected()
        || !crs.linear_units().is_finite()
        || (crs.linear_units() - 1.0).abs() > 1e-9
    {
        return Err(
            "planning CRS must be projected with metre units; set spatial.planning_crs explicitly"
                .into(),
        );
    }
    Ok(())
}

fn source_file_info(path: &Path) -> Result<SourceFileInfo, String> {
    let canonical =
        fs::canonicalize(path).map_err(|e| format!("source {}: {e}", path.display()))?;
    let metadata =
        fs::metadata(&canonical).map_err(|e| format!("source {}: {e}", canonical.display()))?;
    let modified = metadata
        .modified()
        .map_err(|e| format!("source mtime {}: {e}", canonical.display()))?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("source mtime {}: {e}", canonical.display()))?;
    Ok(SourceFileInfo {
        path: canonical,
        size: metadata.len(),
        mtime_seconds: modified.as_secs(),
        mtime_nanos: modified.subsec_nanos(),
    })
}

fn assign_overlap_groups(scenes: &mut [SceneMetadata]) {
    let mut parent: Vec<usize> = (0..scenes.len()).collect();
    for i in 0..scenes.len() {
        for j in (i + 1)..scenes.len() {
            if scenes[i]
                .planning_footprint
                .intersects(&scenes[j].planning_footprint)
            {
                let root_i = find(&mut parent, i);
                let root_j = find(&mut parent, j);
                parent[root_j] = root_i;
            }
        }
    }
    let roots: Vec<usize> = (0..scenes.len()).map(|i| find(&mut parent, i)).collect();
    let mut group_ids = BTreeMap::<usize, String>::new();
    for (scene, root) in scenes.iter().zip(&roots) {
        group_ids
            .entry(*root)
            .and_modify(|id| {
                if scene.scene_id < *id {
                    *id = scene.scene_id.clone();
                }
            })
            .or_insert_with(|| scene.scene_id.clone());
    }
    for (scene, root) in scenes.iter_mut().zip(roots) {
        scene.scene_group_id = group_ids[&root].clone();
    }
}

fn find(parent: &mut [usize], i: usize) -> usize {
    if parent[i] != i {
        parent[i] = find(parent, parent[i]);
    }
    parent[i]
}

/// Inspect the PNG header without allocating an image-sized pixel buffer.
/// P1.3 will also decode every row and validate its contents.
pub fn read_png_metadata(path: &Path) -> Result<PngMetadata, String> {
    let file = fs::File::open(path).map_err(|e| format!("open PNG {}: {e}", path.display()))?;
    let reader = Decoder::new(BufReader::new(file))
        .read_info()
        .map_err(|e| format!("read PNG header {}: {e}", path.display()))?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 {
        return Err(format!("PNG has zero dimensions: {}", path.display()));
    }
    if !matches!(info.color_type, ColorType::Rgb | ColorType::Rgba)
        || info.bit_depth != BitDepth::Eight
    {
        return Err(format!(
            "PNG must be exact RGB8 or RGBA8: {} is {:?}/{:?}",
            path.display(),
            info.color_type,
            info.bit_depth
        ));
    }
    if info.animation_control.is_some() {
        return Err(format!(
            "animated PNG is not a supported label: {}",
            path.display()
        ));
    }
    Ok(PngMetadata {
        width: info.width,
        height: info.height,
        interlaced: info.interlaced,
    })
}

pub fn pair_scenes(images_dir: &Path, labels_dir: &Path) -> Result<Vec<ScenePaths>, String> {
    let images = collect(images_dir, &["tif", "tiff"], "image")?;
    let labels = collect(labels_dir, &["png"], "label")?;
    if images.is_empty() && labels.is_empty() {
        return Err("no TIFF images or PNG labels found".into());
    }
    let mut pairs = Vec::with_capacity(images.len());
    for (scene_id, image_path) in &images {
        let label_path = labels
            .get(scene_id)
            .ok_or_else(|| format!("missing PNG label for scene {scene_id}"))?;
        pairs.push(ScenePaths {
            scene_id: scene_id.clone(),
            image_path: image_path.clone(),
            label_path: label_path.clone(),
        });
    }
    for scene_id in labels.keys() {
        if !images.contains_key(scene_id) {
            return Err(format!("missing TIFF image for scene {scene_id}"));
        }
    }
    Ok(pairs)
}

fn collect(
    dir: &Path,
    extensions: &[&str],
    kind: &str,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut files = BTreeMap::new();
    let entries =
        fs::read_dir(dir).map_err(|e| format!("read {} directory {}: {e}", kind, dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {} directory {}: {e}", kind, dir.display()))?;
        let path = entry.path();
        let extension = path.extension().and_then(|x| x.to_str()).unwrap_or("");
        if !extensions
            .iter()
            .any(|valid| extension.eq_ignore_ascii_case(valid))
        {
            continue;
        }
        if !fs::metadata(&path)
            .map_err(|e| format!("source {}: {e}", path.display()))?
            .is_file()
        {
            return Err(format!("{} source is not a file: {}", kind, path.display()));
        }
        let stem = path
            .file_stem()
            .and_then(|x| x.to_str())
            .ok_or_else(|| format!("{} basename is not UTF-8: {}", kind, path.display()))?;
        if stem.is_empty() {
            return Err(format!("{} has empty basename: {}", kind, path.display()));
        }
        if let Some(previous) = files.insert(stem.to_string(), path.clone()) {
            return Err(format!(
                "duplicate {} basename {stem}: {} and {}",
                kind,
                previous.display(),
                path.display()
            ));
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdal::{
        DriverManager,
        raster::RasterCreationOptions,
        spatial_ref::{CoordTransform, SpatialRef},
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "uhr-discovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(path.join("images")).unwrap();
            fs::create_dir_all(path.join("labels")).unwrap();
            Self(path)
        }
        fn image(&self, name: &str) {
            fs::write(self.0.join("images").join(name), b"TIFF").unwrap();
        }
        fn label(&self, name: &str) {
            fs::write(self.0.join("labels").join(name), b"PNG").unwrap();
        }
        fn pair(&self) -> Result<Vec<ScenePaths>, String> {
            pair_scenes(&self.0.join("images"), &self.0.join("labels"))
        }
        fn geotiff(
            &self,
            name: &str,
            width: usize,
            height: usize,
            gt: Option<[f64; 6]>,
            epsg: u32,
        ) {
            let path = self.0.join("images").join(format!("{name}.tif"));
            let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
            let mut dataset = driver
                .create_with_band_type::<u16, _>(&path, width, height, 2)
                .unwrap();
            if let Some(gt) = gt {
                dataset.set_geo_transform(&gt).unwrap();
            }
            dataset
                .set_spatial_ref(&SpatialRef::from_epsg(epsg).unwrap())
                .unwrap();
            dataset
                .rasterband(1)
                .unwrap()
                .set_no_data_value(Some(65535.0))
                .unwrap();
            drop(dataset);
        }
        fn rgb_png(&self, name: &str, width: u32, height: u32) {
            let path = self.0.join("labels").join(format!("{name}.png"));
            let file = fs::File::create(path).unwrap();
            let mut encoder = png::Encoder::new(file, width, height);
            encoder.set_color(ColorType::Rgb);
            encoder.set_depth(BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&vec![0; (width * height * 3) as usize])
                .unwrap();
        }
        fn config(&self) -> LoadedConfig {
            let source = r#"
[input]
images_dir = "images"
labels_dir = "labels"
[classes]
valid_classes = ["target"]
mapping = [{ id = 0, name = "background", rgb = [0, 0, 0] }, { id = 1, name = "target", rgb = [255, 0, 0] }]
[patch]
min_valid_ratio = 0.2
[spatial]
[split]
guard_distance = { value = 10.0, unit = "meters" }
[image_filter]
max_nodata_ratio = 0.1
[output]
root = "out"
"#;
            let path = self.0.join("config.toml");
            fs::write(&path, source).unwrap();
            LoadedConfig::load(path).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn stable_pairing_and_case_insensitive_extensions() {
        let f = Fixture::new();
        f.image("z.TIFF");
        f.label("z.PNG");
        f.image("a.tif");
        f.label("a.png");
        let pairs = f.pair().unwrap();
        assert_eq!(
            pairs
                .iter()
                .map(|p| p.scene_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "z"]
        );
        assert_eq!(f.pair().unwrap(), pairs);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_views_preserve_source_identity_and_reject_broken_links() {
        let source = Fixture::new();
        source.geotiff("a", 2, 2, Some([500000., 1., 0., 1000000., 0., -1.]), 32633);
        source.rgb_png("a", 2, 2);
        let view = Fixture::new();
        for (dir, name) in [("images", "a.tif"), ("labels", "a.png")] {
            std::os::unix::fs::symlink(source.0.join(dir).join(name), view.0.join(dir).join(name))
                .unwrap();
        }
        let original = discover(&source.config()).unwrap();
        let linked = discover(&view.config()).unwrap();
        assert_eq!(
            original.scenes[0].source_fingerprint,
            linked.scenes[0].source_fingerprint
        );
        fs::remove_file(source.0.join("images/a.tif")).unwrap();
        assert!(view.pair().unwrap_err().contains("source"));
        std::os::unix::fs::symlink(&source.0, view.0.join("images/directory.tif")).unwrap();
        fs::remove_file(view.0.join("images/a.tif")).unwrap();
        assert!(view.pair().unwrap_err().contains("source is not a file"));
    }

    #[test]
    fn rejects_empty_unpaired_and_duplicate_stems() {
        let f = Fixture::new();
        assert!(f.pair().unwrap_err().contains("no TIFF"));
        f.image("a.tif");
        assert!(f.pair().unwrap_err().contains("missing PNG"));
        f.label("a.png");
        f.image("a.tiff");
        assert!(f.pair().unwrap_err().contains("duplicate image basename"));
    }

    #[test]
    fn png_header_preflight_accepts_rgb8_rgba8_and_rejects_other_color_types() {
        let f = Fixture::new();
        let path = f.0.join("labels/a.png");
        let file = fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(file, 2, 3);
        encoder.set_color(ColorType::Rgb);
        encoder.set_depth(BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[42; 18])
            .unwrap();
        assert_eq!(
            read_png_metadata(&path).unwrap(),
            PngMetadata {
                width: 2,
                height: 3,
                interlaced: false
            }
        );

        let file = fs::File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(file, 1, 1);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0; 4])
            .unwrap();
        assert_eq!(read_png_metadata(&path).unwrap().width, 1);
        let mut encoder = png::Encoder::new(fs::File::create(&path).unwrap(), 1, 1);
        encoder.set_color(ColorType::Grayscale);
        encoder.set_depth(BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0])
            .unwrap();
        assert!(
            read_png_metadata(&path)
                .unwrap_err()
                .contains("exact RGB8 or RGBA8")
        );
        fs::write(&path, b"not a PNG").unwrap();
        assert!(read_png_metadata(&path).is_err());
        fs::write(
            &path,
            include_bytes!("../tests/fixtures/interlaced_checkerboard_8x8.png"),
        )
        .unwrap();
        assert_eq!(
            read_png_metadata(&path).unwrap(),
            PngMetadata {
                width: 8,
                height: 8,
                interlaced: true
            }
        );
    }

    #[test]
    fn metadata_only_discovery_groups_overlapping_scenes() {
        let f = Fixture::new();
        f.geotiff(
            "z",
            16,
            12,
            Some([100.0, 2.0, 0.0, 200.0, 0.0, -2.0]),
            32633,
        );
        f.rgb_png("z", 16, 12);
        f.geotiff(
            "a",
            16,
            12,
            Some([110.0, 2.0, 0.0, 200.0, 0.0, -2.0]),
            32633,
        );
        f.rgb_png("a", 16, 12);
        f.geotiff(
            "d",
            16,
            12,
            Some([1000.0, 2.0, 0.0, 200.0, 0.0, -2.0]),
            32633,
        );
        f.rgb_png("d", 16, 12);
        let catalogue = discover(&f.config()).unwrap();
        assert_eq!(
            catalogue
                .scenes
                .iter()
                .map(|s| s.scene_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "d", "z"]
        );
        assert_eq!(
            catalogue
                .scenes
                .iter()
                .map(|s| s.scene_group_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "d", "a"]
        );
        assert_eq!(catalogue.scenes[0].bands.len(), 2);
        assert_eq!(catalogue.scenes[0].bands[0].dtype, "UInt16");
        assert_eq!(
            catalogue.scenes[0].bands[0].nodata.as_deref(),
            Some("65535")
        );
        assert_eq!(catalogue.scenes[0].width, 16);
        assert!(catalogue.scenes[0].source_fingerprint.len() == 64);
        assert_eq!(
            serde_json::to_vec(&catalogue).unwrap(),
            serde_json::to_vec(&discover(&f.config()).unwrap()).unwrap()
        );
    }

    #[test]
    fn discovery_rejects_shape_missing_transform_and_different_crs() {
        let f = Fixture::new();
        f.geotiff(
            "a",
            16,
            12,
            Some([100.0, 2.0, 0.0, 200.0, 0.0, -2.0]),
            32633,
        );
        f.rgb_png("a", 15, 12);
        assert!(
            discover(&f.config())
                .unwrap_err()
                .contains("shape mismatch")
        );
        f.rgb_png("a", 16, 12);
        f.geotiff("b", 16, 12, None, 32633);
        f.rgb_png("b", 16, 12);
        assert!(discover(&f.config()).unwrap_err().contains("GeoTransform"));
        fs::remove_file(f.0.join("images/b.tif")).unwrap();
        f.geotiff(
            "b",
            16,
            12,
            Some([120.0, 2.0, 0.0, 200.0, 0.0, -2.0]),
            32632,
        );
        assert!(discover(&f.config()).unwrap_err().contains("different CRS"));
    }

    #[test]
    fn explicit_metre_crs_groups_geographic_and_projected_scenes() {
        let f = Fixture::new();
        let mut geographic = SpatialRef::from_epsg(4326).unwrap();
        geographic.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let mut projected = SpatialRef::from_epsg(32633).unwrap();
        projected.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let transform = CoordTransform::new(&geographic, &projected).unwrap();
        let mut x = [15.0];
        let mut y = [9.0];
        transform.transform_coords(&mut x, &mut y, &mut []).unwrap();

        f.geotiff(
            "a",
            16,
            16,
            Some([15.0, 0.0001, 0.0, 9.0, 0.0, -0.0001]),
            4326,
        );
        f.rgb_png("a", 16, 16);
        f.geotiff(
            "b",
            16,
            16,
            Some([x[0], 10.0, 0.0, y[0], 0.0, -10.0]),
            32633,
        );
        f.rgb_png("b", 16, 16);
        let config_path = f.0.join("config.toml");
        f.config();
        let config_text = fs::read_to_string(&config_path).unwrap();
        fs::write(
            &config_path,
            config_text.replace("[spatial]\n", "[spatial]\nplanning_crs = \"EPSG:32633\"\n"),
        )
        .unwrap();
        let config = LoadedConfig::load(&config_path).unwrap();
        let catalogue = discover(&config).unwrap();
        assert_eq!(catalogue.scenes[0].scene_group_id, "a");
        assert_eq!(catalogue.scenes[1].scene_group_id, "a");
        assert!(catalogue.scenes[0].planning_footprint.vertices.len() >= 64);

        fs::write(
            &config_path,
            config_text.replace("[spatial]\n", "[spatial]\nplanning_crs = \"EPSG:4326\"\n"),
        )
        .unwrap();
        let config = LoadedConfig::load(&config_path).unwrap();
        assert!(
            discover(&config)
                .unwrap_err()
                .contains("projected with metre units")
        );
    }

    #[test]
    fn reports_tiled_compressed_blocks_and_rejects_missing_crs() {
        let f = Fixture::new();
        let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
        let options = RasterCreationOptions::from_iter([
            "TILED=YES",
            "BLOCKXSIZE=16",
            "BLOCKYSIZE=16",
            "COMPRESS=LZW",
        ]);
        let path = f.0.join("images/a.tif");
        let mut dataset = driver
            .create_with_band_type_with_options::<u16, _>(&path, 64, 64, 1, &options)
            .unwrap();
        dataset
            .set_geo_transform(&[0.0, 1.0, 0.0, 0.0, 0.0, -1.0])
            .unwrap();
        drop(dataset);
        f.rgb_png("a", 64, 64);
        assert!(discover(&f.config()).unwrap_err().contains("CRS"));

        fs::remove_file(&path).unwrap();
        let mut dataset = driver
            .create_with_band_type_with_options::<u16, _>(&path, 64, 64, 1, &options)
            .unwrap();
        dataset
            .set_geo_transform(&[0.0, 1.0, 0.0, 0.0, 0.0, -1.0])
            .unwrap();
        dataset
            .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
            .unwrap();
        drop(dataset);
        let catalogue = discover(&f.config()).unwrap();
        assert_eq!(catalogue.scenes[0].bands[0].block_width, 16);
        assert_eq!(catalogue.scenes[0].bands[0].block_height, 16);
        assert_eq!(catalogue.scenes[0].compression.as_deref(), Some("LZW"));
        assert_eq!(catalogue.scenes[0].block_organization, "tiled_or_partial");
    }
}
