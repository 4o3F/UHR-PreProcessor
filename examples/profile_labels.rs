//! Row-streamed label inventory for preparing an explicit dataset configuration.
use clap::Parser;
use png::{BitDepth, ColorType, Decoder};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
    process,
};
use uhr_preprocessor::logging;

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    labels_dir: PathBuf,
    #[arg(long)]
    report: PathBuf,
    /// Zero scans all rows; a positive value produces a partial inventory.
    #[arg(long, default_value_t = 0)]
    max_rows: u32,
}

#[derive(Serialize)]
struct LabelProfile {
    path: PathBuf,
    width: u32,
    height: u32,
    checked_rows: u32,
    complete: bool,
    colors: Vec<ColorCount>,
}
#[derive(Serialize)]
struct ColorCount {
    rgb: [u8; 3],
    pixels: u64,
}

fn paths(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            paths(&entry.path(), files)?;
        } else if entry
            .path()
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("png"))
        {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn profile(path: &Path, max_rows: u32) -> Result<LabelProfile, String> {
    let mut decoder = Decoder::new(BufReader::new(
        fs::File::open(path).map_err(|e| e.to_string())?,
    ));
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    if info.bit_depth != BitDepth::Eight || info.interlaced || info.animation_control.is_some() {
        return Err("profile requires non-interlaced RGB8/RGBA8 PNG".into());
    }
    let channels = match info.color_type {
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
        _ => return Err("profile requires RGB8/RGBA8 PNG".into()),
    };
    let (width, height) = (info.width, info.height);
    let checked_rows = if max_rows == 0 {
        height
    } else {
        max_rows.min(height)
    };
    let mut counts = BTreeMap::<[u8; 3], u64>::new();
    for _ in 0..checked_rows {
        let row = reader
            .next_row()
            .map_err(|e| e.to_string())?
            .ok_or("truncated PNG")?;
        if row.data().len() != width as usize * channels {
            return Err("unexpected row size".into());
        }
        for pixel in row.data().chunks_exact(channels) {
            let rgb = [pixel[0], pixel[1], pixel[2]];
            if counts.len() >= 4096 && !counts.contains_key(&rgb) {
                return Err("over 4096 RGB values; bounded categorical inventory exceeded".into());
            }
            *counts.entry(rgb).or_default() += 1;
        }
    }
    if checked_rows == height {
        reader.finish().map_err(|e| e.to_string())?;
    }
    Ok(LabelProfile {
        path: path.to_owned(),
        width,
        height,
        checked_rows,
        complete: checked_rows == height,
        colors: counts
            .into_iter()
            .map(|(rgb, pixels)| ColorCount { rgb, pixels })
            .collect(),
    })
}

fn run(cli: Cli) -> Result<(), String> {
    if cli.report.exists() {
        return Err("profile report already exists".into());
    }
    let mut files = Vec::new();
    paths(&cli.labels_dir, &mut files)?;
    files.sort();
    if files.is_empty() {
        return Err("no PNG labels found".into());
    }
    let mut profiles = Vec::new();
    for path in files {
        let span = tracing::error_span!("scene", label = %path.display());
        let result = span.in_scope(|| profile(&path, cli.max_rows));
        match result {
            Ok(result) => {
                tracing::info!(label = %path.display(), checked_rows = result.checked_rows,
                complete = result.complete, colors = result.colors.len(), "label profiled");
                profiles.push(result);
            }
            Err(error) => {
                span.in_scope(|| tracing::error!(error_code = "LABEL_PROFILE_FAILED", %error, "profile failed"));
                return Err(error);
            }
        }
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&cli.report)
        .map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(file, &profiles).map_err(|e| e.to_string())?;
    tracing::info!(report = %cli.report.display(), labels = profiles.len(), "profile report written");
    Ok(())
}

fn main() -> process::ExitCode {
    let cli = Cli::parse();
    let (telemetry, _) = logging::init();
    let result = logging::stage("profile-labels", "LABEL_PROFILE_FAILED", || run(cli));
    telemetry.shutdown();
    if result.is_ok() {
        process::ExitCode::SUCCESS
    } else {
        process::ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_counts_rgb_colors_independently_of_alpha() {
        let path = std::env::temp_dir().join(format!("uhr-profile-rgb-{}.png", process::id()));
        let mut encoder = png::Encoder::new(fs::File::create(&path).unwrap(), 4, 1);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[255, 0, 0, 0, 255, 0, 0, 1, 255, 0, 0, 254, 255, 0, 0, 255])
            .unwrap();
        let result = profile(&path, 0).unwrap();
        fs::remove_file(path).unwrap();
        assert!(result.complete);
        assert_eq!(result.colors.len(), 1);
        assert_eq!(result.colors[0].rgb, [255, 0, 0]);
        assert_eq!(result.colors[0].pixels, 4);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["colors"][0]["rgb"], serde_json::json!([255, 0, 0]));
        assert!(json["colors"][0].get("rgba").is_none());
    }
}
