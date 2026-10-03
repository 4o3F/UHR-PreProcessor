//! Bounded RGB label canonicalization; any PNG alpha channel is ignored.

use std::{collections::BTreeMap, fs, io::BufReader, path::Path};

use gdal::{
    Dataset, DriverManager,
    raster::{Buffer, GdalDataType, GdalType, RasterCreationOptions},
    spatial_ref::SpatialRef,
};
use png::{BitDepth, ColorType, Decoder};
use serde::{Deserialize, Serialize};

use crate::{
    config::LoadedConfig,
    discovery::{SceneMetadata, discover},
};

#[derive(Debug, Serialize, Deserialize)]
struct CacheStamp {
    schema_version: u32,
    config_hash: String,
    source_fingerprint: String,
    width: u32,
    height: u32,
    geotransform: [f64; 6],
    crs_wkt: String,
}

pub struct PreparedLabels {
    pub written: usize,
    pub reused: usize,
}

pub fn prepare_labels(config: &LoadedConfig) -> Result<PreparedLabels, String> {
    crate::logging::stage("prepare-labels", "LABEL_PREPARATION_FAILED", || {
        prepare_labels_inner(config)
    })
}

fn prepare_labels_inner(config: &LoadedConfig) -> Result<PreparedLabels, String> {
    let _cache_guard = crate::budget::GdalCacheGuard::set(config.gdal_cache_bytes)?;
    let catalogue = discover(config)?;
    let directory = config.work_root.join("labels");
    fs::create_dir_all(&directory)
        .map_err(|e| format!("create label cache {}: {e}", directory.display()))?;
    let class_by_rgb: BTreeMap<[u8; 3], u16> = config
        .classes
        .iter()
        .flat_map(|class| class.input_colors().map(move |rgb| (rgb, class.id)))
        .collect();
    let max_id = config.classes.last().ok_or("empty class mapping")?.id;
    let mut result = PreparedLabels {
        written: 0,
        reused: 0,
    };
    for scene in &catalogue.scenes {
        crate::logging::context(
            tracing::error_span!("scene", scene_id = %scene.scene_id),
            "LABEL_SCENE_FAILED",
            || {
                let destination = directory.join(format!("{}.class.tif", scene.scene_id));
                let stamp_path = directory.join(format!("{}.class.json", scene.scene_id));
                let stamp = expected_stamp(config, scene);
                if cache_valid(&destination, &stamp_path, &stamp, max_id)? {
                    result.reused += 1;
                    tracing::debug!("label cache reused");
                    return Ok(());
                }
                let temporary = directory.join(format!(
                    ".{}.class.tmp-{}.tif",
                    scene.scene_id,
                    std::process::id()
                ));
                let write_result = write_label(config, &temporary, scene, &class_by_rgb, max_id);
                if let Err(error) = write_result {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
                fs::rename(&temporary, &destination)
                    .map_err(|e| format!("publish label {}: {e}", destination.display()))?;
                let stamp_bytes = serde_json::to_vec_pretty(&stamp)
                    .map_err(|e| format!("serialize label stamp: {e}"))?;
                let stamp_temporary = directory.join(format!(
                    ".{}.class.tmp-{}.json",
                    scene.scene_id,
                    std::process::id()
                ));
                fs::write(&stamp_temporary, stamp_bytes)
                    .map_err(|e| format!("write label stamp: {e}"))?;
                fs::rename(&stamp_temporary, &stamp_path)
                    .map_err(|e| format!("publish label stamp: {e}"))?;
                result.written += 1;

                tracing::debug!("label cache published");
                Ok(())
            },
        )?;
    }
    tracing::info!(
        written = result.written,
        reused = result.reused,
        "label preparation summary"
    );
    Ok(result)
}

/// Require a cache whose source and configuration still match the current scene.
pub fn verified_cache_path(
    config: &LoadedConfig,
    scene: &SceneMetadata,
) -> Result<std::path::PathBuf, String> {
    let directory = config.work_root.join("labels");
    let destination = directory.join(format!("{}.class.tif", scene.scene_id));
    let stamp_path = directory.join(format!("{}.class.json", scene.scene_id));
    let max_id = config.classes.last().ok_or("empty class mapping")?.id;
    if !cache_valid(
        &destination,
        &stamp_path,
        &expected_stamp(config, scene),
        max_id,
    )? {
        return Err(format!(
            "label cache is missing or stale for scene {}",
            scene.scene_id
        ));
    }
    Ok(destination)
}

fn expected_stamp(config: &LoadedConfig, scene: &SceneMetadata) -> CacheStamp {
    CacheStamp {
        schema_version: 1,
        config_hash: config.config_hash.clone(),
        source_fingerprint: scene.source_fingerprint.clone(),
        width: scene.width,
        height: scene.height,
        geotransform: scene.geotransform,
        crs_wkt: scene.crs_wkt.clone(),
    }
}

fn cache_valid(
    path: &Path,
    stamp_path: &Path,
    expected: &CacheStamp,
    max_id: u16,
) -> Result<bool, String> {
    let Ok(bytes) = fs::read(stamp_path) else {
        return Ok(false);
    };
    let Ok(stamp) = serde_json::from_slice::<CacheStamp>(&bytes) else {
        return Ok(false);
    };
    if stamp.schema_version != expected.schema_version
        || stamp.config_hash != expected.config_hash
        || stamp.source_fingerprint != expected.source_fingerprint
        || stamp.width != expected.width
        || stamp.height != expected.height
        || stamp.geotransform != expected.geotransform
        || stamp.crs_wkt != expected.crs_wkt
    {
        return Ok(false);
    }
    let Ok(dataset) = Dataset::open(path) else {
        return Ok(false);
    };
    if dataset.raster_size() != (expected.width as usize, expected.height as usize)
        || dataset.raster_count() != 1
        || dataset.geo_transform().ok() != Some(expected.geotransform)
        || dataset.spatial_ref().ok().and_then(|s| s.to_wkt().ok())
            != Some(expected.crs_wkt.clone())
    {
        return Ok(false);
    }
    let Ok(band) = dataset.rasterband(1) else {
        return Ok(false);
    };
    let expected_dtype = if max_id <= u8::MAX as u16 {
        GdalDataType::UInt8
    } else {
        GdalDataType::UInt16
    };
    Ok(band.band_type() == expected_dtype)
}

fn write_label(
    config: &LoadedConfig,
    path: &Path,
    scene: &SceneMetadata,
    mapping: &BTreeMap<[u8; 3], u16>,
    max_id: u16,
) -> Result<(), String> {
    let file = fs::File::open(&scene.label.path)
        .map_err(|e| format!("open label {}: {e}", scene.label.path.display()))?;
    let mut decoder = Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("decode label {}: {e}", scene.label.path.display()))?;
    let info = reader.info();
    if info.animation_control.is_some() {
        return Err(format!(
            "animated PNG is not a supported label: {}",
            scene.label.path.display()
        ));
    }
    if info.width != scene.width
        || info.height != scene.height
        || !matches!(info.color_type, ColorType::Rgb | ColorType::Rgba)
        || info.bit_depth != BitDepth::Eight
    {
        return Err(format!(
            "label {} changed or is not RGB8/RGBA8",
            scene.label.path.display()
        ));
    }
    let interlaced = info.interlaced;
    let options = RasterCreationOptions::from_iter([
        "TILED=YES",
        "BLOCKXSIZE=256",
        "BLOCKYSIZE=256",
        "COMPRESS=DEFLATE",
    ]);
    let driver =
        DriverManager::get_driver_by_name("GTiff").map_err(|e| format!("GTiff driver: {e}"))?;
    let mut output = if max_id <= u8::MAX as u16 {
        driver.create_with_band_type_with_options::<u8, _>(
            path,
            scene.width as usize,
            scene.height as usize,
            1,
            &options,
        )
    } else {
        driver.create_with_band_type_with_options::<u16, _>(
            path,
            scene.width as usize,
            scene.height as usize,
            1,
            &options,
        )
    }
    .map_err(|e| format!("create label raster: {e}"))?;
    output
        .set_geo_transform(&scene.geotransform)
        .map_err(|e| format!("set label GeoTransform: {e}"))?;
    let crs = SpatialRef::from_wkt(&scene.crs_wkt).map_err(|e| format!("parse source CRS: {e}"))?;
    output
        .set_spatial_ref(&crs)
        .map_err(|e| format!("set label CRS: {e}"))?;
    let write_result = if max_id <= u8::MAX as u16 {
        decode_rows::<u8>(&mut reader, &mut output, scene, mapping, interlaced)
    } else {
        decode_rows::<u16>(&mut reader, &mut output, scene, mapping, interlaced)
    };
    write_result?;
    reader
        .finish()
        .map_err(|e| format!("finish PNG {}: {e}", scene.label.path.display()))?;
    drop(output);
    let after = config.source_fingerprint(&scene.image.path, &scene.label.path)?;
    if after != scene.source_fingerprint {
        return Err(format!(
            "source changed during label conversion: {}",
            scene.scene_id
        ));
    }
    let reopened = Dataset::open(path).map_err(|e| format!("reopen label cache: {e}"))?;
    if reopened.raster_size() != (scene.width as usize, scene.height as usize)
        || reopened.geo_transform().ok() != Some(scene.geotransform)
        || reopened.spatial_ref().ok().and_then(|s| s.to_wkt().ok()) != Some(scene.crs_wkt.clone())
    {
        return Err(format!(
            "label cache metadata verification failed: {}",
            scene.scene_id
        ));
    }
    Ok(())
}

