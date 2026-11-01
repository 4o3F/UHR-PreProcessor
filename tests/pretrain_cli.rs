use arrow_array::{Array, Float64Array, RecordBatch, StringArray};
use gdal::{
    Dataset, DatasetOptions, DriverManager, GdalOpenFlags, Metadata, raster::Buffer,
    spatial_ref::SpatialRef,
};
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[path = "pretrain_cli/contract_alignment.rs"]
mod contract_alignment;
#[path = "pretrain_cli/source_validation.rs"]
mod source_validation;
#[path = "pretrain_cli/statistics.rs"]
mod statistics;

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "uhr-pretrain-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("images")).unwrap();
        fs::write(
            root.join("config.toml"),
            r#"
[input]
images_dir="images"
[patch]
width=8
height=8
[image_filter]
max_nodata_ratio=0.1
[output]
root="output"
[work]
root="work"
[performance]
workers=1
memory_budget=512
gdal_cache_mb=8
"#,
        )
        .unwrap();
        Self(root)
    }
    fn cli(&self, cmd: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"));
        c.args([cmd, "--config"])
            .arg(self.0.join("config.toml"))
            .env("OTEL_SDK_DISABLED", "true")
            .env("GDAL_PAM_ENABLED", "NO");
        c
    }
    fn ok(&self, cmd: &str) {
        let r = self.cli(cmd).output().unwrap();
        assert!(
            r.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert!(r.stdout.is_empty());
    }
    fn fail(&self, cmd: &str, expected: &str) {
        let r = self.cli(cmd).output().unwrap();
        assert!(!r.status.success());
        assert!(
            String::from_utf8_lossy(&r.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&r.stderr)
        );
    }
    fn image(
        &self,
        name: &str,
        size: (usize, usize),
        bands: usize,
        byte: bool,
        reject_first: bool,
    ) {
        let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
        let path = self.0.join("images").join(name);
        let mut image = if byte {
            driver
                .create_with_band_type::<u8, _>(&path, size.0, size.1, bands)
                .unwrap()
        } else {
            driver
                .create_with_band_type::<u16, _>(&path, size.0, size.1, bands)
                .unwrap()
        };
        image
            .set_geo_transform(&[500000., 1., 0.125, 1000000., 0.25, -1.])
            .unwrap();
        image
            .set_spatial_ref(&SpatialRef::from_epsg(32649).unwrap())
            .unwrap();
        for b in 1..=bands {
            let mut band = image.rasterband(b).unwrap();
            band.set_description(&format!("source band {b}")).unwrap();
            band.fill(10.0 + b as f64, None).unwrap();
            band.set_no_data_value(Some(0.0)).unwrap();
            if reject_first {
                band.write((0, 0), (8, 8), &mut Buffer::new((8, 8), vec![0u16; 64]))
                    .unwrap();
            }
        }
        image.flush_cache().unwrap();
    }
    fn batch(&self) -> RecordBatch {
        let builder = ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(self.0.join("output/metadata/manifest.parquet")).unwrap(),
        )
        .unwrap();
        let schema = builder.schema().clone();
        let batches = builder
            .build()
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        assert_eq!(batches.len(), 1);
        RecordBatch::try_new(schema, batches[0].columns().to_vec()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn strings<'a>(batch: &'a RecordBatch, name: &str) -> &'a StringArray {
    batch
        .column_by_name(name)
        .unwrap()
        .as_any()
        .downcast_ref()
        .unwrap()
}
fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
    let mut files = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            let time = p.metadata().unwrap().modified().unwrap();
            (p, bytes, time)
        })
        .collect()
}
#[test]
fn image_only_mixed_bands_ignore_labels_preserve_pixels_and_recover_without_rewriting() {
    let f = Fixture::new();
    for (name, bands, byte, reject) in [
        ("三波段.tif", 3, true, true),
        ("four.tif", 4, false, false),
        ("five.tif", 5, false, false),
        ("eight.tif", 8, false, false),
    ] {
        f.image(name, (16, 16), bands, byte, reject);
    }
    f.image("tiny.tif", (16, 3), 4, false, false);
    fs::write(
        f.0.join("images/three_mask.tif"),
        b"this label must never be opened",
    )
    .unwrap();
    f.ok("plan-pretrain");
    assert!(!f.0.join("output").exists());
    let plan: Value =
        serde_json::from_slice(&fs::read(f.0.join("work/pretrain-plan-summary.json")).unwrap())
            .unwrap();
    assert_eq!(plan["candidate_count"], 16);
    assert_eq!(plan["image_pixels_read"], false);
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let batch = f.batch();
    assert_eq!(batch.num_rows(), 16);
    assert_eq!(
        batch.schema().metadata()["uhr.dataset.kind"],
        "unlabelled_pretraining"
    );
    let statuses = strings(&batch, "status");
    assert_eq!(
        (0..16)
            .filter(|i| statuses.value(*i) == "COMPLETED")
            .count(),
        15
    );
    assert_eq!(strings(&batch, "label_path").null_count(), 16);
    assert!(!f.0.join("output/pretrain/labels").exists());
    for axis in ["gsd_x_m", "gsd_y_m"] {
        let a = batch
            .column_by_name(axis)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!(a.values().iter().all(|v| v.is_finite() && *v > 1.0));
    }
    let stats: Value =
        serde_json::from_slice(&fs::read(f.0.join("output/metadata/stats.json")).unwrap()).unwrap();
    assert_eq!(stats["completed_count"], 15);
    assert_eq!(stats["too_small_scene_ids"], serde_json::json!(["tiny"]));
    let before = snapshot(&f.0.join("output/pretrain/images"));
    let manifest = fs::read(f.0.join("output/metadata/manifest.parquet")).unwrap();
    f.ok("pretrain");
    f.ok("validate-pretrain");
    assert_eq!(snapshot(&f.0.join("output/pretrain/images")), before);
    assert_eq!(
        fs::read(f.0.join("output/metadata/manifest.parquet")).unwrap(),
        manifest
    );
    let path = &before[0].0;
    fs::write(path, b"broken TIFF").unwrap();
    f.fail("validate-pretrain", "reopen patch");
    f.ok("pretrain");
    f.ok("validate-pretrain");
    assert_eq!(fs::read(path).unwrap(), before[0].1);
    let after = snapshot(&f.0.join("output/pretrain/images"));
    assert_eq!(after[1..], before[1..]);
}
#[test]
fn tampered_manifest_gsd_stats_plan_and_extra_files_are_rejected() {
    let f = Fixture::new();
    f.image("scene.tif", (16, 16), 4, false, false);
    f.ok("pretrain");
    f.ok("validate-pretrain");
    let path = f.0.join("output/metadata/manifest.parquet");
    let original = fs::read(&path).unwrap();
    let batch = f.batch();
    for name in ["gsd_x_m", "gsd_y_m"] {
        let mut columns = batch.columns().to_vec();
        columns[batch.schema().index_of(name).unwrap()] =
            Arc::new(Float64Array::from(vec![f64::NAN; batch.num_rows()]));
        let changed = RecordBatch::try_new(batch.schema(), columns).unwrap();
        let mut writer =
            ArrowWriter::try_new(fs::File::create(&path).unwrap(), batch.schema(), None).unwrap();
        writer.write(&changed).unwrap();
        writer.close().unwrap();
        f.fail("validate-pretrain", "manifest row mismatch");
        fs::write(&path, &original).unwrap();
    }
    let extra = f.0.join("output/pretrain/images/extra.tif");
    fs::write(&extra, b"extra").unwrap();
    f.fail("validate-pretrain", "file set mismatch");
    fs::remove_file(extra).unwrap();
    let stats = f.0.join("output/metadata/stats.json");
    let original_stats = fs::read(&stats).unwrap();
    let mut changed: Value = serde_json::from_slice(&original_stats).unwrap();
    changed["completed_count"] = 99.into();
    fs::write(&stats, serde_json::to_vec(&changed).unwrap()).unwrap();
    f.fail("validate-pretrain", "statistics mismatch");
    fs::write(stats, original_stats).unwrap();
    let plan = f.0.join("work/pretrain-plan.jsonl");
    let original_plan = fs::read(&plan).unwrap();
    fs::write(&plan, b"{}\n").unwrap();
    f.fail("pretrain", "plan hash mismatch");
    fs::write(plan, original_plan).unwrap();
    f.ok("validate-pretrain");
}
#[test]
fn rejects_policy_changes_unregistered_outputs_and_unsupported_configuration() {
    let f = Fixture::new();
    f.image("scene.tif", (16, 16), 4, false, false);
    f.ok("pretrain");
    let path = f.0.join("config.toml");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        original.replace("max_nodata_ratio=0.1", "max_nodata_ratio=0.2"),
    )
    .unwrap();
    f.fail("pretrain", "context mismatch");
    fs::write(&path, original.replace("workers=1", "workers=4")).unwrap();
    f.fail("pretrain", "requires workers=1");
    fs::write(path, original).unwrap();
    f.ok("validate-pretrain");
    let other = Fixture::new();
    other.image("scene.tif", (16, 16), 4, false, false);
    fs::create_dir(other.0.join("output")).unwrap();
    other.fail("pretrain", "unregistered");

    let singular = Fixture::new();
    singular.image("scene.tif", (16, 16), 4, false, false);
    let mut image = Dataset::open_ex(
        singular.0.join("images/scene.tif"),
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_RASTER | GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )
    .unwrap();
    image.set_geo_transform(&[0., 1., 2., 0., 1., 2.]).unwrap();
    image.flush_cache().unwrap();
    drop(image);
    singular.fail("plan-pretrain", "non-invertible GeoTransform");
}
#[test]
#[cfg(unix)]
fn sigkill_releases_locks_and_reuses_completed_image_windows() {
    let f = Fixture::new();
    f.image("scene.tif", (256, 256), 4, false, false);
    let path = f.0.join("config.toml");
    let policy = fs::read_to_string(&path)
        .unwrap()
        .replace("width=8", "width=16")
        .replace("height=8", "height=16");
    fs::write(path, policy).unwrap();
    let mut child = f
        .cli("pretrain")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let images = f.0.join(".output.pretrain-checkpoint/pretrain/images");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let n = fs::read_dir(&images)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        if n >= 5 {
            break;
        }
        assert!(Instant::now() < deadline);
        assert!(child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let kept = snapshot(&images)
        .into_iter()
        .filter(|(p, _, _)| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect::<Vec<_>>();
    f.ok("pretrain");
    f.ok("validate-pretrain");
    for (old, bytes, time) in kept {
        let current =
            f.0.join("output/pretrain/images")
                .join(old.file_name().unwrap());
        assert_eq!(fs::read(&current).unwrap(), bytes);
        assert_eq!(current.metadata().unwrap().modified().unwrap(), time);
    }
}
