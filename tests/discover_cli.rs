use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use gdal::{DriverManager, spatial_ref::SpatialRef};
use serde_json::Value;

static NEXT: AtomicU64 = AtomicU64::new(0);

#[path = "discover_cli/rgb_aliases.rs"]
mod rgb_aliases;

#[path = "discover_cli/float_roundtrip.rs"]
mod float_roundtrip;

#[path = "discover_cli/training_statistics.rs"]
mod training_statistics;

#[path = "discover_cli/gsd.rs"]
mod gsd;

#[cfg(unix)]
#[path = "discover_cli/recovery_matrix.rs"]
mod recovery_matrix;

#[test]
fn dry_run_reports_frozen_plan_without_patch_io_and_leaves_tasks_planned() {
    let fixture = Fixture::with_size(64);
    fixture.configure_small_patches();
    let mut labels = [255, 0, 0].repeat(64 * 64);
    for y in 0..8 {
        for x in 0..8 {
            labels[(y * 64 + x) * 3..(y * 64 + x) * 3 + 3].fill(0);
        }
    }
    fixture.write_label_with_size(64, &labels);
    let output = fixture.run("dry-run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(!fixture.0.join("output").exists());
    assert!(!fixture.0.join(".output.extract-checkpoint").exists());
    assert!(!fixture.0.join(".output.extract-context.json").exists());
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap())
            .unwrap();
    let plan: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/plan.json")).unwrap()).unwrap();
    assert_eq!(report["candidate_count"], 64);
    assert_eq!(report["planned_count"], plan["task_count"]);
    assert_eq!(report["split_counts"], plan["split_counts"]);
    let accepted_pixels = plan["task_count"].as_u64().unwrap() * 64;
    assert_eq!(
        report["rejected_count"],
        64 - plan["task_count"].as_u64().unwrap()
    );
    assert_eq!(
        report["estimated_guard_discard_count"],
        63 - plan["task_count"].as_u64().unwrap()
    );
    assert_eq!(report["rejection_reasons"]["REJECTED_LOW_VALID_RATIO"], 1);
    assert_eq!(
        report["candidate_class_histogram"],
        serde_json::json!([64, 4032])
    );
    assert_eq!(
        report["planned_class_histogram"],
        serde_json::json!([0, accepted_pixels])
    );
    assert_eq!(report["image_nodata_evaluated"], false);
    assert_eq!(
        report["storage_estimate"]["uncompressed_image_pixel_bytes"],
        accepted_pixels * 3 * 2
    );
    assert_eq!(
        report["storage_estimate"]["uncompressed_label_pixel_bytes"],
        accepted_pixels
    );
    assert_eq!(report["estimated_augmented_count"], 0);
    let db = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    for table in ["task_runs", "task_attempts"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM extraction_tasks WHERE status!='PLANNED' OR attempts!=0",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM artifacts WHERE name='plan_stats'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    let bytes = fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap();
    assert!(
        fixture
            .run_with_log("dry-run", Some("off"))
            .status
            .success()
    );
    assert_eq!(
        fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap(),
        bytes
    );
}

#[test]
fn dry_run_reports_guard_filtered_empty_splits_but_normal_plan_and_extract_fail() {
    let fixture = Fixture::with_size(64);
    let policy = fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    fs::write(
        fixture.0.join("config.toml"),
        policy.replace("value = 0.0", "value = 512.0"),
    )
    .unwrap();
    let output = fixture.run("dry-run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap())
            .unwrap();
    assert_eq!(report["candidate_count"], 64);
    assert_eq!(report["planned_count"], 0);
    assert_eq!(report["rejected_count"], 64);
    assert_eq!(report["estimated_guard_discard_count"], 64);
    assert_eq!(
        report["empty_required_splits"],
        serde_json::json!(["train", "val", "test"])
    );
    assert_eq!(
        report["storage_estimate"]["uncompressed_patch_pixel_bytes"],
        0
    );
    assert!(!fixture.run("plan").status.success());
    assert!(!fixture.run("extract").status.success());
    assert!(!fixture.0.join("output").exists());
}

#[test]
fn dry_run_estimates_uint16_label_storage_from_the_actual_class_range() {
    let fixture = Fixture::with_size(64);
    let policy = fixture.configure_small_patches();
    let mapping = (0..=256)
        .map(|id| {
            format!(
                "{{id={id},name=\"c{id}\",rgb=[{},{},0]}}",
                id % 256,
                id / 256
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let start = policy.find("[classes]").unwrap();
    let end = policy.find("[patch]").unwrap();
    fs::write(
        fixture.0.join("config.toml"),
        format!(
            "{}[classes]\nvalid_classes=[\"c256\"]\nmapping=[{mapping}]\n{}",
            &policy[..start],
            &policy[end..]
        ),
    )
    .unwrap();
    fixture.write_label_with_size(64, &[0, 1, 0].repeat(64 * 64));
    let output = fixture.run("dry-run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/metadata/stats.json")).unwrap())
            .unwrap();
    let pixels = report["planned_count"].as_u64().unwrap() * 64;
    assert_eq!(
        report["storage_estimate"]["uncompressed_label_pixel_bytes"],
        pixels * 2
    );
    assert_eq!(report["planned_class_histogram"][256], pixels);
    assert!(!fixture.0.join("output").exists());
}

#[test]
fn checksum_pipeline_rejects_same_stat_image_change_and_refreshes_label_provenance() {
    use gdal::{Dataset, DatasetOptions, GdalOpenFlags, raster::Buffer};
    use uhr_preprocessor::config::{LoadedConfig, source_fingerprint};
    let fixture = Fixture::with_size(64);
    let policy = fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    fs::write(
        fixture.0.join("config.toml"),
        policy.replace("[input]", "[input]\nfingerprint_mode=\"checksum\""),
    )
    .unwrap();
    let path = fixture.0.join("images/scene.tif");
    let mut image = Dataset::open_ex(
        &path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    for i in 1..=3 {
        image.rasterband(i).unwrap().fill(7., None).unwrap();
    }
    image.flush_cache().unwrap();
    drop(image);
    for cmd in ["dry-run", "extract", "validate-base"] {
        let output = fixture.run(cmd);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let config = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    let label = fixture.0.join("labels/scene.png");
    let fast = source_fingerprint(&path, &label).unwrap();
    let strict = config.source_fingerprint(&path, &label).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let good = fixture
        .0
        .join("output")
        .join(&recovery_tasks(&fixture)[0].output_image_path);
    let bytes = fs::read(&good).unwrap();
    let mut image = Dataset::open_ex(
        &path,
        DatasetOptions {
            open_flags: GdalOpenFlags::GDAL_OF_UPDATE | GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    image
        .rasterband(1)
        .unwrap()
        .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![9u16]))
        .unwrap();
    image.flush_cache().unwrap();
    drop(image);
    assert_eq!(fs::metadata(&path).unwrap().len(), metadata.len());
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
        .unwrap();
    assert_eq!(source_fingerprint(&path, &label).unwrap(), fast);
    assert_ne!(config.source_fingerprint(&path, &label).unwrap(), strict);
    assert!(!fixture.run("extract").status.success());
    assert!(!fixture.run("validate-base").status.success());
    assert_eq!(fs::read(&good).unwrap(), bytes);
    let refreshed = fixture.run("prepare-labels");
    assert!(refreshed.status.success());
    assert!(String::from_utf8_lossy(&refreshed.stderr).contains("labels_written=1"));
}

#[test]
fn fingerprint_mode_change_cannot_adopt_metadata_plan_or_registered_output() {
    let fixture = recovery_fixture();
    let original = fs::read_to_string(fixture.0.join("config.toml")).unwrap();
    fs::write(
        fixture.0.join("config.toml"),
        original.replace("[input]", "[input]\nfingerprint_mode=\"checksum\""),
    )
    .unwrap();
    assert!(!fixture.run("extract").status.success());
    assert!(fixture.0.join("output").exists());
    assert!(fixture.run("dry-run").status.success());
    let result = fixture.run("extract");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("RECOVERY_CONTEXT_MISMATCH"));
    assert!(fixture.0.join("output").exists());
}

fn recovery_fixture() -> Fixture {
    let fixture = Fixture::with_size(64);
    fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    for command in ["scan", "plan", "extract", "validate-base"] {
        let output = fixture.run(command);
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fixture
}

fn recovery_tasks(fixture: &Fixture) -> Vec<uhr_preprocessor::split_plan::ExtractionTask> {
    fs::read_to_string(fixture.0.join(".work/extraction_plan.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn recovery_reuses_valid_pairs_repairs_half_and_corrupt_pairs_and_rebuilds_metadata() {
    let fixture = recovery_fixture();
    let tasks = recovery_tasks(&fixture);
    assert!(tasks.len() > 4);
    let plan = fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    let golden: Vec<_> = tasks
        .iter()
        .flat_map(|t| [&t.output_image_path, &t.output_label_path])
        .map(|p| {
            (
                p.clone(),
                fs::read(fixture.0.join("output").join(p)).unwrap(),
            )
        })
        .collect();
    let metadata: Vec<_> = [
        "manifest.parquet",
        "dataset.json",
        "classes.json",
        "split.json",
        "stats.json",
        "training_stats.json",
    ]
    .into_iter()
    .map(|p| {
        (
            p,
            fs::read(fixture.0.join("output/metadata").join(p)).unwrap(),
        )
    })
    .collect();
    let checkpoint = fixture.0.join(".output.extract-checkpoint");
    fs::rename(fixture.0.join("output"), &checkpoint).unwrap();
    let preserved = checkpoint.join(&tasks[0].output_image_path);
    let preserved_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(42);
    fs::File::options()
        .write(true)
        .open(&preserved)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(preserved_time))
        .unwrap();
    fs::remove_file(checkpoint.join(&tasks[1].output_label_path)).unwrap();
    fs::write(checkpoint.join(&tasks[2].output_image_path), b"broken TIFF").unwrap();
    for p in [&tasks[3].output_image_path, &tasks[3].output_label_path] {
        fs::remove_file(checkpoint.join(p)).unwrap();
    }
    let orphan = checkpoint
        .join(&tasks[0].output_image_path)
        .with_file_name(format!(".{}.tif.tmp.tif", tasks[0].patch_id));
    fs::write(&orphan, b"interrupted temporary write").unwrap();
    fs::write(
        checkpoint.join("metadata/manifest.parquet"),
        b"partial manifest",
    )
    .unwrap();
    // Simulate a process interruption after file publication but before DB commit.
    let db = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    let old_run: String = db
        .query_row("SELECT run_id FROM runs WHERE command='extract'", [], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute(
        "UPDATE runs SET status='RUNNING' WHERE run_id=?1",
        [&old_run],
    )
    .unwrap();
    for t in &tasks[..4] {
        db.execute(
            "UPDATE task_runs SET status='RUNNING' WHERE run_id=?1 AND patch_id=?2",
            rusqlite::params![old_run, t.patch_id],
        )
        .unwrap();
        db.execute(
            "UPDATE task_attempts SET status='RUNNING' WHERE run_id=?1 AND patch_id=?2",
            rusqlite::params![old_run, t.patch_id],
        )
        .unwrap();
    }
    db.execute("UPDATE extraction_tasks SET status='RUNNING'", [])
        .unwrap();
    let policy = fs::read_to_string(fixture.0.join("config.toml")).unwrap();
    fs::write(
        fixture.0.join("config.toml"),
        policy + "\n[performance]\nworkers=4\n",
    )
    .unwrap();
    let resumed = fixture.run_with_log("extract", Some("warn"));
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let logs = String::from_utf8_lossy(&resumed.stderr);
    assert!(logs.contains("PROCESS_INTERRUPTED"));
    assert!(logs.contains("RECOVERY_PATCH_INVALID"));
    assert_eq!(
        fs::metadata(fixture.0.join("output").join(&tasks[0].output_image_path))
            .unwrap()
            .modified()
            .unwrap(),
        preserved_time
    );
    for (p, bytes) in golden {
        assert_eq!(fs::read(fixture.0.join("output").join(p)).unwrap(), bytes);
    }
    for (p, bytes) in metadata {
        assert_eq!(
            fs::read(fixture.0.join("output/metadata").join(p)).unwrap(),
            bytes
        );
    }
    assert!(!checkpoint.exists());
    assert!(
        !fixture
            .0
            .join("output")
            .join(orphan.strip_prefix(&checkpoint).unwrap())
            .exists()
    );
    assert_eq!(
        fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
        plan
    );
    assert!(fixture.run("validate-base").status.success());
    let stale: i64 = db
        .query_row(
            "SELECT count(*) FROM task_runs WHERE status='RUNNING'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale, 0);
    let interrupted: i64 = db
        .query_row(
            "SELECT count(*) FROM task_attempts WHERE error_code='PROCESS_INTERRUPTED'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(interrupted, 4);
    assert_eq!(
        db.query_row("SELECT status FROM runs WHERE run_id=?1", [&old_run], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "FAILED"
    );
}

#[test]
fn recovery_verifies_published_pairs_without_rewriting_and_repairs_damage() {
    let fixture = recovery_fixture();
    let tasks = recovery_tasks(&fixture);
    let good = fixture.0.join("output").join(&tasks[0].output_image_path);
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(42);
    fs::File::options()
        .write(true)
        .open(&good)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(when))
        .unwrap();
    assert!(fixture.run("extract").status.success());
    assert_eq!(fs::metadata(&good).unwrap().modified().unwrap(), when);
    fs::write(
        fixture.0.join("output").join(&tasks[1].output_label_path),
        b"broken label",
    )
    .unwrap();
    assert!(fixture.run("extract").status.success());
    assert_eq!(fs::metadata(&good).unwrap().modified().unwrap(), when);
    assert!(fixture.run("validate-base").status.success());
}

#[test]
fn recovery_rejects_changed_sources_policy_or_plan_and_preserves_checkpoint() {
    let fixture = recovery_fixture();
    let checkpoint = fixture.0.join(".output.extract-checkpoint");
    fs::rename(fixture.0.join("output"), &checkpoint).unwrap();
    let task = &recovery_tasks(&fixture)[0];
    let good = fs::read(checkpoint.join(&task.output_image_path)).unwrap();
    let config_path = fixture.0.join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, config.replace("[split]", "[split]\nseed=19")).unwrap();
    // Freeze a valid different plan under the same work directory: it cannot
    // adopt an old output merely because the newly frozen plan hashes validate.
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let result = fixture.run("extract");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("RECOVERY_CONTEXT_MISMATCH"));
    assert_eq!(
        fs::read(checkpoint.join(&task.output_image_path)).unwrap(),
        good
    );
    fs::write(&config_path, &config).unwrap();
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let image = fixture.0.join("images/scene.tif");
    let previous = fs::metadata(&image).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&image)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(previous + std::time::Duration::from_secs(1)))
        .unwrap();
    let result = fixture.run("extract");
    assert!(!result.status.success());
    assert!(checkpoint.exists());
    assert_eq!(
        fs::read(checkpoint.join(&task.output_image_path)).unwrap(),
        good
    );
    assert!(!fixture.0.join("output").exists());
}

#[test]
fn process_locks_reject_concurrent_cli_without_modifying_state_and_release_on_drop() {
    use uhr_preprocessor::{config::LoadedConfig, recovery::ProcessLock};
    let fixture = recovery_fixture();
    let config = LoadedConfig::load(fixture.0.join("config.toml")).unwrap();
    let lock = ProcessLock::workspace(&config).unwrap();
    let result = fixture.run("extract");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("WORKSPACE_LOCKED"));
    assert!(fixture.0.join("output").exists());
    drop(lock);
    let lock = ProcessLock::output(&config).unwrap();
    assert!(!fixture.run("extract").status.success());
    drop(lock);
    assert!(fixture.run("extract").status.success());
}

#[cfg(unix)]
#[test]
fn killed_extraction_releases_locks_and_resumes_verified_files_to_the_golden_dataset() {
    use rusqlite::OptionalExtension;
    use std::{
        process::{Child, Stdio},
        time::{Duration, Instant},
    };
    struct KillGuard(Child);
    impl Drop for KillGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::with_size(256);
    fixture.configure_small_patches();
    fixture.write_label_with_size(256, &[255, 0, 0].repeat(256 * 256));
    for command in ["scan", "plan", "extract"] {
        assert!(fixture.run(command).status.success());
    }
    let golden: Vec<_> = [
        "manifest.parquet",
        "dataset.json",
        "split.json",
        "stats.json",
        "training_stats.json",
    ]
    .into_iter()
    .map(|p| {
        (
            p,
            fs::read(fixture.0.join("output/metadata").join(p)).unwrap(),
        )
    })
    .collect();
    fs::remove_dir_all(fixture.0.join("output")).unwrap();
    let mut child = KillGuard(
        Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
            .args(["extract", "--config"])
            .arg(fixture.0.join("config.toml"))
            .env("OTEL_SDK_DISABLED", "true")
            .env("RUST_LOG", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let db = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    db.busy_timeout(Duration::from_millis(100)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let (run, record) = loop {
        let found:Option<(String,String)>=db.query_row("SELECT t.run_id,t.record_json FROM task_runs t JOIN runs r USING(run_id) WHERE r.status='RUNNING' AND t.status='COMPLETED' LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?))).optional().unwrap();
        if let Some(found) = found {
            break found;
        }
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "extract exited before the interruption gate"
        );
        assert!(
            Instant::now() < deadline,
            "no completed file before interruption timeout"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    let task: uhr_preprocessor::split_plan::ExtractionTask = serde_json::from_str(&record).unwrap();
    let checkpoint = fixture.0.join(".output.extract-checkpoint");
    assert!(checkpoint.exists());
    assert!(!fixture.0.join("output").exists());
    let preserved = checkpoint.join(&task.output_image_path);
    let bytes = fs::read(&preserved).unwrap();
    let when = std::time::UNIX_EPOCH + Duration::from_secs(42);
    fs::File::options()
        .write(true)
        .open(&preserved)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(when))
        .unwrap();
    let resumed = fixture.run("extract");
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let preserved = fixture.0.join("output").join(&task.output_image_path);
    assert_eq!(fs::read(&preserved).unwrap(), bytes);
    assert_eq!(fs::metadata(&preserved).unwrap().modified().unwrap(), when);
    for (p, bytes) in golden {
        assert_eq!(
            fs::read(fixture.0.join("output/metadata").join(p)).unwrap(),
            bytes
        );
    }
    assert_eq!(
        db.query_row("SELECT status FROM runs WHERE run_id=?1", [&run], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "FAILED"
    );
    assert!(fixture.run("validate-base").status.success());
}

#[cfg(unix)]
#[test]
fn recovery_rejects_symlinks_and_unregistered_outputs_without_touching_targets() {
    let fixture = recovery_fixture();
    let checkpoint = fixture.0.join(".output.extract-checkpoint");
    fs::rename(fixture.0.join("output"), &checkpoint).unwrap();
    let outside = fixture.0.join("outside");
    fs::write(&outside, b"do not modify").unwrap();
    std::os::unix::fs::symlink(&outside, checkpoint.join("metadata/evil-link")).unwrap();
    assert!(!fixture.run("extract").status.success());
    assert_eq!(fs::read(&outside).unwrap(), b"do not modify");
    assert!(checkpoint.exists());
    fs::remove_file(checkpoint.join("metadata/evil-link")).unwrap();
    fs::rename(&checkpoint, fixture.0.join("output")).unwrap();
    fs::remove_file(fixture.0.join(".output.extract-context.json")).unwrap();
    let result = fixture.run("extract");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("refusing to overwrite"));
    assert!(fixture.run("validate-base").status.success());
}

#[test]
fn state_ledger_persists_stages_without_duplicates_and_separates_policies() {
    use rusqlite::Connection;
    let fixture = Fixture::with_size(64);
    let policy = fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    for command in ["scan", "plan", "plan", "extract", "validate-base"] {
        let result = fixture.run(command);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let connection = Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    let count = |table: &str| -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    let plan: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/plan.json")).unwrap()).unwrap();
    assert_eq!(count("datasets"), 1);
    assert_eq!(count("scenes"), 1);
    assert_eq!(count("label_cache"), 1);
    assert_eq!(count("candidates"), 64);
    assert_eq!(count("spatial_units"), 4);
    assert_eq!(count("split_assignment"), 4);
    assert_eq!(
        count("extraction_tasks"),
        plan["task_count"].as_i64().unwrap()
    );
    assert_eq!(count("runs"), 5);
    assert_eq!(count("stages"), 5);
    assert_eq!(count("errors"), 0);
    let unfinished: i64 = connection
        .query_row(
            "SELECT count(*) FROM runs WHERE status!='COMPLETED'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unfinished, 0);
    let completed: i64 = connection
        .query_row(
            "SELECT count(*) FROM extraction_tasks WHERE status='COMPLETED' AND attempts=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(completed, count("extraction_tasks"));
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let mut refs = connection
        .prepare("SELECT path,sha256,size_bytes FROM artifacts")
        .unwrap();
    let rows = refs
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .unwrap();
    use sha2::{Digest, Sha256};
    for row in rows {
        let (path, sha, size) = row.unwrap();
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len() as i64, size);
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), sha);
    }
    drop(refs);
    fs::write(
        fixture.0.join("config.toml"),
        policy + "\n[performance]\nworkers = 2\n",
    )
    .unwrap();
    assert!(fixture.run("plan").status.success());
    assert_eq!(count("datasets"), 1);
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM extraction_tasks WHERE status='COMPLETED'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        count("extraction_tasks")
    );
    let original = fs::read_to_string(fixture.0.join("config.toml")).unwrap();
    fs::write(
        fixture.0.join("config.toml"),
        original.replace("[split]", "[split]\nseed = 19"),
    )
    .unwrap();
    assert!(fixture.run("scan").status.success());
    assert_eq!(count("datasets"), 2);
    assert_eq!(count("candidates"), 128);
    fs::write(fixture.0.join("labels/scene.png"), b"corrupt PNG").unwrap();
    assert!(!fixture.run("discover").status.success());
    assert_eq!(count("errors"), 1);
    let error_stage: String = connection
        .query_row("SELECT stage FROM errors", [], |r| r.get(0))
        .unwrap();
    assert_eq!(error_stage, "discover");
}

#[test]
fn state_snapshot_rolls_back_on_late_foreign_key_failure() {
    use rusqlite::Connection;
    use sha2::{Digest, Sha256};
    use uhr_preprocessor::{config::LoadedConfig, discovery::discover, state_store::StateStore};
    let fixture = Fixture::with_size(64);
    fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    assert!(fixture.run("scan").status.success());
    let config_path = fixture.0.join("config.toml");
    let config = LoadedConfig::load(&config_path).unwrap();
    let catalogue = discover(&config).unwrap();
    let mut store = StateStore::open(&config.work_root.join("state.sqlite")).unwrap();
    store
        .begin_run("rollback-test", "scan", &config, &config_path)
        .unwrap();
    store.catalogue("rollback-test", &catalogue).unwrap();
    let candidates = config.work_root.join("candidates.jsonl");
    let mut bytes = fs::read_to_string(&candidates).unwrap();
    let mut bad: Value = serde_json::from_str(bytes.lines().next().unwrap()).unwrap();
    bad["candidate_id"] = "invalid-late-candidate".into();
    bad["scene_id"] = "missing-scene".into();
    bytes.push_str(&format!("{bad}\n"));
    fs::write(&candidates, &bytes).unwrap();
    let scan_path = config.work_root.join("scan.json");
    let mut scan: Value = serde_json::from_slice(&fs::read(&scan_path).unwrap()).unwrap();
    scan["candidate_count"] = 65.into();
    scan["accepted_candidate_count"] = 65.into();
    scan["candidates_sha256"] = format!("{:x}", Sha256::digest(bytes.as_bytes())).into();
    fs::write(scan_path, serde_json::to_vec(&scan).unwrap()).unwrap();
    let error = store
        .record_stage("rollback-test", "scan", &config, &catalogue, &scan)
        .unwrap_err()
        .to_string();
    assert!(error.contains("FOREIGN KEY"), "{error}");
    store
        .finish_run("rollback-test", "state-snapshot", &Err(error))
        .unwrap();
    let connection = Connection::open(config.work_root.join("state.sqlite")).unwrap();
    let rows: i64 = connection
        .query_row("SELECT count(*) FROM candidates", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 64);
    for table in ["artifacts", "stages"] {
        let rows: i64 = connection
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE run_id='rollback-test'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }
    let status: String = connection
        .query_row(
            "SELECT status FROM runs WHERE run_id='rollback-test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "FAILED");
}

#[test]
fn unknown_state_schema_is_rejected_without_overwriting_database() {
    let fixture = Fixture::new();
    let db = fixture.0.join(".work/state.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("CREATE TABLE unrelated(value TEXT); INSERT INTO unrelated VALUES('keep'); PRAGMA user_version=99;").unwrap();
    let output = fixture.run("discover");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("STATE_OPEN_FAILED"));
    let saved: String = connection
        .query_row("SELECT value FROM unrelated", [], |r| r.get(0))
        .unwrap();
    assert_eq!(saved, "keep");
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 99);
    assert!(!fixture.0.join(".work/scenes.json").exists());
}

struct Fixture(PathBuf);

#[test]
fn task_attempts_persist_retries_skips_abort_and_reject_illegal_transitions() {
    use uhr_preprocessor::{config::LoadedConfig, discovery::discover, state_store::StateStore};
    let fixture = Fixture::with_size(64);
    fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let path = fixture.0.join("config.toml");
    let config = LoadedConfig::load(&path).unwrap();
    let mut store = StateStore::open(&config.work_root.join("state.sqlite")).unwrap();
    store
        .begin_run("attempt-test", "extract", &config, &path)
        .unwrap();
    store
        .catalogue("attempt-test", &discover(&config).unwrap())
        .unwrap();
    let ledger = store.task_ledger("attempt-test", &config).unwrap();
    let plan = fs::read_to_string(config.work_root.join("extraction_plan.jsonl")).unwrap();
    let ids: Vec<String> = plan
        .lines()
        .take(3)
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["patch_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    ledger.begin_attempt(&ids[0], 1).unwrap();
    ledger
        .finish_attempt(&ids[0], 1, Err(("PATCH_IO_FAILED", "temporary read")))
        .unwrap();
    ledger.begin_attempt(&ids[0], 2).unwrap();
    ledger.finish_attempt(&ids[0], 2, Ok(false)).unwrap();
    assert!(ledger.begin_attempt(&ids[0], 3).is_err());
    ledger.begin_attempt(&ids[1], 1).unwrap();
    ledger.finish_attempt(&ids[1], 1, Ok(true)).unwrap();
    ledger.begin_attempt(&ids[2], 1).unwrap();
    ledger
        .finish_attempt(&ids[2], 1, Err(("PATCH_IO_FAILED", "write failed")))
        .unwrap();
    let connection = rusqlite::Connection::open(config.work_root.join("state.sqlite")).unwrap();
    let status = |id: &str| {
        connection
            .query_row(
                "SELECT status,attempts FROM task_runs WHERE run_id='attempt-test' AND patch_id=?1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(status(&ids[0]), ("COMPLETED".into(), 2));
    assert_eq!(status(&ids[1]), ("SKIPPED".into(), 1));
    ledger.abort("dataset discarded").unwrap();
    assert_eq!(status(&ids[0]), ("FAILED".into(), 2));
    assert_eq!(status(&ids[1]), ("SKIPPED".into(), 1));
    let attempts: i64 = connection
        .query_row(
            "SELECT count(*) FROM task_attempts WHERE run_id='attempt-test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 4);
    let global: String = connection
        .query_row(
            "SELECT status FROM extraction_tasks WHERE patch_id=?1",
            [&ids[0]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(global, "FAILED");
    let assignment = fs::read(config.work_root.join("plan.json")).unwrap();
    store
        .finish_run("attempt-test", "extract", &Err("dataset discarded".into()))
        .unwrap();
    assert_eq!(
        fs::read(config.work_root.join("plan.json")).unwrap(),
        assignment
    );
}

#[test]
fn schema_v1_upgrades_transactionally_without_losing_records() {
    let fixture = Fixture::new();
    let path = fixture.0.join(".work/state.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(include_str!("../src/state_schema.sql"))
        .unwrap();
    connection.execute_batch("PRAGMA application_id=0x55485250; PRAGMA user_version=1; INSERT INTO datasets VALUES('old','keep','[]');").unwrap();
    drop(connection);
    for _ in 0..2 {
        drop(uhr_preprocessor::state_store::StateStore::open(&path).unwrap());
    }
    let connection = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT config_hash FROM datasets WHERE dataset_id='old'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "keep"
    );
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM task_runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn persistent_patch_read_error_exhausts_retries_and_discards_dataset() {
    use gdal::Metadata;
    use std::io::{Seek, SeekFrom, Write};

    let fixture = Fixture::with_size(64);
    let policy = fixture.configure_small_patches();
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    fs::write(
        fixture.0.join("config.toml"),
        format!("{policy}\n[execution]\nmax_retries=1\nretry_delay_ms=0\n"),
    )
    .unwrap();
    let path = fixture.0.join("images/scene.tif");
    let mut image = DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type_with_options::<u16, _>(
            &path,
            64,
            64,
            3,
            &gdal::raster::RasterCreationOptions::from_iter(["COMPRESS=DEFLATE"]),
        )
        .unwrap();
    image
        .set_geo_transform(&[500000., 1., 0., 1000000., 0., -1.])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    for index in 1..=3 {
        image.rasterband(index).unwrap().fill(7., None).unwrap();
    }
    image.flush_cache().unwrap();
    let offset: u64 = image
        .rasterband(1)
        .unwrap()
        .metadata_item("BLOCK_OFFSET_0_0", "TIFF")
        .unwrap()
        .parse()
        .unwrap();
    drop(image);
    // Corrupt compressed pixels while keeping TIFF metadata readable for planning.
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[0xff, 0xff]).unwrap();
    drop(file);
    assert!(fixture.run("dry-run").status.success());
    assert!(!fixture.0.join("output").exists());
    let output = fixture.run_with_log("extract", Some("warn"));
    assert_eq!(output.status.code(), Some(1));
    let logs = String::from_utf8_lossy(&output.stderr);
    assert!(logs.contains("PATCH_IO_RETRY"), "{logs}");
    assert!(logs.contains("PATCH_IO_EXHAUSTED"), "{logs}");
    assert!(!fixture.0.join("output").exists());
    assert!(!fs::read_dir(&fixture.0).unwrap().any(|p| {
        p.unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".extract-")
    }));
    let connection = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    let failed: i64 = connection
        .query_row(
            "SELECT count(*) FROM task_runs WHERE status='FAILED' AND attempts=2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(failed > 0);
    let successes: i64 = connection
        .query_row(
            "SELECT count(*) FROM task_runs WHERE status IN ('COMPLETED','RUNNING')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successes, 0);
    let attempts: i64 = connection
        .query_row("SELECT max(attempt) FROM task_attempts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(attempts, 2);
}

impl Fixture {
    fn new() -> Self {
        Self::with_size(16)
    }

    fn with_size(size: usize) -> Self {
        let path = std::env::temp_dir().join(format!(
            "uhr-discover-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("images")).unwrap();
        fs::create_dir_all(path.join("labels")).unwrap();
        let image_path = path.join("images/scene.tif");
        let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut image = driver
            .create_with_band_type::<u16, _>(&image_path, size, size, 3)
            .unwrap();
        image
            .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
            .unwrap();
        image
            .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
            .unwrap();
        drop(image);
        let label_path = path.join("labels/scene.png");
        let mut encoder = png::Encoder::new(
            fs::File::create(label_path).unwrap(),
            size as u32,
            size as u32,
        );
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&vec![0; size * size * 3])
            .unwrap();
        fs::write(path.join("config.toml"), r#"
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
root = "output"
"#).unwrap();
        Self(path)
    }

    fn run(&self, command: &str) -> std::process::Output {
        self.run_with_log(command, None)
    }

    fn run_with_log(&self, command: &str, filter: Option<&str>) -> std::process::Output {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"));
        cli.args([command, "--config"])
            .arg(self.0.join("config.toml"))
            .env_remove("RUST_LOG")
            .env("OTEL_SDK_DISABLED", "true");
        if let Some(filter) = filter {
            cli.env("RUST_LOG", filter);
        }
        cli.output().unwrap()
    }

    fn write_label(&self, data: &[u8]) {
        self.write_label_with_size(16, data);
    }

    fn write_label_with_size(&self, size: u32, data: &[u8]) {
        let path = self.0.join("labels/scene.png");
        let mut encoder = png::Encoder::new(fs::File::create(path).unwrap(), size, size);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(data)
            .unwrap();
    }

    fn configure_small_patches(&self) -> String {
        let path = self.0.join("config.toml");
        let policy = fs::read_to_string(&path)
            .unwrap()
            .replace(
                "[patch]\nmin_valid_ratio = 0.2",
                "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
            )
            .replace(
                "[spatial]\n",
                "[spatial]\nunit_width = 32\nunit_height = 32\n",
            )
            .replace("value = 10.0", "value = 0.0");
        fs::write(path, &policy).unwrap();
        policy
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn diagnostic_filters_control_all_output_and_preserve_configuration_identity() {
    fn logged_hash(logs: &str) -> &str {
        logs.split("config_hash=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
    }
    let fixture = Fixture::new();
    let baseline = fixture.run("check-config");
    assert!(baseline.status.success());
    assert!(baseline.stdout.is_empty());
    let logs = String::from_utf8_lossy(&baseline.stderr);
    let hash = logged_hash(&logs).to_owned();
    assert_eq!(hash.len(), 64);
    assert!(logs.contains("INFO"));
    assert!(logs.contains("run_id="));
    assert!(logs.contains("worker_id="));
    assert!(logs.contains("stage=\"config\""));
    assert!(!logs.contains("DEBUG"));
    assert!(!logs.contains('\x1b'));
    for filter in ["info", "debug", "warn", "error", "off"] {
        let output = fixture.run_with_log("check-config", Some(filter));
        assert!(output.status.success(), "filter={filter}");
        assert!(output.stdout.is_empty(), "filter={filter}");
        let logs = String::from_utf8_lossy(&output.stderr);
        if matches!(filter, "info" | "debug") {
            assert_eq!(logged_hash(&logs), hash);
            assert!(logs.contains("configuration validated"));
        }
        if filter == "debug" {
            assert!(logs.contains("DEBUG"));
            assert!(logs.contains("configuration loaded"));
        } else if matches!(filter, "warn" | "error" | "off") {
            assert!(logs.is_empty(), "filter={filter}: {logs}");
        }
    }
    let invalid = fixture.run_with_log("check-config", Some("uhr_preprocessor=not-a-level"));
    assert!(invalid.status.success());
    assert!(invalid.stdout.is_empty());
    let warning = String::from_utf8_lossy(&invalid.stderr);
    assert_eq!(logged_hash(&warning), hash);
    assert!(warning.contains("WARN"));
    assert!(warning.contains("LOG_FILTER_INVALID"));
    assert!(warning.contains("run_id="));
}

#[test]
fn scene_errors_keep_context_under_error_only_filter() {
    let fixture = Fixture::new();
    fixture.write_label(&[9, 8, 7].repeat(16 * 16));
    let output = fixture.run_with_log("prepare-labels", Some("error"));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let logs = String::from_utf8_lossy(&output.stderr);
    let contextual = logs
        .lines()
        .find(|line| line.contains("LABEL_SCENE_FAILED"))
        .unwrap();
    for field in [
        "run_id=",
        "stage=\"prepare-labels\"",
        "scene_id=scene",
        "worker_id=",
        "unknown RGB",
    ] {
        assert!(contextual.contains(field), "missing {field}: {contextual}");
    }
    assert!(!logs.contains("INFO"));
    assert!(!logs.contains("DEBUG"));
}

#[test]
fn discover_cli_publishes_catalogue_only_on_success() {
    let fixture = Fixture::new();
    let output = fixture.run("discover");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let catalogue_path = fixture.0.join(".work/scenes.json");
    let initial = fs::read(&catalogue_path).unwrap();
    let json: Value = serde_json::from_slice(&initial).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["scenes"][0]["scene_id"], "scene");
    assert_eq!(json["scenes"][0]["bands"].as_array().unwrap().len(), 3);
    assert_eq!(json["scenes"][0]["footprint"]["bbox"]["min_x"], 500_000.0);

    fs::write(fixture.0.join("labels/scene.png"), b"corrupt PNG").unwrap();
    let failed = fixture.run("discover");
    assert!(!failed.status.success());
    assert_eq!(fs::read(&catalogue_path).unwrap(), initial);
}

#[test]
fn prepare_labels_preserves_pixels_and_reuses_only_matching_cache() {
    let fixture = Fixture::new();
    let mut pixels = vec![0; 16 * 16 * 3];
    for y in 0..16 {
        for x in 0..16 {
            if (x + y) % 2 == 0 {
                pixels[(y * 16 + x) * 3] = 255;
            }
        }
    }
    fixture.write_label(&pixels);
    let first = fixture.run("prepare-labels");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(first.stdout.is_empty());
    assert!(String::from_utf8_lossy(&first.stderr).contains("labels_written=1"));
    let cache_path = fixture.0.join(".work/labels/scene.class.tif");
    let cache = gdal::Dataset::open(&cache_path).unwrap();
    assert_eq!(cache.raster_count(), 1);
    assert_eq!(
        cache.rasterband(1).unwrap().band_type(),
        gdal::raster::GdalDataType::UInt8
    );
    assert_eq!(
        cache.geo_transform().unwrap(),
        [500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0]
    );
    assert_eq!(cache.spatial_ref().unwrap().auth_code().unwrap(), 32633);
    let values = cache
        .rasterband(1)
        .unwrap()
        .read_as::<u8>((0, 0), (16, 16), (16, 16), None)
        .unwrap();
    for y in 0..16 {
        for x in 0..16 {
            assert_eq!(values.data()[y * 16 + x], u8::from((x + y) % 2 == 0));
        }
    }
    drop(cache);
    let second = fixture.run("prepare-labels");
    assert!(second.status.success());
    assert!(second.stdout.is_empty());
    assert!(String::from_utf8_lossy(&second.stderr).contains("labels_reused=1"));

    pixels[0..3].copy_from_slice(&[0, 0, 255]);
    fixture.write_label(&pixels);
    let failed = fixture.run("prepare-labels");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("unknown RGB"));
    assert!(cache_path.exists());
    pixels[0..3].copy_from_slice(&[0, 0, 0]);
    fixture.write_label(&pixels);
    let refreshed = fixture.run("prepare-labels");
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    assert!(refreshed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refreshed.stderr).contains("labels_written=1"));
}

#[test]
fn prepare_labels_decodes_adam7_rows_without_full_image_buffer() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("labels/scene.png"),
        include_bytes!("fixtures/interlaced_checkerboard_16x16.png"),
    )
    .unwrap();
    let result = fixture.run("prepare-labels");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let cache = gdal::Dataset::open(fixture.0.join(".work/labels/scene.class.tif")).unwrap();
    let values = cache
        .rasterband(1)
        .unwrap()
        .read_as::<u8>((0, 0), (16, 16), (16, 16), None)
        .unwrap();
    for y in 0..16 {
        for x in 0..16 {
            assert_eq!(values.data()[y * 16 + x], u8::from((x + y) % 2 == 0));
        }
    }
}

#[test]
fn prepare_labels_uses_uint16_for_class_256() {
    let fixture = Fixture::new();
    let config_path = fixture.0.join("config.toml");
    let original = fs::read_to_string(&config_path).unwrap();
    let mut mapping =
        String::from("mapping = [{ id = 0, name = \"background\", rgb = [0, 0, 0] },\n");
    for id in 1..256 {
        mapping.push_str(&format!(
            "{{ id = {id}, name = \"class_{id}\", rgb = [{id}, 0, 0] }},\n"
        ));
    }
    mapping
        .push_str("{ id = 256, name = \"target\", rgb = [0, 1, 0], rgb_aliases = [[0, 2, 0]] }]\n");
    let start = original.find("mapping = ").unwrap();
    let end = original[start..].find("\n[patch]").unwrap() + start;
    let replacement = format!("{}{}{}", &original[..start], mapping, &original[end..]);
    fs::write(&config_path, replacement).unwrap();
    let mut pixels = vec![0; 16 * 16 * 3];
    pixels[0..3].copy_from_slice(&[0, 1, 0]);
    pixels[3..6].copy_from_slice(&[0, 2, 0]);
    fixture.write_label(&pixels);
    let result = fixture.run("prepare-labels");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let cache = gdal::Dataset::open(fixture.0.join(".work/labels/scene.class.tif")).unwrap();
    assert_eq!(
        cache.rasterband(1).unwrap().band_type(),
        gdal::raster::GdalDataType::UInt16
    );
    let values = cache
        .rasterband(1)
        .unwrap()
        .read_as::<u16>((0, 0), (16, 16), (16, 16), None)
        .unwrap();
    assert_eq!(&values.data()[0..2], &[256, 256]);
    assert!(values.data()[2..].iter().all(|value| *value == 0));
}

#[test]
fn broken_png_does_not_publish_cache() {
    let fixture = Fixture::new();
    let path = fixture.0.join("labels/scene.png");
    let mut bytes = fs::read(&path).unwrap();
    bytes.truncate(bytes.len() / 2);
    fs::write(&path, bytes).unwrap();
    let result = fixture.run("prepare-labels");
    assert!(!result.status.success());
    assert!(!fixture.0.join(".work/labels/scene.class.tif").exists());
    assert!(!fixture.0.join(".work/labels/scene.class.json").exists());
}

#[test]
fn scan_streams_candidates_with_exact_threshold_and_stable_units() {
    let fixture = Fixture::new();
    let mut pixels = vec![0; 16 * 16 * 3];
    for y in 0..16 {
        for x in 0..16 {
            if (x + y) % 2 == 0 {
                pixels[(y * 16 + x) * 3] = 255;
            }
        }
    }
    fixture.write_label(&pixels);
    let config_path = fixture.0.join("config.toml");
    let original = fs::read_to_string(&config_path).unwrap();
    let configured = original
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 4\nheight = 4\nstride_x = 4\nstride_y = 4\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 8\nunit_height = 8\n",
        );
    fs::write(&config_path, &configured).unwrap();
    let first = fixture.run("scan");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let summary_path = fixture.0.join(".work/scan.json");
    let candidates_path = fixture.0.join(".work/candidates.jsonl");
    let units_path = fixture.0.join(".work/spatial_units.jsonl");
    let summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(summary["candidate_count"], 16);
    assert_eq!(summary["accepted_candidate_count"], 16);
    assert_eq!(summary["unit_count"], 4);
    let candidates = fs::read(&candidates_path).unwrap();
    let units = fs::read(&units_path).unwrap();
    let records: Vec<Value> = candidates
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(records.len(), 16);
    assert!(
        records
            .iter()
            .all(|record| record["valid_ratio"] == 0.5 && record["status"] == "ACCEPTED")
    );
    assert!(
        records
            .iter()
            .all(|record| record["class_histogram"] == serde_json::json!([8, 8]))
    );
    assert_eq!(records[0]["pixel_x"], 0);
    assert_eq!(records[0]["pixel_y"], 0);
    let unit_records: Vec<Value> = units
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert!(
        unit_records
            .iter()
            .all(|unit| unit["accepted_candidate_count"] == 4
                && unit["class_histogram"] == serde_json::json!([32, 32]))
    );
    let second = fixture.run_with_log("scan", Some("debug"));
    assert!(second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("candidate inspected"));
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(fs::read(&candidates_path).unwrap(), candidates);
    assert_eq!(fs::read(&units_path).unwrap(), units);

    fs::write(
        &config_path,
        configured.replace("min_valid_ratio = 0.5", "min_valid_ratio = 0.5001"),
    )
    .unwrap();
    let rejected = fixture.run("scan");
    assert!(rejected.status.success());
    let rejected_summary: Value =
        serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(rejected_summary["accepted_candidate_count"], 0);
    let rejected_record: Value = serde_json::from_slice(
        fs::read(&candidates_path)
            .unwrap()
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        rejected_record["class_histogram"],
        serde_json::json!([8, 8])
    );
    assert_eq!(rejected_record["status"], "REJECTED_LOW_VALID_RATIO");

    let partial = original
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 6\nheight = 6\nstride_x = 6\nstride_y = 6\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 12\nunit_height = 12\n",
        );
    fs::write(&config_path, partial).unwrap();
    let partial_result = fixture.run("scan");
    assert!(
        partial_result.status.success(),
        "{}",
        String::from_utf8_lossy(&partial_result.stderr)
    );
    let partial_summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(partial_summary["candidate_count"], 4);
    assert_eq!(partial_summary["unit_count"], 1);

    fs::write(&config_path, &configured).unwrap();
    fixture.write_label(&[255, 0, 0].repeat(16 * 16));
    let full = fixture.run("scan");
    assert!(full.status.success());
    let full_summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(full_summary["accepted_candidate_count"], 16);
    fixture.write_label(&vec![0; 16 * 16 * 3]);
    let empty = fixture.run("scan");
    assert!(empty.status.success());
    let empty_summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    assert_eq!(empty_summary["accepted_candidate_count"], 0);
}

#[test]
fn plan_is_deterministic_and_rejects_cross_split_boundaries() {
    let fixture = Fixture::with_size(128);
    fixture.write_label_with_size(128, &[255, 0, 0].repeat(128 * 128));
    let config_path = fixture.0.join("config.toml");
    let original = fs::read_to_string(&config_path).unwrap();
    let configured = original
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 4\nheight = 4\nstride_x = 4\nstride_y = 4\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 16\nunit_height = 16\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, &configured).unwrap();
    assert!(fixture.run("scan").status.success());
    let first = fixture.run("plan");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let work = fixture.0.join(".work");
    let plan_bytes = fs::read(work.join("extraction_plan.jsonl")).unwrap();
    let rejection_bytes = fs::read(work.join("plan_rejections.jsonl")).unwrap();
    let summary: Value =
        serde_json::from_slice(&fs::read(work.join("plan.json")).unwrap()).unwrap();
    assert_eq!(summary["assignments"].as_array().unwrap().len(), 64);
    assert_eq!(
        summary["task_count"].as_u64().unwrap() + summary["rejected_count"].as_u64().unwrap(),
        1024
    );
    assert!(
        summary["split_counts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|count| count.as_u64().unwrap() > 0)
    );
    assert!(String::from_utf8_lossy(&rejection_bytes).contains("REJECTED_CROSS_SPLIT_BOUNDARY"));
    let tasks: Vec<Value> = plan_bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(
        tasks.len(),
        summary["task_count"].as_u64().unwrap() as usize
    );
    assert!(tasks.iter().all(|task| {
        task["output_image_path"]
            .as_str()
            .unwrap()
            .ends_with(".tif")
    }));
    for _ in 0..2 {
        assert!(fixture.run("plan").status.success());
        assert_eq!(
            fs::read(work.join("extraction_plan.jsonl")).unwrap(),
            plan_bytes
        );
        assert_eq!(
            fs::read(work.join("plan_rejections.jsonl")).unwrap(),
            rejection_bytes
        );
    }
    fs::write(
        &config_path,
        configured.replace("value = 0.0", "value = 4.5"),
    )
    .unwrap();
    assert!(fixture.run("scan").status.success());
    let guarded = fixture.run("plan");
    assert!(
        guarded.status.success(),
        "{}",
        String::from_utf8_lossy(&guarded.stderr)
    );
    let guarded_summary: Value =
        serde_json::from_slice(&fs::read(work.join("plan.json")).unwrap()).unwrap();
    assert!(
        guarded_summary["task_count"].as_u64().unwrap() < summary["task_count"].as_u64().unwrap()
    );
    assert!(
        String::from_utf8_lossy(&fs::read(work.join("plan_rejections.jsonl")).unwrap())
            .contains("REJECTED_GUARD_BAND")
    );

    fs::write(
        &config_path,
        configured.replace("value = 0.0", "value = 100.0"),
    )
    .unwrap();
    assert!(fixture.run("scan").status.success());
    let no_safe_patch = fixture.run("plan");
    assert!(!no_safe_patch.status.success());
    assert!(String::from_utf8_lossy(&no_safe_patch.stderr).contains("no usable patches"));

    fs::write(
        &config_path,
        configured.replace("unit = \"meters\"", "unit = \"pixels\""),
    )
    .unwrap();
    assert!(fixture.run("scan").status.success());
    let pixel_guard = fixture.run("plan");
    assert!(
        pixel_guard.status.success(),
        "{}",
        String::from_utf8_lossy(&pixel_guard.stderr)
    );

    fs::write(&config_path, &configured).unwrap();
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let mut tampered = fs::read(work.join("candidates.jsonl")).unwrap();
    tampered.extend_from_slice(b"{}\n");
    fs::write(work.join("candidates.jsonl"), tampered).unwrap();
    let failed = fixture.run("plan");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("hash mismatch"));
    assert_eq!(
        fs::read(work.join("extraction_plan.jsonl")).unwrap(),
        plan_bytes
    );
}

#[test]
fn extract_writes_verified_pixels_nodata_rejections_and_parquet_manifest() {
    use arrow_array::{Array, Float64Array, StringArray, UInt32Array};
    use gdal::raster::Buffer;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let config_path = fixture.0.join("config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 32\nunit_height = 32\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, config).unwrap();

    let source_path = fixture.0.join("images/scene.tif");
    let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
    let mut source = driver
        .create_with_band_type::<u16, _>(&source_path, 64, 64, 3)
        .unwrap();
    source
        .set_geo_transform(&[500_000.0, 1.0, 0.125, 1_000_000.0, 0.25, -1.0])
        .unwrap();
    source
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    for index in 1..=3 {
        let mut pixels = vec![index as u16 * 1000 + 7; 64 * 64];
        if index == 1 {
            for y in 0..8 {
                for x in 0..8 {
                    pixels[y * 64 + x] = 0;
                }
            }
        }
        let mut band = source.rasterband(index).unwrap();
        band.write((0, 0), (64, 64), &mut Buffer::new((64, 64), pixels))
            .unwrap();
        if index == 1 {
            band.set_no_data_value(Some(0.0)).unwrap();
        }
    }
    drop(source);
    assert!(fixture.run("scan").status.success());
    let planned = fixture.run("plan");
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let plan_path = fixture.0.join(".work/extraction_plan.jsonl");
    let plan_bytes = fs::read(&plan_path).unwrap();
    let mut altered = plan_bytes.clone();
    altered.extend_from_slice(b"{}\n");
    fs::write(&plan_path, altered).unwrap();
    let tampered = fixture.run("extract");
    assert!(!tampered.status.success());
    assert!(String::from_utf8_lossy(&tampered.stderr).contains("hash mismatch"));
    assert!(!fixture.0.join("output").exists());
    fs::write(&plan_path, plan_bytes).unwrap();
    let output = fixture.run("extract");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let validated = fixture.run("validate-base");
    assert!(
        validated.status.success(),
        "{}",
        String::from_utf8_lossy(&validated.stderr)
    );
    let root = fixture.0.join("output");
    let stats: Value =
        serde_json::from_slice(&fs::read(root.join("metadata/stats.json")).unwrap()).unwrap();
    assert_eq!(stats["rejected_nodata_count"], 1);
    assert!(stats["completed_count"].as_u64().unwrap() > 0);
    let parquet = fs::File::open(root.join("metadata/manifest.parquet")).unwrap();
    let reader = ParquetRecordBatchReaderBuilder::try_new(parquet)
        .unwrap()
        .build()
        .unwrap();
    let mut completed = 0;
    let mut rejected = 0;
    let mut first_completed_path = None;
    let source = gdal::Dataset::open(&source_path).unwrap();
    for batch in reader {
        let batch = batch.unwrap();
        let status = batch
            .column_by_name("status")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let x = batch
            .column_by_name("pixel_x")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        let y = batch
            .column_by_name("pixel_y")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt32Array>()
            .unwrap();
        let image_path = batch
            .column_by_name("image_path")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let nodata = batch
            .column_by_name("image_nodata_ratio")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        for i in 0..batch.num_rows() {
            if status.value(i) == "REJECTED" {
                rejected += 1;
                assert_eq!((x.value(i), y.value(i)), (0, 0));
                assert_eq!(nodata.value(i), 1.0);
                assert!(
                    image_path.is_null(i),
                    "status={} path={} schema={:?}",
                    status.value(i),
                    image_path.value(i),
                    batch.schema()
                );
            } else {
                completed += 1;
                if first_completed_path.is_none() {
                    first_completed_path = Some(root.join(image_path.value(i)));
                }
                let patch = gdal::Dataset::open(root.join(image_path.value(i))).unwrap();
                assert_eq!(patch.raster_size(), (8, 8));
                assert_eq!(patch.raster_count(), 3);
                assert_eq!(
                    patch.rasterband(1).unwrap().band_type(),
                    gdal::raster::GdalDataType::UInt16
                );
                let original = source
                    .rasterband(2)
                    .unwrap()
                    .read_as::<u16>(
                        (x.value(i) as isize, y.value(i) as isize),
                        (8, 8),
                        (8, 8),
                        None,
                    )
                    .unwrap();
                let actual = patch
                    .rasterband(2)
                    .unwrap()
                    .read_as::<u16>((0, 0), (8, 8), (8, 8), None)
                    .unwrap();
                assert_eq!(original.data(), actual.data());
            }
        }
    }
    assert_eq!(completed as u64, stats["completed_count"].as_u64().unwrap());
    assert_eq!(rejected, 1);
    let repeated = fixture.run("extract");
    assert!(
        repeated.status.success(),
        "{}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    let patch_path = first_completed_path.unwrap();
    let mut patch = gdal::Dataset::open_ex(
        &patch_path,
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    patch
        .rasterband(2)
        .unwrap()
        .write((0, 0), (1, 1), &mut Buffer::new((1, 1), vec![9999u16]))
        .unwrap();
    patch.flush_cache().unwrap();
    drop(patch);
    let altered = fixture.run_with_log("validate-base", Some("error"));
    assert_eq!(altered.status.code(), Some(1));
    let error_logs = String::from_utf8_lossy(&altered.stderr);
    let patch_error = error_logs
        .lines()
        .find(|line| line.contains("VALIDATION_PATCH_FAILED"))
        .unwrap();
    for field in [
        "run_id=",
        "stage=\"validate-base\"",
        "scene_id=scene",
        "patch_id=",
        "image pixel mismatch",
    ] {
        assert!(
            patch_error.contains(field),
            "missing {field}: {patch_error}"
        );
    }
    assert!(!error_logs.contains("INFO"));
    fs::remove_file(&patch_path).unwrap();
    let missing = fixture.run("validate-base");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("open image patch"));
}

#[test]
fn extract_preserves_common_image_dtypes_and_source_block_layouts() {
    use gdal::raster::{Buffer, GdalType, RasterCreationOptions};
    fn check<T: GdalType + Copy + PartialEq + std::fmt::Debug>(value: T, tiled: bool) {
        let fixture = Fixture::with_size(64);
        fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
        let config_path = fixture.0.join("config.toml");
        let config = fs::read_to_string(&config_path)
            .unwrap()
            .replace(
                "[patch]\nmin_valid_ratio = 0.2",
                "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
            )
            .replace(
                "[spatial]\n",
                "[spatial]\nunit_width = 32\nunit_height = 32\n",
            )
            .replace("value = 10.0", "value = 0.0");
        fs::write(&config_path, config).unwrap();
        let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
        let opts = if tiled {
            RasterCreationOptions::from_iter(["TILED=YES", "BLOCKXSIZE=16", "BLOCKYSIZE=16"])
        } else {
            RasterCreationOptions::from_iter(["TILED=NO"])
        };
        let mut source = driver
            .create_with_band_type_with_options::<T, _>(
                fixture.0.join("images/scene.tif"),
                64,
                64,
                2,
                &opts,
            )
            .unwrap();
        source
            .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
            .unwrap();
        source
            .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
            .unwrap();
        for index in 1..=2 {
            source
                .rasterband(index)
                .unwrap()
                .write(
                    (0, 0),
                    (64, 64),
                    &mut Buffer::new((64, 64), vec![value; 64 * 64]),
                )
                .unwrap();
            #[cfg(gdal_has_int64)]
            if T::datatype() == gdal::raster::GdalDataType::UInt64 {
                source
                    .rasterband(index)
                    .unwrap()
                    .set_no_data_value_u64(Some(9_007_199_254_741_119))
                    .unwrap();
            }
        }
        drop(source);
        assert!(fixture.run("scan").status.success());
        let plan = fixture.run("plan");
        assert!(
            plan.status.success(),
            "{}",
            String::from_utf8_lossy(&plan.stderr)
        );
        let extracted = fixture.run("extract");
        assert!(
            extracted.status.success(),
            "{}",
            String::from_utf8_lossy(&extracted.stderr)
        );
        let first = fs::read_to_string(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
        let task: Value = serde_json::from_str(first.lines().next().unwrap()).unwrap();
        let patch = gdal::Dataset::open(
            fixture
                .0
                .join("output")
                .join(task["output_image_path"].as_str().unwrap()),
        )
        .unwrap();
        assert_eq!(patch.rasterband(1).unwrap().band_type(), T::datatype());
        assert_eq!(patch.raster_count(), 2);
        assert!(
            patch
                .rasterband(2)
                .unwrap()
                .read_as::<T>((0, 0), (8, 8), (8, 8), None)
                .unwrap()
                .data()
                .iter()
                .all(|pixel| *pixel == value)
        );
    }
    check::<u8>(11, false);
    check::<u16>(511, true);
    check::<i16>(-211, false);
    check::<u32>(1_000_211, true);
    check::<f32>(1.25, true);
    #[cfg(gdal_has_int64)]
    check::<u64>(9_007_199_254_741_113, true);
}

#[test]
fn extract_preserves_undefined_color_roles_of_three_band_byte_images() {
    use gdal::raster::{ColorInterpretation, RasterCreationOptions};
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let config_path = fixture.0.join("config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 32\nunit_height = 32\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, config).unwrap();
    let mut memory = DriverManager::get_driver_by_name("MEM")
        .unwrap()
        .create_with_band_type::<u8, _>("", 64, 64, 3)
        .unwrap();
    memory
        .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
        .unwrap();
    memory
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    for index in 1..=3 {
        let mut band = memory.rasterband(index).unwrap();
        band.set_color_interpretation(ColorInterpretation::Undefined)
            .unwrap();
        band.set_no_data_value(Some(0.0)).unwrap();
        band.fill(10.0 + index as f64, None).unwrap();
    }
    let path = fixture.0.join("images/scene.tif");
    let _ = fs::remove_file(&path);
    drop(
        memory
            .create_copy(
                &DriverManager::get_driver_by_name("GTiff").unwrap(),
                &path,
                &RasterCreationOptions::default(),
            )
            .unwrap(),
    );
    let undefined = |dataset: &gdal::Dataset| {
        (1..=3).all(|index| {
            dataset.rasterband(index).unwrap().color_interpretation()
                == ColorInterpretation::Undefined
        })
    };
    assert!(undefined(&gdal::Dataset::open(&path).unwrap()));
    for command in ["scan", "plan", "extract", "validate-base"] {
        let output = fixture.run(command);
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let plan = fs::read_to_string(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    assert!(!plan.is_empty());
    for line in plan.lines() {
        let task: Value = serde_json::from_str(line).unwrap();
        let patch = gdal::Dataset::open(
            fixture
                .0
                .join("output")
                .join(task["output_image_path"].as_str().unwrap()),
        )
        .unwrap();
        assert!(undefined(&patch));
        assert!((1..=3).all(|index| patch.rasterband(index).unwrap().no_data_value() == Some(0.0)));
    }
}

#[test]
fn extract_counts_and_preserves_internal_dataset_mask() {
    use gdal::raster::Buffer;
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let config_path = fixture.0.join("config.toml");
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 32\nunit_height = 32\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, config).unwrap();
    let image_path = fixture.0.join("images/scene.tif");
    let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
    let mut source = driver
        .create_with_band_type::<u8, _>(&image_path, 64, 64, 1)
        .unwrap();
    source
        .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
        .unwrap();
    source
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    source
        .rasterband(1)
        .unwrap()
        .write(
            (0, 0),
            (64, 64),
            &mut Buffer::new((64, 64), vec![5u8; 64 * 64]),
        )
        .unwrap();
    gdal::config::set_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK", "YES").unwrap();
    source
        .rasterband(1)
        .unwrap()
        .create_mask_band(true)
        .unwrap();
    gdal::config::clear_thread_local_config_option("GDAL_TIFF_INTERNAL_MASK").unwrap();
    let mut mask = vec![255u8; 64 * 64];
    for y in 0..8 {
        for x in 0..8 {
            mask[y * 64 + x] = 0;
        }
    }
    source
        .rasterband(1)
        .unwrap()
        .open_mask_band()
        .unwrap()
        .write((0, 0), (64, 64), &mut Buffer::new((64, 64), mask))
        .unwrap();
    drop(source);
    assert!(!image_path.with_extension("tif.msk").exists());
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let output = fixture.run("extract");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let validated = fixture.run("validate-base");
    assert!(
        validated.status.success(),
        "{}",
        String::from_utf8_lossy(&validated.stderr)
    );
    let stats: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("output/metadata/stats.json")).unwrap())
            .unwrap();
    assert_eq!(stats["rejected_nodata_count"], 1);
    let plan = fs::read_to_string(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    let accepted: Value = plan
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|task| task["pixel_x"] != 0 || task["pixel_y"] != 0)
        .unwrap();
    let patch_path = fixture
        .0
        .join("output")
        .join(accepted["output_image_path"].as_str().unwrap());
    let patch = gdal::Dataset::open(&patch_path).unwrap();
    assert!(
        patch
            .rasterband(1)
            .unwrap()
            .mask_flags()
            .unwrap()
            .is_per_dataset()
    );
    assert!(!patch_path.with_extension("tif.msk").exists());
}

#[test]
fn run_closes_serial_pipeline_on_2048_fixture() {
    let fixture = Fixture::with_size(2048);
    fixture.write_label_with_size(2048, &[255, 0, 0].repeat(2048 * 2048));
    let config_path = fixture.0.join("config.toml");
    let configured = fs::read_to_string(&config_path).unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 256\nheight = 256\nstride_x = 256\nstride_y = 256\nmin_valid_ratio = 0.5",
        )
        .replace("[spatial]\n", "[spatial]\nunit_width = 512\nunit_height = 512\n")
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, configured).unwrap();
    let run = fixture.run("run");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let logs = String::from_utf8_lossy(&run.stderr);
    for stage in [
        "discover",
        "prepare-labels",
        "scan",
        "plan",
        "extract",
        "validate-base",
    ] {
        assert!(
            logs.contains(&format!("stage=\"{stage}\"")),
            "missing stage {stage}: {logs}"
        );
    }
    assert!(logs.contains("elapsed_ms="));
    assert!(!logs.contains("patch processed"));
    assert!(!logs.contains("patch validated"));
    let run_ids: std::collections::BTreeSet<_> = logs
        .lines()
        .filter_map(|line| line.split("run_id=").nth(1)?.split_whitespace().next())
        .collect();
    assert_eq!(run_ids.len(), 1);
    assert!(fixture.0.join(".work/scenes.json").exists());
    let validation = fixture.run("validate");
    assert!(
        validation.status.success(),
        "{}",
        String::from_utf8_lossy(&validation.stderr)
    );
    let stats = fixture.run("stats");
    assert!(
        stats.status.success(),
        "{}",
        String::from_utf8_lossy(&stats.stderr)
    );
    assert!(run.stdout.is_empty());
    assert!(validation.stdout.is_empty());
    assert!(stats.stdout.is_empty());
    let payload: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("output/metadata/stats.json")).unwrap())
            .unwrap();
    let stats_logs = String::from_utf8_lossy(&stats.stderr);
    assert!(stats_logs.contains("dataset statistics"));
    assert!(stats_logs.contains(&format!("stats={payload}")));
    assert!(payload["completed_count"].as_u64().unwrap() > 0);
    assert!(
        payload["split_counts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|count| count.as_u64().unwrap() > 0)
    );
    let run_info: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("output/metadata/run.json")).unwrap())
            .unwrap();
    assert_eq!(run_info["schema_version"], 1);
    assert!(run_info.get("elapsed_ms").is_none());
    assert!(run_info.get("peak_rss_kb").is_none());
    let stats_path = fixture.0.join("output/metadata/stats.json");
    let mut tampered: Value = serde_json::from_slice(&fs::read(&stats_path).unwrap()).unwrap();
    tampered["class_histogram"][1] = 0.into();
    fs::write(&stats_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    let rejected = fixture.run("validate");
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("stats.json"));
}

#[test]
fn default_4096_spatial_grid_groups_full_width_fixture() {
    let fixture = Fixture::new();
    let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
    let mut image = driver
        .create_with_band_type::<u8, _>(fixture.0.join("images/scene.tif"), 4096, 512, 1)
        .unwrap();
    image
        .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
        .unwrap();
    image
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    drop(image);
    let mut encoder = png::Encoder::new(
        fs::File::create(fixture.0.join("labels/scene.png")).unwrap(),
        4096,
        512,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[255, 0, 0].repeat(4096 * 512))
        .unwrap();
    let scan = fixture.run("scan");
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let summary: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/scan.json")).unwrap()).unwrap();
    assert_eq!(summary["candidate_count"], 8);
    assert_eq!(summary["unit_count"], 1);
    let unit: Value = serde_json::from_str(
        fs::read_to_string(fixture.0.join(".work/spatial_units.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unit["width"], 4096);
    assert_eq!(unit["height"], 512);
}

#[test]
fn extract_refuses_dataset_when_nodata_removes_an_entire_split() {
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let config_path = fixture.0.join("config.toml");
    let configured = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 32\nunit_height = 32\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, configured).unwrap();
    let image_path = fixture.0.join("images/scene.tif");
    let mut image = gdal::Dataset::open_ex(
        &image_path,
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
            ..Default::default()
        },
    )
    .unwrap();
    image
        .rasterband(1)
        .unwrap()
        .set_no_data_value(Some(0.0))
        .unwrap();
    image.flush_cache().unwrap();
    drop(image);
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let extracted = fixture.run("extract");
    assert!(!extracted.status.success());
    assert!(String::from_utf8_lossy(&extracted.stderr).contains("no delivered patches"));
    assert!(!fixture.0.join("output").exists());
    let connection = rusqlite::Connection::open(fixture.0.join(".work/state.sqlite")).unwrap();
    let states: Vec<String> = connection
        .prepare("SELECT DISTINCT status FROM task_runs")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(states, vec!["SKIPPED"]);
    let failed: i64 = connection
        .query_row(
            "SELECT count(*) FROM runs WHERE command='extract' AND status='FAILED'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failed, 1);
}

#[test]
fn validate_cli_rejects_cross_split_overlap_from_delivered_patches() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let config_path = fixture.0.join("config.toml");
    let configured = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 8\nheight = 8\nstride_x = 8\nstride_y = 8\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            "[spatial]\nunit_width = 32\nunit_height = 32\n",
        )
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, configured).unwrap();
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let plan_path = fixture.0.join(".work/extraction_plan.jsonl");
    let summary_path = fixture.0.join(".work/plan.json");
    let mut tasks: Vec<Value> = fs::read_to_string(&plan_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let moved_unit = tasks.iter().find(|task| task["split"] == "train").unwrap()["spatial_unit_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        tasks
            .iter()
            .any(|task| task["split"] == "train" && task["spatial_unit_id"] != moved_unit)
    );
    for task in &mut tasks {
        if task["spatial_unit_id"] == moved_unit {
            task["split"] = "val".into();
            for field in ["output_image_path", "output_label_path"] {
                task[field] = task[field]
                    .as_str()
                    .unwrap()
                    .replacen("train/", "val/", 1)
                    .into();
            }
        }
    }
    let mut bytes = Vec::new();
    for task in &tasks {
        bytes.extend_from_slice(&serde_json::to_vec(task).unwrap());
        bytes.push(b'\n');
    }
    fs::write(&plan_path, &bytes).unwrap();
    let mut summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    summary["plan_sha256"] = format!("{:x}", Sha256::digest(&bytes)).into();
    let mut counts = [0u64; 3];
    for task in &tasks {
        counts[match task["split"].as_str().unwrap() {
            "train" => 0,
            "val" => 1,
            _ => 2,
        }] += 1;
    }
    summary["split_counts"] = serde_json::json!(counts);
    for assignment in summary["assignments"].as_array_mut().unwrap() {
        if assignment["spatial_unit_id"] == moved_unit {
            assignment["split"] = "val".into();
        }
    }
    fs::write(&summary_path, serde_json::to_vec(&summary).unwrap()).unwrap();
    // Exercise Validator on a fresh ledger with an independently supplied plan.
    fs::remove_file(fixture.0.join(".work/state.sqlite")).unwrap();
    let extracted = fixture.run("extract");
    assert!(
        extracted.status.success(),
        "{}",
        String::from_utf8_lossy(&extracted.stderr)
    );
    let checked = fixture.run("validate-base");
    assert!(!checked.status.success());
    assert!(
        String::from_utf8_lossy(&checked.stderr).contains("cross-split spatial leakage"),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
}

/// Two co-registered 64x64 scenes (two dates of one place) with 16 m units.
fn overlapping_two_date_fixture(extra_spatial: &str) -> Fixture {
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let image = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
    let mut second = image
        .create_with_band_type::<u16, _>(fixture.0.join("images/second.tif"), 64, 64, 3)
        .unwrap();
    second
        .set_geo_transform(&[500_000.0, 1.0, 0.0, 1_000_000.0, 0.0, -1.0])
        .unwrap();
    second
        .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
        .unwrap();
    drop(second);
    let mut encoder = png::Encoder::new(
        fs::File::create(fixture.0.join("labels/second.png")).unwrap(),
        64,
        64,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[255, 0, 0].repeat(64 * 64))
        .unwrap();
    let config_path = fixture.0.join("config.toml");
    let configured = fs::read_to_string(&config_path)
        .unwrap()
        .replace(
            "[patch]\nmin_valid_ratio = 0.2",
            "[patch]\nwidth = 4\nheight = 4\nstride_x = 4\nstride_y = 4\nmin_valid_ratio = 0.5",
        )
        .replace(
            "[spatial]\n",
            &format!("[spatial]\nunit_width = 16\nunit_height = 16\n{extra_spatial}"),
        );
    fs::write(&config_path, configured).unwrap();
    fixture
}

#[test]
fn overlapping_scenes_are_one_assignment_group() {
    let fixture = overlapping_two_date_fixture("");
    assert!(fixture.run("scan").status.success());
    let failed = fixture.run("plan");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("three spatial assignment groups"));
}

#[test]
fn geographic_blocks_split_overlapping_dates_and_pass_validation() {
    let fixture = overlapping_two_date_fixture(
        "mode = \"geographic_block\"\nblock_width_m = 16.0\nblock_height_m = 16.0\n",
    );
    let config_path = fixture.0.join("config.toml");
    let policy = fs::read_to_string(&config_path)
        .unwrap()
        .replace("value = 10.0", "value = 0.0");
    fs::write(&config_path, policy).unwrap();
    for command in ["scan", "plan", "extract", "validate-base"] {
        let output = fixture.run(command);
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let plan: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(".work/plan.json")).unwrap()).unwrap();
    let assignments = plan["assignments"].as_array().unwrap();
    assert_eq!(assignments.len(), 32);
    let mut blocks = std::collections::BTreeMap::<String, Vec<String>>::new();
    for item in assignments {
        blocks
            .entry(item["block_id"].as_str().unwrap().to_owned())
            .or_default()
            .push(item["split"].as_str().unwrap().to_owned());
    }
    // Both dates of each location share one block and one split.
    assert_eq!(blocks.len(), 16);
    assert!(
        blocks
            .values()
            .all(|splits| splits.len() == 2 && splits[0] == splits[1])
    );
    assert!(blocks.contains_key("block_x31250_y62499"));
    let counts = plan["split_counts"].as_array().unwrap();
    assert!(
        counts.iter().all(|count| count.as_u64().unwrap() > 0),
        "{counts:?}"
    );
    let split_json: Value =
        serde_json::from_slice(&fs::read(fixture.0.join("output/metadata/split.json")).unwrap())
            .unwrap();
    assert_eq!(split_json["assignments"], plan["assignments"]);
    let rejections = fs::read_to_string(fixture.0.join(".work/plan_rejections.jsonl")).unwrap();
    assert!(rejections.contains("REJECTED_CROSS_SPLIT_BOUNDARY"));
}

#[test]
fn labels_map_only_rgb_and_ignore_alpha_in_plain_and_adam7_pngs() {
    let fixture = Fixture::with_size(8);
    let rgba: Vec<u8> = (0..64)
        .flat_map(|i| {
            if (i / 8 + i % 8) % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 255]
            }
        })
        .collect();
    fn write(fixture: &Fixture, pixels: &[u8]) {
        let mut encoder = png::Encoder::new(
            fs::File::create(fixture.0.join("labels/scene.png")).unwrap(),
            8,
            8,
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(pixels)
            .unwrap();
    }
    write(&fixture, &rgba);
    let output = fixture.run("prepare-labels");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cache_path = fixture.0.join(".work/labels/scene.class.tif");
    let cache = fs::read(&cache_path).unwrap();
    let check = || {
        let dataset = gdal::Dataset::open(&cache_path).unwrap();
        let pixels = dataset
            .rasterband(1)
            .unwrap()
            .read_as::<u8>((0, 0), (8, 8), (8, 8), None)
            .unwrap();
        assert_eq!(
            pixels.data(),
            &(0..64)
                .map(|i| u8::from((i / 8 + i % 8) % 2 == 0))
                .collect::<Vec<_>>()
        );
    };
    check();
    let rgb: Vec<_> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| &pixel[..3])
        .copied()
        .collect();
    fixture.write_label_with_size(8, &rgb);
    assert!(fixture.run("prepare-labels").status.success());
    check();
    assert_eq!(fs::read(&cache_path).unwrap(), cache);
    // The Adam7 fixture exercises channel stride and sparse pass coordinates.
    fs::write(
        fixture.0.join("labels/scene.png"),
        include_bytes!("fixtures/interlaced_rgba_checkerboard_8x8.png"),
    )
    .unwrap();
    assert!(fixture.run("prepare-labels").status.success());
    check();
    for alpha in [0, 1, 254] {
        let mut pixels = rgba.clone();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[3] = alpha;
        }
        write(&fixture, &pixels);
        let output = fixture.run("prepare-labels");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        check();
        assert_eq!(fs::read(&cache_path).unwrap(), cache);
    }
    fs::write(
        fixture.0.join("labels/scene.png"),
        include_bytes!("fixtures/interlaced_rgba_transparent_8x8.png"),
    )
    .unwrap();
    let output = fixture.run("prepare-labels");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    check();
    // Ignoring alpha must not hide an unknown RGB value in a transparent pixel.
    let mut invalid = rgba.clone();
    invalid[4 * 63..4 * 64].copy_from_slice(&[0, 0, 255, 0]);
    write(&fixture, &invalid);
    let failed = fixture.run_with_log("prepare-labels", Some("error"));
    assert_eq!(failed.status.code(), Some(1));
    let errors = String::from_utf8_lossy(&failed.stderr);
    assert!(errors.contains("unknown RGB"), "{errors}");
    assert!(errors.contains("LABEL_SCENE_FAILED"));
    assert!(errors.contains("scene_id=scene"));
    assert_eq!(fs::read(&cache_path).unwrap(), cache);
    assert!(
        fs::read_dir(fixture.0.join(".work/labels"))
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().contains(".tmp-"))
    );
}

#[test]
fn parallel_workers_preserve_mixed_three_four_five_band_scenes() {
    use gdal::raster::{Buffer, RasterCreationOptions};
    use std::collections::BTreeMap;

    fn files(
        root: &std::path::Path,
        path: &std::path::Path,
        result: &mut BTreeMap<PathBuf, Vec<u8>>,
    ) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(root, &path, result);
            } else if path.file_name().unwrap() != "run.json" {
                result.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }

    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    fs::copy(
        fixture.0.join("labels/scene.png"),
        fixture.0.join("labels/second.png"),
    )
    .unwrap();
    fs::copy(
        fixture.0.join("labels/scene.png"),
        fixture.0.join("labels/third.png"),
    )
    .unwrap();
    let policy = fixture.configure_small_patches();
    for (scene_index, name) in ["scene", "second", "third"].iter().enumerate() {
        let options = if scene_index == 0 {
            RasterCreationOptions::from_iter(["TILED=NO"])
        } else {
            RasterCreationOptions::from_iter(["TILED=YES", "BLOCKXSIZE=16", "BLOCKYSIZE=16"])
        };
        let mut image = DriverManager::get_driver_by_name("GTiff")
            .unwrap()
            .create_with_band_type_with_options::<u16, _>(
                fixture.0.join(format!("images/{name}.tif")),
                64,
                64,
                3 + scene_index,
                &options,
            )
            .unwrap();
        image
            .set_geo_transform(&[
                500_000.0 + scene_index as f64 * 256.0,
                1.0,
                0.125,
                1_000_000.0,
                0.25,
                -1.0,
            ])
            .unwrap();
        image
            .set_spatial_ref(&SpatialRef::from_epsg(32633).unwrap())
            .unwrap();
        for band_index in 1..=3 + scene_index {
            let mut pixels: Vec<_> = (0..64 * 64)
                .map(|i| (i + band_index * 1000 + scene_index * 5000) as u16)
                .collect();
            if scene_index == 0 && band_index == 1 {
                for y in 0..8 {
                    for x in 0..8 {
                        pixels[y * 64 + x] = 0;
                    }
                }
            }
            let mut band = image.rasterband(band_index).unwrap();
            band.set_no_data_value(Some(0.0)).unwrap();
            band.write((0, 0), (64, 64), &mut Buffer::new((64, 64), pixels))
                .unwrap();
        }
    }
    assert!(fixture.run("scan").status.success());
    let planned = fixture.run("plan");
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let original_plan = fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    let estimate = uhr_preprocessor::plan_stats::summarize(
        &uhr_preprocessor::config::LoadedConfig::load(fixture.0.join("config.toml")).unwrap(),
    )
    .unwrap();
    let image_bytes: u64 = recovery_tasks(&fixture)
        .iter()
        .map(|t| {
            let bands = match t.scene_id.as_str() {
                "scene" => 3,
                "second" => 4,
                "third" => 5,
                other => panic!("unexpected scene {other}"),
            };
            u64::from(t.width) * u64::from(t.height) * bands * 2
        })
        .sum();
    assert_eq!(
        estimate["storage_estimate"]["uncompressed_image_pixel_bytes"],
        image_bytes
    );
    let mut baseline = None;
    for workers in [1, 2, 4] {
        fs::write(
            fixture.0.join("config.toml"),
            format!("{policy}\n[performance]\nworkers = {workers}\n"),
        )
        .unwrap();
        let output = fixture.run_with_log("extract", Some("debug"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        let logs = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            logs.matches("worker source handles opened").count(),
            workers * 3
        );
        for id in 0..workers {
            assert!(logs.contains(&format!("worker{{worker_id={id}}}")));
        }
        for line in logs.lines().filter(|line| line.contains("patch processed")) {
            assert!(line.contains("run_id="));
            assert!(line.contains("stage=\"extract\""));
            assert!(line.contains("scene_id="));
            assert!(line.contains("patch_id="));
        }
        let validation = fixture.run("validate");
        assert!(
            validation.status.success(),
            "{}",
            String::from_utf8_lossy(&validation.stderr)
        );
        let root = fixture.0.join("output");
        let run: Value =
            serde_json::from_slice(&fs::read(root.join("metadata/run.json")).unwrap()).unwrap();
        assert_eq!(run["workers"], workers);
        assert_eq!(
            run["mode"],
            if workers == 1 { "serial" } else { "parallel" }
        );
        assert!(run.get("elapsed_ms").is_none());
        let stats: Value =
            serde_json::from_slice(&fs::read(root.join("metadata/stats.json")).unwrap()).unwrap();
        assert_eq!(stats["rejected_nodata_count"], 1);
        let training: Value =
            serde_json::from_slice(&fs::read(root.join("metadata/training_stats.json")).unwrap())
                .unwrap();
        assert!(training["global_train"].is_null());
        for (name, report) in training["per_scene"].as_object().unwrap() {
            let expected = match name.as_str() {
                "scene" => 3,
                "second" => 4,
                "third" => 5,
                _ => unreachable!(),
            };
            assert_eq!(report["bands"].as_array().unwrap().len(), expected);
        }
        let mut dataset = BTreeMap::new();
        files(&root, &root, &mut dataset);
        if let Some(baseline) = &baseline {
            assert_eq!(&dataset, baseline);
        } else {
            baseline = Some(dataset);
        }
        assert_eq!(
            fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
            original_plan
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn parallel_worker_error_preserves_context_and_removes_temporary_dataset() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let policy = fixture.configure_small_patches();
    fs::write(
        fixture.0.join("config.toml"),
        format!("{policy}\n[performance]\nworkers = 4\n"),
    )
    .unwrap();
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let path = fixture.0.join(".work/extraction_plan.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut lines = original.lines();
    let mut task: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let patch_id = task["patch_id"].as_str().unwrap().to_owned();
    task["output_image_path"] = "../escape.tif".into();
    let plan = format!("{task}\n{}\n", lines.collect::<Vec<_>>().join("\n"));
    fs::write(&path, &plan).unwrap();
    let summary_path = fixture.0.join(".work/plan.json");
    let mut summary: Value = serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    summary["plan_sha256"] = format!("{:x}", Sha256::digest(plan.as_bytes())).into();
    fs::write(summary_path, serde_json::to_vec(&summary).unwrap()).unwrap();
    // A fresh ledger exercises worker safety checks rather than known-plan conflict.
    fs::remove_file(fixture.0.join(".work/state.sqlite")).unwrap();
    let output = fixture.run_with_log("extract", Some("error"));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let logs = String::from_utf8_lossy(&output.stderr);
    assert!(logs.contains("EXTRACTION_PATCH_FAILED"));
    assert!(logs.contains(&format!("patch_id={patch_id}")));
    assert!(logs.contains("worker{worker_id=0}"));
    assert!(logs.contains("scene_id=scene"));
    assert!(logs.contains("run_id="));
    assert!(!fixture.0.join("output").exists());
    assert!(!fixture.0.join("escape.tif").exists());
    assert!(!fs::read_dir(&fixture.0).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".extract-")
    }));
}

#[test]
fn byte_budgets_and_queue_capacities_preserve_manifest_records_and_dataset_results() {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    fn logged_number(logs: &str, field: &str) -> usize {
        logs.split(&format!("{field}="))
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    fn rows(path: &std::path::Path) -> (usize, Vec<Vec<String>>) {
        let builder =
            ParquetRecordBatchReaderBuilder::try_new(fs::File::open(path).unwrap()).unwrap();
        let groups = builder.metadata().num_row_groups();
        let mut rows = Vec::new();
        for batch in builder.build().unwrap() {
            let batch = batch.unwrap();
            for index in 0..batch.num_rows() {
                rows.push(
                    batch
                        .columns()
                        .iter()
                        .map(|column| format!("{:?}", column.slice(index, 1)))
                        .collect(),
                );
            }
        }
        (groups, rows)
    }
    let fixture = Fixture::with_size(128);
    fixture.write_label_with_size(128, &[255, 0, 0].repeat(128 * 128));
    let policy = fixture.configure_small_patches();
    assert!(fixture.run("scan").status.success());
    let planned = fixture.run("plan");
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let original_plan = fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap();
    let mut baseline = None;
    let mut peaks = Vec::new();
    for (memory, cache, manifest, queue) in [(64, 4, 4, 8), (128, 8, 16, 1), (256, 16, 16, 4)] {
        fs::write(fixture.0.join("config.toml"), format!("{policy}\n[performance]\nworkers = 4\nmemory_budget = {memory}\ngdal_cache_mb = {cache}\nmanifest_buffer_mb = {manifest}\nqueue_capacity = {queue}\n")).unwrap();
        let output = fixture.run_with_log("extract", Some("debug"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let logs = String::from_utf8_lossy(&output.stderr);
        let capacity = logged_number(&logs, "inflight_capacity_bytes");
        let reserved = logged_number(&logs, "reserved_bytes");
        assert_eq!(capacity + reserved, memory * 1024 * 1024);
        let mut peak = 0;
        for line in logs
            .lines()
            .filter(|line| line.contains("pipeline admission"))
        {
            assert!(logged_number(line, "inflight_bytes") <= capacity);
            let outstanding = logged_number(line, "outstanding_chunks");
            assert!(outstanding <= 4 * (queue + 1));
            peak = peak.max(outstanding);
        }
        assert!(peak > 0);
        peaks.push(peak);
        let root = fixture.0.join("output");
        let (groups, records) = rows(&root.join("metadata/manifest.parquet"));
        assert_eq!(
            records.len(),
            original_plan
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .count()
        );
        if manifest == 4 {
            assert!(
                groups > 1,
                "small writer reservation must exercise row-group flush"
            );
        }
        let metadata: Vec<_> = ["dataset.json", "classes.json", "split.json", "stats.json"]
            .iter()
            .map(|name| fs::read(root.join("metadata").join(name)).unwrap())
            .collect();
        let result = (records, metadata);
        if let Some(baseline) = &baseline {
            assert_eq!(&result, baseline);
        } else {
            baseline = Some(result);
        }
        let validation = fixture.run("validate");
        assert!(
            validation.status.success(),
            "{}",
            String::from_utf8_lossy(&validation.stderr)
        );
        assert_eq!(
            fs::read(fixture.0.join(".work/extraction_plan.jsonl")).unwrap(),
            original_plan
        );
        let run: Value =
            serde_json::from_slice(&fs::read(root.join("metadata/run.json")).unwrap()).unwrap();
        assert_eq!(run["memory_budget_bytes"], memory * 1024 * 1024);
        assert_eq!(run["queue_capacity"], queue);
        assert!(run.get("peak_rss_kb").is_none());
        assert!(run.get("inflight_bytes").is_none());
        fs::remove_dir_all(root).unwrap();
    }
    assert!(
        peaks[0] < peaks[2],
        "byte budget must limit admission independently of queue capacity: {peaks:?}"
    );
}

#[test]
fn insufficient_reservations_fail_before_extraction_and_allow_a_corrected_retry() {
    let fixture = Fixture::with_size(64);
    fixture.write_label_with_size(64, &[255, 0, 0].repeat(64 * 64));
    let policy = fixture.configure_small_patches();
    assert!(fixture.run("scan").status.success());
    assert!(fixture.run("plan").status.success());
    let settings = "\n[performance]\nworkers = 4\nmemory_budget = 48\ngdal_cache_mb = 4\nmanifest_buffer_mb = 4\nqueue_capacity = 2\n";
    fs::write(fixture.0.join("config.toml"), format!("{policy}{settings}")).unwrap();
    let failed = fixture.run_with_log("extract", Some("error"));
    assert_eq!(failed.status.code(), Some(1));
    let logs = String::from_utf8_lossy(&failed.stderr);
    assert!(logs.contains("EXTRACTION_BUDGET_FAILED"));
    assert!(!fixture.0.join("output").exists());
    assert!(!fs::read_dir(&fixture.0).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".extract-")
    }));
    fs::write(
        fixture.0.join("config.toml"),
        format!(
            "{policy}{}",
            settings.replace("memory_budget = 48", "memory_budget = 64")
        ),
    )
    .unwrap();
    let retried = fixture.run("extract");
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(fixture.run("validate").status.success());
}