fn decode_rows<T>(
    reader: &mut png::Reader<BufReader<fs::File>>,
    output: &mut Dataset,
    scene: &SceneMetadata,
    mapping: &BTreeMap<[u8; 3], u16>,
    interlaced: bool,
) -> Result<(), String>
where
    T: GdalType + Copy + Default + TryFrom<u16>,
{
    if interlaced {
        return decode_interlaced::<T>(reader, output, scene, mapping);
    }
    let width = scene.width as usize;
    let channels = if reader.info().color_type == ColorType::Rgba {
        4
    } else {
        3
    };
    let mut rows = Vec::with_capacity(width * 128);
    let mut unknown = BTreeMap::<[u8; 3], u64>::new();
    for y in 0..scene.height as usize {
        let row = reader
            .next_row()
            .map_err(|e| format!("decode PNG row {y}: {e}"))?
            .ok_or_else(|| format!("PNG ended before row {y}: {}", scene.label.path.display()))?;
        if row.data().len() != width * channels {
            return Err(format!("PNG row {y} has unexpected size"));
        }
        for pixel in row.data().chunks_exact(channels) {
            let rgb = [pixel[0], pixel[1], pixel[2]];
            let id = match mapping.get(&rgb) {
                Some(id) => *id,
                None => {
                    if unknown.len() >= 256 && !unknown.contains_key(&rgb) {
                        return Err(format!(
                            "scene {} has over 256 unknown RGB colors; first known unknown: {:?}",
                            scene.scene_id,
                            unknown.keys().next()
                        ));
                    }
                    *unknown.entry(rgb).or_insert(0) += 1;
                    0
                }
            };
            rows.push(T::try_from(id).map_err(|_| "class ID exceeds cache data type")?);
        }
        if rows.len() == width * 128 || y + 1 == scene.height as usize {
            let count = rows.len() / width;
            let start = y + 1 - count;
            let data = std::mem::take(&mut rows);
            let mut buffer = Buffer::new((width, count), data);
            output
                .rasterband(1)
                .map_err(|e| format!("label band: {e}"))?
                .write((0, start as isize), (width, count), &mut buffer)
                .map_err(|e| format!("write label rows {start}..{}: {e}", y + 1))?;
            crate::logging::raster_write(&buffer);
        }
    }
    if reader
        .next_row()
        .map_err(|e| format!("finish PNG rows: {e}"))?
        .is_some()
    {
        return Err(format!(
            "PNG has more rows than expected: {}",
            scene.label.path.display()
        ));
    }
    if !unknown.is_empty() {
        return Err(format!(
            "scene {} has unknown RGB colors: {:?}",
            scene.scene_id, unknown
        ));
    }
    Ok(())
}

fn decode_interlaced<T>(
    reader: &mut png::Reader<BufReader<fs::File>>,
    output: &mut Dataset,
    scene: &SceneMetadata,
    mapping: &BTreeMap<[u8; 3], u16>,
) -> Result<(), String>
where
    T: GdalType + Copy + Default + TryFrom<u16>,
{
    // Adam7 passes: x offset, x step, y offset, y step.
    const PASSES: [(usize, usize, usize, usize); 7] = [
        (0, 8, 0, 8),
        (4, 8, 0, 8),
        (0, 4, 4, 8),
        (2, 4, 0, 4),
        (0, 2, 2, 4),
        (1, 2, 0, 2),
        (0, 1, 1, 2),
    ];
    let width = scene.width as usize;
    let height = scene.height as usize;
    let channels = if reader.info().color_type == ColorType::Rgba {
        4
    } else {
        3
    };
    let mut unknown = BTreeMap::<[u8; 3], u64>::new();
    for (x_start, x_step, y_start, y_step) in PASSES {
        if width <= x_start || height <= y_start {
            continue;
        }
        let pass_width = 1 + (width - 1 - x_start) / x_step;
        for y in (y_start..height).step_by(y_step) {
            let row = reader
                .next_interlaced_row()
                .map_err(|e| format!("decode interlaced PNG: {e}"))?
                .ok_or_else(|| format!("interlaced PNG ended before row {y}"))?;
            if row.data().len() != pass_width * channels {
                return Err(format!("interlaced PNG row {y} has unexpected size"));
            }
            let mut band = output
                .rasterband(1)
                .map_err(|e| format!("label band: {e}"))?;
            let mut buffer = band
                .read_as::<T>((0, y as isize), (width, 1), (width, 1), None)
                .inspect(crate::logging::raster_read)
                .map_err(|e| {
                    crate::logging::gdal_read_error(format!("read interlaced cache row {y}: {e}"))
                })?;
            for (i, pixel) in row.data().chunks_exact(channels).enumerate() {
                let rgb = [pixel[0], pixel[1], pixel[2]];
                let id = match mapping.get(&rgb) {
                    Some(id) => *id,
                    None => {
                        if unknown.len() >= 256 && !unknown.contains_key(&rgb) {
                            return Err(format!(
                                "scene {} has over 256 unknown RGB colors",
                                scene.scene_id
                            ));
                        }
                        *unknown.entry(rgb).or_insert(0) += 1;
                        0
                    }
                };
                buffer.data_mut()[x_start + i * x_step] =
                    T::try_from(id).map_err(|_| "class ID exceeds cache data type")?;
            }
            band.write((0, y as isize), (width, 1), &mut buffer)
                .map_err(|e| format!("write interlaced cache row {y}: {e}"))?;
            crate::logging::raster_write(&buffer);
        }
    }
    if reader
        .next_interlaced_row()
        .map_err(|e| format!("finish interlaced PNG rows: {e}"))?
        .is_some()
    {
        return Err("interlaced PNG has extra rows".into());
    }
    if !unknown.is_empty() {
        return Err(format!(
            "scene {} has unknown RGB colors: {:?}",
            scene.scene_id, unknown
        ));
    }
    Ok(())
}
